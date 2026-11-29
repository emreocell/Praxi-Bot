//! Host wiring for [`builtin_tools::ImageGenerateBackend`]: provider config and
//! credentials from the secret store, the provider's price list, and the usage
//! ledger with its spend-limit reservation.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use builtin_tools::{GeneratedImage, ImageCall, ImageGenerateBackend, ImagePlan};
use protocol::RunId;
use provider_catalog::{
    Catalog, ImageGenerateRequest, ImageQuote, ModelRef, OpenAiCompatConfig, ProviderConfig,
    ProviderEntry, ProviderError, ProviderSettings, config_path, quote_image,
};
use secret_store::SecretStore;

use crate::shared::Shared;
use crate::usage::{CallGuard, CallPurpose};

pub(crate) struct LoopImageGenerate {
    pub(crate) sh: Weak<Shared>,
    pub(crate) catalog: Arc<Catalog>,
    pub(crate) store: Arc<dyn SecretStore>,
}

/// A configured, enabled provider of `model` and the priced call to it.
struct Resolved {
    settings: ProviderSettings,
    entry: ProviderEntry,
    model_ref: ModelRef,
    quote: ImageQuote,
}

/// Errors where the provider refused the request before doing (and billing)
/// the work. Anything else (a timeout, a dropped connection, a 5xx, an
/// oversized or undecodable answer) may have been billed and is charged.
fn not_billed(error: &ProviderError) -> bool {
    match error {
        ProviderError::Auth(_)
        | ProviderError::RateLimited { .. }
        | ProviderError::Quota
        | ProviderError::InvalidRequest(_)
        | ProviderError::Unsupported { .. }
        | ProviderError::ContentFilter(_) => true,
        ProviderError::Api { status, .. } => (400..500).contains(status),
        ProviderError::RetryAfter { source, .. } => not_billed(source),
        _ => false,
    }
}

impl LoopImageGenerate {
    fn resolve(&self, sh: &Shared, call: &ImageCall<'_>) -> Result<Resolved, String> {
        let model_ref = ModelRef(call.model.to_owned());
        let provider_id = model_ref.provider().ok_or_else(|| {
            "model must be provider/model (for example openai/gpt-image-1)".to_owned()
        })?;
        let provider_cfg = ProviderConfig::load(&config_path(sh.storage.data_dir()))
            .map_err(|_| "provider settings could not be read".to_owned())?;
        let settings = provider_cfg
            .providers
            .iter()
            .find(|p| p.enabled && p.id == provider_id)
            .cloned()
            .ok_or_else(|| format!("provider {provider_id} is not configured or enabled"))?;
        let entry = settings
            .custom
            .clone()
            .or_else(|| self.catalog.get(provider_id).cloned())
            .ok_or_else(|| format!("provider {provider_id} is not in the catalog"))?;
        let quote = quote_image(
            &entry,
            model_ref.model(),
            call.size,
            call.quality,
            call.prompt.len(),
        )
        .map_err(|e| e.to_string())?;
        Ok(Resolved {
            settings,
            entry,
            model_ref,
            quote,
        })
    }
}

#[async_trait]
impl ImageGenerateBackend for LoopImageGenerate {
    fn prompt_allowed(&self, prompt: &str) -> Result<(), String> {
        let Some(sh) = self.sh.upgrade() else {
            return Err("agent loop is not available".into());
        };
        if secret_store::screen_inbound(prompt).is_some()
            || sh
                .cfg
                .redactor
                .as_ref()
                .is_some_and(|redactor| redactor.contains_secret(prompt))
        {
            return Err(
                "prompt was refused because it looks like a secret; describe the image without secrets"
                    .into(),
            );
        }
        Ok(())
    }

    fn plan(&self, call: &ImageCall<'_>) -> Result<ImagePlan, String> {
        let sh = self
            .sh
            .upgrade()
            .ok_or_else(|| "agent loop is not available".to_owned())?;
        let r = self.resolve(&sh, call)?;
        Ok(ImagePlan {
            host: r.quote.host,
            cost_usd: r.quote.usd,
            size: r.quote.size,
            quality: r.quote.quality,
        })
    }

    async fn generate(
        &self,
        run_id: &str,
        bot_id: Option<&str>,
        call: &ImageCall<'_>,
    ) -> Result<GeneratedImage, String> {
        let sh = self
            .sh
            .upgrade()
            .ok_or_else(|| "agent loop is not available".to_owned())?;
        let run_id = uuid::Uuid::parse_str(run_id)
            .map(RunId)
            .map_err(|_| "invalid run id".to_owned())?;
        let ctx = sh
            .runs
            .lock()
            .get(&run_id)
            .cloned()
            .ok_or_else(|| "run context is not available".to_owned())?;
        if let Some(bot) = bot_id
            && ctx.bot_id.to_string() != bot
        {
            return Err("bot id does not match this run".into());
        }
        // Priced again from the current settings: what is reserved and sent is
        // exactly what was priced, never what an earlier card showed.
        let r = self.resolve(&sh, call)?;
        let image = r
            .settings
            .build_image_provider(&r.entry, self.store.as_ref(), OpenAiCompatConfig::default())
            .map_err(|e| e.to_string())?;
        // The adapter contacts its configured endpoint only (no redirects,
        // guarded DNS); that endpoint must be the priced provider API host.
        let endpoint_host = image
            .endpoint_identity()
            .ok()
            .and_then(|id| url::Url::parse(&id).ok())
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
        if endpoint_host.as_deref() != Some(r.quote.host.as_str()) {
            return Err("the provider endpoint is not the priced API host".into());
        }
        let req = ImageGenerateRequest {
            model: ModelRef(format!(
                "{}/{}",
                r.model_ref.provider().unwrap_or_default(),
                r.quote.model
            )),
            prompt: call.prompt.to_owned(),
            size: r.quote.size.clone(),
            quality: r.quote.quality.clone(),
            format: image.default_wire_format(&r.quote.model),
        };
        // Reserve the price against the monthly and per-bot limits (atomic),
        // then settle it in the usage ledger when the guard drops.
        let mut guard = CallGuard::start_priced(
            &sh,
            &ctx,
            call.model,
            CallPurpose::ImageGeneration,
            r.quote.usd,
        )?;
        let response = match image.generate(req).await {
            Ok(response) => response,
            Err(error) => {
                if not_billed(&error) {
                    guard.not_charged();
                }
                return Err(error.to_string());
            }
        };
        drop(guard);
        Ok(GeneratedImage {
            bytes: response.bytes,
            mime_type: response.mime_type,
            model: call.model.to_owned(),
            revised_prompt: response.revised_prompt,
        })
    }
}

#[cfg(test)]
#[path = "image_generate_tests.rs"]
mod tests;
