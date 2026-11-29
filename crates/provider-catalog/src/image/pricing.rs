//! Per-image prices of the image models we can bill accurately.
//!
//! A price is only known for an exact (provider host, model, size, quality)
//! tuple sent to the provider's own API host. Anything else (a proxy or router
//! endpoint, a custom host, a dated or unlisted model, `auto` size or quality)
//! has no price here and is refused by the caller: an image call is never
//! treated as free. Prices are the providers' published list prices (USD per
//! image, plus the text-input rate for models that bill prompt tokens).

use reqwest::Url;

use crate::{ProviderEntry, ProviderError, ProviderKind};

/// `OpenAI`'s API host: the only host the `OpenAI` table applies to.
pub const OPENAI_IMAGE_HOST: &str = "api.openai.com";
/// Google's Gemini API host: the only host the Imagen table applies to.
pub const GEMINI_IMAGE_HOST: &str = "generativelanguage.googleapis.com";

/// What one image call will cost and exactly what it must send to cost that.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageQuote {
    /// Upper bound of the provider charge for this one call (USD).
    pub usd: f64,
    /// The only host the call may contact.
    pub host: String,
    /// Bare model id sent on the wire.
    pub model: String,
    /// Size sent on the wire (`None`: the API takes no size).
    pub size: Option<String>,
    /// Quality sent on the wire (`None`: the API takes no quality).
    pub quality: Option<String>,
}

/// `(size, [(quality, usd)])` rows of one model.
type SizeRows = &'static [(&'static str, &'static [(&'static str, f64)])];

struct OpenAiModel {
    id: &'static str,
    default_size: &'static str,
    /// `None` = the model takes no `quality` parameter.
    default_quality: Option<&'static str>,
    rows: SizeRows,
    /// USD per million text-input tokens (0 when the prompt is not billed).
    text_input_per_mtok: f64,
}

const OPENAI_MODELS: &[OpenAiModel] = &[
    OpenAiModel {
        id: "gpt-image-1",
        default_size: "1024x1024",
        default_quality: Some("medium"),
        rows: &[
            (
                "1024x1024",
                &[("low", 0.011), ("medium", 0.042), ("high", 0.167)],
            ),
            (
                "1024x1536",
                &[("low", 0.016), ("medium", 0.063), ("high", 0.25)],
            ),
            (
                "1536x1024",
                &[("low", 0.016), ("medium", 0.063), ("high", 0.25)],
            ),
        ],
        text_input_per_mtok: 5.0,
    },
    OpenAiModel {
        id: "gpt-image-1-mini",
        default_size: "1024x1024",
        default_quality: Some("medium"),
        rows: &[
            (
                "1024x1024",
                &[("low", 0.005), ("medium", 0.011), ("high", 0.036)],
            ),
            (
                "1024x1536",
                &[("low", 0.006), ("medium", 0.015), ("high", 0.052)],
            ),
            (
                "1536x1024",
                &[("low", 0.006), ("medium", 0.015), ("high", 0.052)],
            ),
        ],
        text_input_per_mtok: 2.0,
    },
    OpenAiModel {
        id: "dall-e-3",
        default_size: "1024x1024",
        default_quality: Some("standard"),
        rows: &[
            ("1024x1024", &[("standard", 0.04), ("hd", 0.08)]),
            ("1024x1792", &[("standard", 0.08), ("hd", 0.12)]),
            ("1792x1024", &[("standard", 0.08), ("hd", 0.12)]),
        ],
        text_input_per_mtok: 0.0,
    },
    OpenAiModel {
        id: "dall-e-2",
        default_size: "1024x1024",
        default_quality: None,
        rows: &[
            ("256x256", &[("", 0.016)]),
            ("512x512", &[("", 0.018)]),
            ("1024x1024", &[("", 0.02)]),
        ],
        text_input_per_mtok: 0.0,
    },
];

/// Imagen models on the Gemini API: flat price per image, no size or quality.
const IMAGEN_MODELS: &[(&str, f64)] = &[
    ("imagen-3.0-generate-002", 0.03),
    ("imagen-4.0-fast-generate-001", 0.02),
    ("imagen-4.0-generate-001", 0.04),
    ("imagen-4.0-ultra-generate-001", 0.06),
];

fn unpriced(why: &str) -> ProviderError {
    ProviderError::InvalidRequest(format!(
        "image generation was refused because its cost is not known ({why}); \
         the provider was not called"
    ))
}

/// HTTPS host of `entry`'s endpoint, or `None` for anything else.
fn https_host(entry: &ProviderEntry) -> Option<String> {
    let identity = crate::embedding::endpoint_identity(&entry.base_url).ok()?;
    let url = Url::parse(&identity).ok()?;
    if url.scheme() != "https" || url.port().is_some() {
        return None;
    }
    url.host_str().map(str::to_ascii_lowercase)
}

/// Price one image from `entry` with `model` (bare id, no provider prefix).
///
/// `size` and `quality` are what the caller asked for; the quote carries the
/// values the request must actually send (defaults made explicit), so the
/// provider can never pick a more expensive default than the one priced.
/// `prompt_bytes` bounds the text-input tokens of models that bill them.
///
/// # Errors
/// [`ProviderError::InvalidRequest`] when the endpoint, model, size or
/// quality has no known price (fail closed).
pub fn quote_image(
    entry: &ProviderEntry,
    model: &str,
    size: Option<&str>,
    quality: Option<&str>,
    prompt_bytes: usize,
) -> Result<ImageQuote, ProviderError> {
    let host =
        https_host(entry).ok_or_else(|| unpriced("the endpoint is not a known HTTPS API"))?;
    match (&entry.kind, host.as_str()) {
        (ProviderKind::OpenAiCompatible, OPENAI_IMAGE_HOST) => {
            quote_openai(model, size, quality, prompt_bytes, host)
        }
        (ProviderKind::Gemini, GEMINI_IMAGE_HOST) => quote_imagen(model, size, quality, host),
        _ => Err(unpriced(
            "only the OpenAI and Gemini APIs have known image prices",
        )),
    }
}

#[allow(clippy::cast_precision_loss)]
fn quote_openai(
    model: &str,
    size: Option<&str>,
    quality: Option<&str>,
    prompt_bytes: usize,
    host: String,
) -> Result<ImageQuote, ProviderError> {
    let m = OPENAI_MODELS
        .iter()
        .find(|m| m.id == model)
        .ok_or_else(|| unpriced("this image model is not in the price list"))?;
    let size = size.map_or(m.default_size, str::trim);
    let qualities = m
        .rows
        .iter()
        .find(|(s, _)| *s == size)
        .map(|(_, q)| *q)
        .ok_or_else(|| unpriced("this image size is not in the price list"))?;
    let quality = match (m.default_quality, quality.map(str::trim)) {
        (None, None) => None,
        (None, Some(_)) => return Err(unpriced("this model takes no quality setting")),
        (Some(default), asked) => Some(asked.unwrap_or(default)),
    };
    let per_image = qualities
        .iter()
        .find(|(q, _)| *q == quality.unwrap_or(""))
        .map(|(_, usd)| *usd)
        .ok_or_else(|| unpriced("this image quality is not in the price list"))?;
    // One token is at least one byte of text, so bytes bound the tokens billed.
    let text = prompt_bytes as f64 * m.text_input_per_mtok / 1_000_000.0;
    Ok(ImageQuote {
        usd: per_image + text,
        host,
        model: m.id.to_owned(),
        size: Some(size.to_owned()),
        quality: quality.map(str::to_owned),
    })
}

fn quote_imagen(
    model: &str,
    size: Option<&str>,
    quality: Option<&str>,
    host: String,
) -> Result<ImageQuote, ProviderError> {
    let model = model.strip_prefix("models/").unwrap_or(model);
    let usd = IMAGEN_MODELS
        .iter()
        .find(|(id, _)| *id == model)
        .map(|(_, usd)| *usd)
        .ok_or_else(|| unpriced("this image model is not in the price list"))?;
    if size.is_some() || quality.is_some() {
        return Err(unpriced("Imagen takes no size or quality setting here"));
    }
    Ok(ImageQuote {
        usd,
        host,
        model: model.to_owned(),
        size: None,
        quality: None,
    })
}
