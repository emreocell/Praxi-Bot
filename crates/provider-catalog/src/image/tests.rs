use base64::Engine;
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header, method, path},
};

use super::*;
use crate::image::pricing::*;
use crate::{
    Auth, CompatFlags, ModelCapabilities, OpenAiCompatConfig, ProviderEntry, ProviderKind,
    build_image_provider, provider::ModelRef,
};

fn entry(base: &str, kind: ProviderKind) -> ProviderEntry {
    ProviderEntry {
        id: "test".into(),
        kind,
        base_url: base.into(),
        auth: Auth::None,
        capabilities: ModelCapabilities {
            tools: false,
            vision: false,
            streaming: false,
            json_mode: false,
        },
        compat_flags: CompatFlags::default(),
        models_endpoint: None,
        models: Vec::new(),
    }
}

fn openai_request() -> ImageGenerateRequest {
    ImageGenerateRequest {
        model: ModelRef("test/gpt-image-1".into()),
        prompt: "a red circle".into(),
        size: Some("1024x1024".into()),
        quality: Some("low".into()),
        format: ImageWireFormat::OpenAiImages,
    }
}

#[tokio::test]
async fn openai_returns_decoded_png_bytes() {
    let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/images/generations"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_json(json!({
            "model": "gpt-image-1",
            "prompt": "a red circle",
            "n": 1,
            "size": "1024x1024",
            "quality": "low",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"b64_json": b64}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let provider = build_image_provider(
        &entry(&server.uri(), ProviderKind::OpenAiCompatible),
        OpenAiCompatConfig::default(),
        Some("test-key".into()),
    )
    .unwrap();
    let out = provider.generate(openai_request()).await.unwrap();
    assert_eq!(out.bytes, png);
    assert_eq!(out.mime_type, "image/png");
}

#[tokio::test]
async fn dall_e_asks_for_base64_not_a_url() {
    let png = vec![0x89, b'P', b'N', b'G'];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/images/generations"))
        .and(body_json(json!({
            "model": "dall-e-3",
            "prompt": "a red circle",
            "n": 1,
            "response_format": "b64_json",
            "size": "1024x1024",
            "quality": "standard",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"b64_json": b64}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let provider = build_image_provider(
        &entry(&server.uri(), ProviderKind::OpenAiCompatible),
        OpenAiCompatConfig::default(),
        None,
    )
    .unwrap();
    let mut req = openai_request();
    req.model = ModelRef("test/dall-e-3".into());
    req.quality = Some("standard".into());
    assert_eq!(provider.generate(req).await.unwrap().bytes, png);
}

#[tokio::test]
async fn oversized_response_is_refused_before_decoding() {
    let server = MockServer::start().await;
    let huge = "A".repeat(MAX_IMAGE_RESPONSE_BYTES + 1);
    Mock::given(method("POST"))
        .and(path("/images/generations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"b64_json": huge}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    let provider = build_image_provider(
        &entry(&server.uri(), ProviderKind::OpenAiCompatible),
        OpenAiCompatConfig::default(),
        None,
    )
    .unwrap();
    let err = provider.generate(openai_request()).await.unwrap_err();
    assert!(err.to_string().contains("limit"), "{err}");
}

#[test]
fn oversized_base64_is_refused_without_decoding() {
    let too_big = "A".repeat(MAX_IMAGE_BYTES.div_ceil(3) * 4 + 4);
    assert!(decode_base64_image(&too_big).is_err());
    assert!(decode_base64_image("").is_err());
    assert!(decode_base64_image("not base64!").is_err());
    assert_eq!(
        decode_base64_image("iVBORw==").unwrap(),
        vec![0x89, b'P', b'N', b'G']
    );
}

#[tokio::test]
async fn imagen_refuses_size_and_quality() {
    let provider = build_image_provider(
        &entry(
            "https://generativelanguage.googleapis.com/v1beta",
            ProviderKind::Gemini,
        ),
        OpenAiCompatConfig::default(),
        Some("k".into()),
    )
    .unwrap();
    let req = ImageGenerateRequest {
        model: ModelRef("test/imagen-4.0-generate-001".into()),
        prompt: "a cat".into(),
        size: Some("1024x1024".into()),
        quality: None,
        format: ImageWireFormat::GeminiImagen,
    };
    assert!(provider.generate(req).await.is_err());
}

fn priced(base: &str, kind: ProviderKind) -> ProviderEntry {
    entry(base, kind)
}

#[test]
fn openai_quotes_make_defaults_explicit_and_price_each_tuple() {
    let openai = priced("https://api.openai.com/v1", ProviderKind::OpenAiCompatible);
    let q = quote_image(&openai, "gpt-image-1", None, None, 0).unwrap();
    assert_eq!(q.host, OPENAI_IMAGE_HOST);
    assert_eq!(q.size.as_deref(), Some("1024x1024"));
    assert_eq!(q.quality.as_deref(), Some("medium"));
    assert!((q.usd - 0.042).abs() < 1e-9);
    let q = quote_image(&openai, "gpt-image-1", Some("1536x1024"), Some("high"), 0).unwrap();
    assert!((q.usd - 0.25).abs() < 1e-9);
    // The prompt's text input is billed per token; bytes bound the tokens.
    let q = quote_image(&openai, "gpt-image-1", None, Some("low"), 1_000_000).unwrap();
    assert!((q.usd - (0.011 + 5.0)).abs() < 1e-9);
    let q = quote_image(&openai, "dall-e-3", Some("1792x1024"), Some("hd"), 500).unwrap();
    assert!((q.usd - 0.12).abs() < 1e-9);
    let q = quote_image(&openai, "dall-e-2", Some("256x256"), None, 0).unwrap();
    assert_eq!(q.quality, None);
    assert!((q.usd - 0.016).abs() < 1e-9);
    let q = quote_image(
        &openai,
        "gpt-image-1-mini",
        Some("1024x1536"),
        Some("high"),
        0,
    )
    .unwrap();
    assert!((q.usd - 0.052).abs() < 1e-9);
}

#[test]
fn unknown_or_unpriced_image_calls_fail_closed() {
    let openai = priced("https://api.openai.com/v1", ProviderKind::OpenAiCompatible);
    for (model, size, quality) in [
        ("gpt-image-9", None, None),
        ("gpt-image-1", Some("auto"), None),
        ("gpt-image-1", Some("4096x4096"), None),
        ("gpt-image-1", None, Some("auto")),
        ("gpt-image-1", None, Some("hd")),
        ("dall-e-2", None, Some("standard")),
        ("", None, None),
    ] {
        let err = quote_image(&openai, model, size, quality, 10).unwrap_err();
        assert!(
            err.to_string().contains("cost is not known"),
            "{model}: {err}"
        );
    }
    // Same model names behind another host (a router, proxy or look-alike) are not priced.
    for base in [
        "https://openrouter.ai/api/v1",
        "http://api.openai.com/v1",
        "https://api.openai.com:8443/v1",
        "https://api.openai.com.evil.example/v1",
        "http://127.0.0.1:9/v1",
    ] {
        let other = priced(base, ProviderKind::OpenAiCompatible);
        assert!(
            quote_image(&other, "gpt-image-1", None, None, 0).is_err(),
            "{base}"
        );
    }
    // The Gemini host only prices Imagen through the native Gemini adapter.
    let compat = priced(
        "https://generativelanguage.googleapis.com/v1beta/openai",
        ProviderKind::OpenAiCompatible,
    );
    assert!(quote_image(&compat, "imagen-4.0-generate-001", None, None, 0).is_err());
}

#[test]
fn imagen_quotes_are_flat_and_take_no_size() {
    let gemini = priced(
        "https://generativelanguage.googleapis.com/v1beta",
        ProviderKind::Gemini,
    );
    let q = quote_image(
        &gemini,
        "models/imagen-4.0-ultra-generate-001",
        None,
        None,
        8000,
    )
    .unwrap();
    assert_eq!(q.model, "imagen-4.0-ultra-generate-001");
    assert_eq!(q.host, GEMINI_IMAGE_HOST);
    assert!((q.usd - 0.06).abs() < 1e-9);
    assert!(
        quote_image(
            &gemini,
            "imagen-4.0-generate-001",
            Some("1024x1024"),
            None,
            0
        )
        .is_err()
    );
    assert!(quote_image(&gemini, "gemini-2.5-flash-image", None, None, 0).is_err());
}

/// A paid image call takes its key from the secret store only: a provider whose key is
/// read from an environment variable (no saved key) is refused before any adapter exists.
#[test]
fn image_settings_take_the_key_only_from_the_secret_store() {
    use secret_store::{MemoryStore, SecretRef, SecretStore};
    let mut by_env = entry("https://api.openai.com/v1", ProviderKind::OpenAiCompatible);
    by_env.auth = Auth::ApiKeyEnv("PATH".into());
    let store = MemoryStore::new();
    let mut settings = crate::ProviderSettings::new("test", 0);
    let err = settings
        .build_image_provider(&by_env, &store, OpenAiCompatConfig::default())
        .err()
        .expect("an environment key is not used for a paid image call");
    assert!(matches!(err, ProviderError::Auth(_)), "{err:?}");

    let name = crate::api_key_secret_name("test");
    store.set(&name, "sk-stored-not-real").unwrap();
    settings.key = Some(SecretRef::new(name).unwrap());
    assert!(
        settings
            .build_image_provider(&by_env, &store, OpenAiCompatConfig::default())
            .is_ok()
    );
    settings.enabled = false;
    assert!(
        settings
            .build_image_provider(&by_env, &store, OpenAiCompatConfig::default())
            .is_err()
    );
}

/// A provider error that echoes the key back never carries it into our error text.
#[tokio::test]
async fn provider_errors_do_not_echo_the_key() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/images/generations"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "error": {"message": "Incorrect API key provided: sk-echoed-SECRET123"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let provider = build_image_provider(
        &entry(&server.uri(), ProviderKind::OpenAiCompatible),
        OpenAiCompatConfig::default(),
        Some("sk-echoed-SECRET123".into()),
    )
    .unwrap();
    let err = provider.generate(openai_request()).await.unwrap_err();
    assert!(!err.to_string().contains("SECRET123"), "{err}");
    assert!(!format!("{err:?}").contains("SECRET123"), "{err:?}");
}

/// The adapter talks to its configured host only: a redirect elsewhere is not followed.
#[tokio::test]
async fn redirects_are_never_followed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/images/generations"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("location", "https://evil.example/steal"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let provider = build_image_provider(
        &entry(&server.uri(), ProviderKind::OpenAiCompatible),
        OpenAiCompatConfig::default(),
        Some("test-key".into()),
    )
    .unwrap();
    assert!(provider.generate(openai_request()).await.is_err());
}
