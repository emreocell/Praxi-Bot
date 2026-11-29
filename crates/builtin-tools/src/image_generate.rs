//! Provider-backed image generation into the bot workspace.
//!
//! A paid call (`PermissionCategory::Money`: asked on every level, Full included). In order:
//! the prompt is screened for secrets, the call is priced from the provider's price list (an
//! unknown model, size or quality is refused, never treated as free), the destination is
//! judged by the file tools' write rules, then the host reserves the price against the spend
//! limits and makes one request to the provider's own API host. The image is decoded under
//! size and pixel limits, re-encoded as PNG and created exclusively in the bot's workspace
//! without following links.

use image::ImageEncoder;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tool_registry::{
    Effect, PermissionCategory, Tool, ToolContext, ToolError, ToolOutput, ToolSpec,
};

use crate::files::FileGate;
use crate::util::{finish_text, parse, spec};

pub const IMAGE_GENERATE: &str = "image_generate";

/// Largest PNG written to the workspace (also the quota reserved before paying).
pub const MAX_SAVED_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Largest width or height accepted from a provider (larger is refused, not resized).
pub const MAX_IMAGE_SIDE: u32 = 4096;
/// Memory the decoder may allocate for one image.
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;

/// One generated image as the provider returned it.
#[derive(Debug, Clone)]
pub struct GeneratedImage {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub model: String,
    pub revised_prompt: Option<String>,
}

/// What one call asks for (the model's untrusted input, bounds already checked).
#[derive(Debug, Clone, Copy)]
pub struct ImageCall<'a> {
    /// Full model reference `provider/model`.
    pub model: &'a str,
    pub prompt: &'a str,
    pub size: Option<&'a str>,
    pub quality: Option<&'a str>,
}

/// The priced plan of one call, shown on the approval card.
#[derive(Debug, Clone, PartialEq)]
pub struct ImagePlan {
    /// The provider API host the call contacts (and nothing else).
    pub host: String,
    /// Upper bound of the provider charge (USD).
    pub cost_usd: f64,
    /// Size and quality that will be sent (defaults made explicit).
    pub size: Option<String>,
    pub quality: Option<String>,
}

/// Runs the provider call under the agent loop (spend limits, ledger, secrets).
#[async_trait]
pub trait ImageGenerateBackend: Send + Sync {
    /// Refuse when the prompt looks like a stored secret.
    ///
    /// # Errors
    /// When the prompt matches a known secret shape.
    fn prompt_allowed(&self, prompt: &str) -> Result<(), String>;

    /// Price `call` and name the host it would contact, without contacting it.
    ///
    /// # Errors
    /// The provider is not configured, or the call has no known price.
    fn plan(&self, call: &ImageCall<'_>) -> Result<ImagePlan, String>;

    /// One provider attempt, the price reserved against the spend limits first and
    /// settled in the usage ledger after.
    ///
    /// # Errors
    /// Provider, limit, pricing or configuration errors (plain text).
    async fn generate(
        &self,
        run_id: &str,
        bot_id: Option<&str>,
        call: &ImageCall<'_>,
    ) -> Result<GeneratedImage, String>;
}

/// Owner-visible preview path for this run (cleared after the loop reads it).
#[derive(Debug, Default)]
pub struct PreviewSideband {
    pub preview: Option<PathBuf>,
}

fn sideband_map() -> std::sync::MutexGuard<'static, HashMap<String, PreviewSideband>> {
    static MAP: OnceLock<Mutex<HashMap<String, PreviewSideband>>> = OnceLock::new();
    MAP.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Record the saved image path for the owner UI (`shot` on the tool step).
pub fn note_preview(run_id: &str, path: &Path) {
    const MAX_RUNS: usize = 64;
    let mut m = sideband_map();
    if m.len() >= MAX_RUNS && !m.contains_key(run_id) {
        m.clear();
    }
    m.entry(run_id.to_owned()).or_default().preview = Some(path.to_path_buf());
}

/// Take and clear the preview recorded for `run_id`.
#[must_use]
pub fn take_preview(run_id: &str) -> PreviewSideband {
    sideband_map().remove(run_id).unwrap_or_default()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    prompt: String,
    model: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    quality: Option<String>,
}

impl Input {
    fn call(&self) -> ImageCall<'_> {
        ImageCall {
            model: &self.model,
            prompt: &self.prompt,
            size: self.size.as_deref(),
            quality: self.quality.as_deref(),
        }
    }

    /// Workspace-relative destination; always a `.png` file.
    fn rel_path(&self) -> Result<String, ToolError> {
        let rel = self
            .path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map_or_else(
                || format!("generated/{}.png", uuid::Uuid::now_v7()),
                str::to_owned,
            );
        let png = Path::new(&rel)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("png"));
        if !png {
            return Err(ToolError::InvalidInput(
                "path must name a .png file (the image is saved as PNG)".into(),
            ));
        }
        Ok(rel)
    }
}

fn input(value: &Value) -> Result<Input, ToolError> {
    let i: Input = parse(value.clone())?;
    if i.prompt.trim().is_empty() || i.prompt.len() > provider_catalog::MAX_IMAGE_PROMPT_CHARS {
        return Err(ToolError::InvalidInput(
            "prompt is empty or exceeds the maximum length".into(),
        ));
    }
    Ok(i)
}

pub struct ImageGenerateTool {
    spec: ToolSpec,
    backend: Arc<dyn ImageGenerateBackend>,
    files: Arc<FileGate>,
}

#[must_use]
pub fn tool(backend: Arc<dyn ImageGenerateBackend>, files: Arc<FileGate>) -> Arc<dyn Tool> {
    Arc::new(ImageGenerateTool {
        spec: spec(
            IMAGE_GENERATE,
            "Generate one image from a text prompt with a paid image model and save it as a PNG in this bot's workspace. Each call costs money and is confirmed by the owner. Priced models: OpenAI (api.openai.com) gpt-image-1, gpt-image-1-mini, dall-e-3, dall-e-2 and Gemini (generativelanguage.googleapis.com) imagen-3.0-generate-002, imagen-4.0-generate-001, imagen-4.0-fast-generate-001, imagen-4.0-ultra-generate-001; other models are refused. The prompt is sent to the provider: never put secrets in it. Example: {\"prompt\":\"A simple logo for a coffee shop\",\"model\":\"openai/gpt-image-1\",\"quality\":\"low\",\"path\":\"generated/logo.png\"}",
            json!({
                "type": "object",
                "required": ["prompt", "model"],
                "additionalProperties": false,
                "properties": {
                    "prompt": {"type": "string", "description": "What to draw (plain language, no secrets)"},
                    "model": {"type": "string", "description": "provider/model of a configured provider, e.g. openai/gpt-image-1 or gemini/imagen-4.0-generate-001"},
                    "path": {"type": "string", "description": "Workspace-relative .png path (default generated/<id>.png); an existing file is never overwritten"},
                    "size": {"type": "string", "description": "OpenAI only: 1024x1024 (default), 1024x1536/1536x1024 (gpt-image), 1024x1792/1792x1024 (dall-e-3), 256x256/512x512 (dall-e-2)"},
                    "quality": {"type": "string", "description": "OpenAI only: low, medium (default) or high for gpt-image; standard (default) or hd for dall-e-3"}
                }
            }),
            Effect::Write,
            PermissionCategory::Money,
        ),
        backend,
        files,
    })
}

#[async_trait]
impl Tool for ImageGenerateTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    /// The approval card names the provider API host, not the tool.
    fn egress_host(&self, input_value: &Value) -> Option<String> {
        let i = input(input_value).ok()?;
        self.backend.plan(&i.call()).ok().map(|p| p.host)
    }

    fn egress_extra(&self, _ctx: &ToolContext, input_value: &Value) -> Option<String> {
        let model = input_value.get("model").and_then(Value::as_str)?;
        Some(format!("image model {model}"))
    }

    /// The price and host the owner approves. An unpriced call is refused here, before a card.
    async fn approval_details(
        &self,
        _ctx: &ToolContext,
        input_value: &Value,
    ) -> Result<Option<Value>, ToolError> {
        let i = input(input_value)?;
        let plan = self.backend.plan(&i.call()).map_err(ToolError::Execution)?;
        Ok(Some(json!({
            "kind": "image_generate",
            "model": i.model,
            "host": plan.host,
            "cost_usd": plan.cost_usd,
            "size": plan.size,
            "quality": plan.quality,
        })))
    }

    async fn call(&self, ctx: &ToolContext, input_value: Value) -> Result<ToolOutput, ToolError> {
        let i = input(&input_value)?;
        self.backend
            .prompt_allowed(&i.prompt)
            .map_err(ToolError::Execution)?;
        let rel = i.rel_path()?;
        let bot = ctx.bot_id.as_deref();
        // Judge the destination (and reserve quota room for the largest image) before paying.
        self.files
            .check_new_in_workspace(bot, &rel, MAX_SAVED_IMAGE_BYTES as u64)?;
        let generated = self
            .backend
            .generate(&ctx.run_id, bot, &i.call())
            .await
            .map_err(ToolError::Execution)?;
        let png = normalize_png(&generated.bytes).map_err(ToolError::Execution)?;
        let saved = self.files.write_new_in_workspace(bot, &rel, &png)?;
        note_preview(&ctx.run_id, &saved);
        let shown = saved
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // The folder as the model wrote it, with the saved name (`-N` when taken); `/` on
        // every OS so the reply reads the same everywhere.
        let rel_saved = rel
            .trim()
            .rsplit_once(['/', '\\'])
            .map_or(shown.clone(), |(dir, _)| {
                format!("{}/{shown}", dir.replace('\\', "/"))
            });
        let mut text = format!(
            "saved image to workspace path {rel_saved} ({bytes} bytes, model {model})",
            bytes = png.len(),
            model = generated.model,
        );
        if let Some(revised) = generated.revised_prompt.filter(|s| !s.is_empty()) {
            let _ = write!(text, "\nrevised_prompt: {revised}");
        }
        let spill = saved
            .parent()
            .map_or_else(std::env::temp_dir, |p| p.join(".spill"));
        Ok(finish_text(ctx, &spill, text))
    }
}

/// Decode the provider's bytes under size, pixel and memory limits and re-encode them as a
/// plain PNG (no metadata chunks carried over). Anything that is not a supported image, or is
/// too large, is refused.
fn normalize_png(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.is_empty() || bytes.len() > provider_catalog::MAX_IMAGE_BYTES {
        return Err("the provider's image is empty or too large".into());
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "could not read the provider's image".to_owned())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let img = reader
        .decode()
        .map_err(|e| format!("could not decode the provider's image: {e}"))?;
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(
            img.as_bytes(),
            img.width(),
            img.height(),
            img.color().into(),
        )
        .map_err(|e| e.to_string())?;
    if out.len() > MAX_SAVED_IMAGE_BYTES {
        return Err("the image is too large to save".into());
    }
    Ok(out)
}

#[cfg(test)]
#[path = "image_generate_tests.rs"]
mod tests;
