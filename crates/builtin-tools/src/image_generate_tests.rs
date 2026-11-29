use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::{FsAccessProvider, FsScope};

type Hook = Box<dyn Fn() + Send + Sync>;

struct FakeBackend {
    bytes: Vec<u8>,
    calls: AtomicUsize,
    priced: bool,
    /// Runs while the "paid call" is in flight (to change the disk under the tool).
    during_call: Option<Hook>,
}

impl FakeBackend {
    fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            calls: AtomicUsize::new(0),
            priced: true,
            during_call: None,
        }
    }
}

#[async_trait]
impl ImageGenerateBackend for FakeBackend {
    fn prompt_allowed(&self, prompt: &str) -> Result<(), String> {
        if prompt.contains("SECRET") {
            Err("prompt must not contain secrets".into())
        } else {
            Ok(())
        }
    }

    fn plan(&self, call: &ImageCall<'_>) -> Result<ImagePlan, String> {
        if !self.priced || call.model.contains("unpriced") {
            return Err("image generation was refused because its cost is not known".into());
        }
        Ok(ImagePlan {
            host: "api.openai.com".into(),
            cost_usd: 0.042,
            size: Some("1024x1024".into()),
            quality: Some("medium".into()),
        })
    }

    async fn generate(
        &self,
        _: &str,
        _: Option<&str>,
        call: &ImageCall<'_>,
    ) -> Result<GeneratedImage, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = &self.during_call {
            hook();
        }
        Ok(GeneratedImage {
            bytes: self.bytes.clone(),
            mime_type: "image/png".into(),
            model: call.model.to_owned(),
            revised_prompt: None,
        })
    }
}

struct Ws(PathBuf);

impl FsAccessProvider for Ws {
    fn scope(&self, _: Option<&str>) -> FsScope {
        FsScope::Computer
    }

    fn bot_workspace(&self, bot: Option<&str>) -> Option<PathBuf> {
        bot.map(|_| self.0.clone())
    }
}

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    ws: PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    Env {
        _dir: dir,
        root,
        ws,
    }
}

fn gate(e: &Env) -> Arc<FileGate> {
    let (_, gate) = crate::files::tools_scoped_with_gate(
        &e.root.join("data"),
        &[],
        &[],
        Some(Arc::new(Ws(e.ws.clone()))),
        Some(e.root.clone()),
        None,
    );
    Arc::new(gate)
}

fn ctx() -> ToolContext {
    ToolContext {
        run_id: uuid::Uuid::now_v7().to_string(),
        bot_id: Some("00000000-0000-0000-0000-000000000001".into()),
        ..ToolContext::default()
    }
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb([200, 10, 10]));
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for b in bytes {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A PNG header claiming `w` x `h` pixels (a decompression bomb's opening).
fn png_header(w: u32, h: u32) -> Vec<u8> {
    let mut chunk = b"IHDR".to_vec();
    chunk.extend_from_slice(&w.to_be_bytes());
    chunk.extend_from_slice(&h.to_be_bytes());
    chunk.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    out.extend_from_slice(&13u32.to_be_bytes());
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&crc32(&chunk).to_be_bytes());
    out
}

#[test]
fn spec_is_a_paid_write_with_a_closed_schema() {
    let e = env();
    let t = tool(Arc::new(FakeBackend::new(png(2, 2))), gate(&e));
    assert_eq!(t.spec().name, IMAGE_GENERATE);
    assert_eq!(t.spec().category, PermissionCategory::Money);
    assert_eq!(t.spec().effect, Effect::Write);
    assert_eq!(t.spec().input_schema["additionalProperties"], json!(false));
}

#[tokio::test]
async fn saves_a_reencoded_png_in_the_workspace_and_notes_preview() {
    let e = env();
    let t = tool(Arc::new(FakeBackend::new(png(3, 2))), gate(&e));
    let c = ctx();
    let out = t
        .call(
            &c,
            json!({"prompt": "circle", "model": "openai/gpt-image-1", "path": "generated/t.png"}),
        )
        .await
        .unwrap();
    assert_eq!(out.content.len(), 1);
    let saved = e.ws.join("generated/t.png");
    let prev = take_preview(&c.run_id).preview.expect("preview path");
    // Same file (Windows may spell one of them as a verbatim `\\?\` path).
    assert_eq!(
        std::fs::canonicalize(&prev).unwrap(),
        std::fs::canonicalize(&saved).unwrap()
    );
    let img = image::load_from_memory(&std::fs::read(&saved).unwrap()).unwrap();
    assert_eq!((img.width(), img.height()), (3, 2));
}

#[tokio::test]
async fn an_existing_file_is_never_overwritten() {
    let e = env();
    std::fs::create_dir_all(e.ws.join("generated")).unwrap();
    std::fs::write(e.ws.join("generated/a.png"), b"keep").unwrap();
    let t = tool(Arc::new(FakeBackend::new(png(2, 2))), gate(&e));
    let out = t
        .call(
            &ctx(),
            json!({"prompt": "x", "model": "openai/gpt-image-1", "path": "generated/a.png"}),
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(e.ws.join("generated/a.png")).unwrap(),
        b"keep"
    );
    assert!(e.ws.join("generated/a-1.png").exists());
    let text = serde_json::to_string(&out.content).unwrap();
    assert!(text.contains("generated/a-1.png"), "{text}");
}

#[tokio::test]
async fn secrets_and_bad_paths_are_refused_before_anything_is_paid() {
    let e = env();
    let backend = Arc::new(FakeBackend::new(png(2, 2)));
    let t = tool(backend.clone(), gate(&e));
    let bad = [
        json!({"prompt": "SECRET key", "model": "openai/gpt-image-1"}),
        json!({"prompt": "", "model": "openai/gpt-image-1"}),
        json!({"prompt": "x".repeat(provider_catalog::MAX_IMAGE_PROMPT_CHARS + 1), "model": "openai/gpt-image-1"}),
        json!({"prompt": "x", "model": "openai/gpt-image-1", "path": "../escape.png"}),
        json!({"prompt": "x", "model": "openai/gpt-image-1", "path": "a/../../escape.png"}),
        json!({"prompt": "x", "model": "openai/gpt-image-1", "path": "/tmp/abs.png"}),
        json!({"prompt": "x", "model": "openai/gpt-image-1", "path": "notes.txt"}),
        json!({"prompt": "x", "model": "openai/gpt-image-1", "path": ".ssh/key.png"}),
        json!({"prompt": "x", "model": "openai/gpt-image-1", "n": 4}),
    ];
    for input in bad {
        assert!(t.call(&ctx(), input.clone()).await.is_err(), "{input}");
    }
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        0,
        "nothing was paid for"
    );
    assert!(!e.root.join("escape.png").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_out_of_the_workspace_is_refused_before_paying() {
    let e = env();
    let outside = e.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, e.ws.join("out")).unwrap();
    let backend = Arc::new(FakeBackend::new(png(2, 2)));
    let t = tool(backend.clone(), gate(&e));
    let err = t
        .call(
            &ctx(),
            json!({"prompt": "x", "model": "openai/gpt-image-1", "path": "out/x.png"}),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ToolError::PermissionDenied(_) | ToolError::Execution(_)
        ),
        "{err:?}"
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    assert!(!outside.join("x.png").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_swapped_in_during_the_paid_call_is_not_written_through() {
    let e = env();
    let outside = e.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(e.ws.join("generated")).unwrap();
    let (dir, target) = (e.ws.join("generated"), outside.clone());
    let mut backend = FakeBackend::new(png(2, 2));
    backend.during_call = Some(Box::new(move || {
        std::fs::remove_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
    }));
    let backend = Arc::new(backend);
    let t = tool(backend.clone(), gate(&e));
    let result = t
        .call(
            &ctx(),
            json!({"prompt": "x", "model": "openai/gpt-image-1", "path": "generated/x.png"}),
        )
        .await;
    assert!(result.is_err(), "the write must be refused");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        0,
        "nothing escaped"
    );
}

#[tokio::test]
async fn oversized_or_invalid_provider_images_are_refused() {
    for bytes in [
        png_header(100_000, 100_000),
        png_header(MAX_IMAGE_SIDE + 1, 1),
        b"not an image at all".to_vec(),
        Vec::new(),
        vec![0u8; provider_catalog::MAX_IMAGE_BYTES + 1],
    ] {
        let e = env();
        let t = tool(Arc::new(FakeBackend::new(bytes)), gate(&e));
        let err = t
            .call(
                &ctx(),
                json!({"prompt": "x", "model": "openai/gpt-image-1"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Execution(_)), "{err:?}");
        let generated = e.ws.join("generated");
        assert!(
            !generated.exists() || std::fs::read_dir(&generated).unwrap().count() == 0,
            "nothing was saved"
        );
    }
}

#[tokio::test]
async fn unpriced_calls_are_refused_before_the_card_and_name_no_host() {
    let e = env();
    let backend = Arc::new(FakeBackend::new(png(2, 2)));
    let t = tool(backend.clone(), gate(&e));
    let input = json!({"prompt": "x", "model": "openai/unpriced-model"});
    assert!(t.approval_details(&ctx(), &input).await.is_err());
    assert_eq!(t.egress_host(&input), None);
    let priced = json!({"prompt": "x", "model": "openai/gpt-image-1"});
    let details = t.approval_details(&ctx(), &priced).await.unwrap().unwrap();
    assert_eq!(details["host"], "api.openai.com");
    assert_eq!(details["cost_usd"], json!(0.042));
    assert_eq!(details["quality"], "medium");
    assert_eq!(t.egress_host(&priced).as_deref(), Some("api.openai.com"));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn without_a_workspace_nothing_is_paid_for() {
    let e = env();
    let backend = Arc::new(FakeBackend::new(png(2, 2)));
    let t = tool(backend.clone(), gate(&e));
    let no_bot = ToolContext::default();
    assert!(
        t.call(
            &no_bot,
            json!({"prompt": "x", "model": "openai/gpt-image-1"})
        )
        .await
        .is_err()
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}
