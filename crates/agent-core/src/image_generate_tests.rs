//! Paid image calls: priced from the price list, reserved against the spend
//! limits before the provider is contacted, settled in the usage ledger.

use std::sync::Arc;

use builtin_tools::{ImageCall, ImageGenerateBackend};
use permission_engine::Policy;
use provider_catalog::{
    Auth, CompatFlags, ModelCapabilities, ProviderConfig, ProviderEntry, ProviderKind,
    ProviderSettings, api_key_secret_name, config_path,
};
use secret_store::{MemoryStore, SecretRef, SecretStore};
use serde_json::json;

use super::LoopImageGenerate;
use crate::AgentLoop;
use crate::bot_limits::{BOT_LIMIT_REACHED, BotLimits};
use crate::spend::SPEND_LIMIT_REACHED;
use crate::tests::{Env, Fake, cfg, make_loop, profile, setup};
use crate::usage::{CallGuard, CallPurpose};

const MODEL: &str = "openai/gpt-image-1";

fn started(lp: &AgentLoop, env: &Env) -> Arc<crate::shared::RunCtx> {
    let id = lp
        .rt
        .create_run(env.user, env.bot, Some(env.chat), "turn")
        .unwrap();
    let row = env.storage.get_run(id).unwrap().unwrap();
    lp.sh.ctx(&row).unwrap()
}

fn agent(env: &Env) -> AgentLoop {
    let fake = Fake::new(vec![]);
    make_loop(
        &env.storage,
        env.bot,
        &fake,
        &[],
        profile(""),
        cfg(Policy::full()),
    )
}

fn usage_rows(env: &Env) -> Vec<serde_json::Value> {
    env.storage
        .list_audit(env.user)
        .unwrap()
        .into_iter()
        .filter(|a| a.action == "usage")
        .map(|a| a.detail)
        .collect()
}

fn actions(env: &Env) -> Vec<String> {
    env.storage
        .list_audit(env.user)
        .unwrap()
        .into_iter()
        .map(|a| a.action)
        .collect()
}

#[tokio::test]
async fn a_priced_call_is_recorded_at_its_price_and_counts_toward_the_month() {
    let env = setup();
    let lp = agent(&env);
    let ctx = started(&lp, &env);
    let guard =
        CallGuard::start_priced(&lp.sh, &ctx, MODEL, CallPurpose::ImageGeneration, 0.25).unwrap();
    drop(guard);
    let rows = usage_rows(&env);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["cost_usd"], json!(0.25));
    assert_eq!(rows[0]["purpose"], json!("image_generation"));
    assert_eq!(rows[0]["cost_source"], json!("price_list"));
    let spent = lp.spend_status(env.user).unwrap().spent_usd;
    assert!((spent - 0.25).abs() < 1e-9, "{spent}");
}

#[tokio::test]
async fn an_unknown_price_is_refused_never_free() {
    let env = setup();
    let lp = agent(&env);
    let ctx = started(&lp, &env);
    for usd in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        let err = CallGuard::start_priced(&lp.sh, &ctx, MODEL, CallPurpose::ImageGeneration, usd)
            .err()
            .expect("refused");
        assert!(err.contains("not known"), "{err}");
    }
    assert_eq!(usage_rows(&env), Vec::<serde_json::Value>::new());
}

#[tokio::test]
async fn parallel_priced_calls_cannot_overshoot_the_monthly_limit() {
    let env = setup();
    let lp = agent(&env);
    lp.set_spend_limit(Some(1.0));
    let (a, b) = (started(&lp, &env), started(&lp, &env));
    // $0.60 fits once in $1.00; the in-flight reservation must stop the second.
    let first =
        CallGuard::start_priced(&lp.sh, &a, MODEL, CallPurpose::ImageGeneration, 0.6).unwrap();
    let second = CallGuard::start_priced(&lp.sh, &b, MODEL, CallPurpose::ImageGeneration, 0.6);
    let err = second.err().expect("second call must be refused");
    assert!(err.contains(SPEND_LIMIT_REACHED), "{err}");
    drop(first);
    // Settled: $0.60 is now recorded, so another $0.60 is still refused.
    let third = CallGuard::start_priced(&lp.sh, &b, MODEL, CallPurpose::ImageGeneration, 0.6);
    assert!(third.is_err());
    // A cheaper call that fits is admitted.
    assert!(CallGuard::start_priced(&lp.sh, &b, MODEL, CallPurpose::ImageGeneration, 0.3).is_ok());
    assert!(actions(&env).iter().any(|a| a == "spend.limit_blocked"));
}

#[tokio::test]
async fn many_concurrent_priced_calls_admit_exactly_what_fits() {
    let env = setup();
    let lp = agent(&env);
    lp.set_spend_limit(Some(1.0));
    let ctxs: Vec<_> = (0..8).map(|_| started(&lp, &env)).collect();
    let sh = lp.sh.clone();
    let handles: Vec<_> = ctxs
        .into_iter()
        .map(|ctx| {
            let sh = sh.clone();
            std::thread::spawn(move || {
                CallGuard::start_priced(&sh, &ctx, MODEL, CallPurpose::ImageGeneration, 0.3).ok()
            })
        })
        .collect();
    let admitted: Vec<_> = handles
        .into_iter()
        .filter_map(|h| h.join().unwrap())
        .collect();
    assert_eq!(admitted.len(), 3, "3 x $0.30 fit in $1.00, a 4th would not");
    drop(admitted);
    let spent = lp.spend_status(env.user).unwrap().spent_usd;
    assert!(spent <= 1.0 + 1e-9, "{spent}");
}

#[tokio::test]
async fn the_bot_hard_limit_counts_the_image_price() {
    let env = setup();
    let mut limits = BotLimits::default();
    limits.daily.hard_usd = Some(0.05);
    env.storage
        .set_bot_spend_limits(
            env.user,
            env.bot,
            &serde_json::to_string(&limits).unwrap(),
            &json!({}),
        )
        .unwrap();
    let lp = agent(&env);
    let (a, b) = (started(&lp, &env), started(&lp, &env));
    let first =
        CallGuard::start_priced(&lp.sh, &a, MODEL, CallPurpose::ImageGeneration, 0.042).unwrap();
    let err = CallGuard::start_priced(&lp.sh, &b, MODEL, CallPurpose::ImageGeneration, 0.042)
        .err()
        .expect("the bot's daily cap has room for one image only");
    assert!(err.contains(BOT_LIMIT_REACHED), "{err}");
    drop(first);
    assert!(
        CallGuard::start_priced(&lp.sh, &b, MODEL, CallPurpose::ImageGeneration, 0.042).is_err()
    );
}

#[tokio::test]
async fn a_refusal_the_provider_does_not_bill_is_recorded_at_no_cost() {
    let env = setup();
    let lp = agent(&env);
    let ctx = started(&lp, &env);
    let mut guard =
        CallGuard::start_priced(&lp.sh, &ctx, MODEL, CallPurpose::ImageGeneration, 0.25).unwrap();
    guard.not_charged();
    drop(guard);
    assert_eq!(usage_rows(&env)[0]["cost_usd"], json!(0.0));
    assert!(super::not_billed(&provider_catalog::ProviderError::Api {
        status: 400,
        message: String::new()
    }));
    assert!(!super::not_billed(
        &provider_catalog::ProviderError::Timeout
    ));
    assert!(!super::not_billed(
        &provider_catalog::ProviderError::Upstream {
            status: 502,
            message: String::new()
        }
    ));
}

fn entry(base_url: &str, kind: ProviderKind) -> ProviderEntry {
    ProviderEntry {
        id: "openai".into(),
        kind,
        base_url: base_url.into(),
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

/// Configure provider `openai` at `base_url`; its key in the store when `key`.
fn backend(lp: &AgentLoop, env: &Env, base_url: &str, key: bool) -> LoopImageGenerate {
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    let name = api_key_secret_name("openai");
    if key {
        store.set(&name, "sk-test-not-real-0000").unwrap();
    }
    let config = ProviderConfig {
        providers: vec![ProviderSettings {
            cli: None,
            id: "openai".into(),
            enabled: true,
            key: Some(SecretRef::new(name).unwrap()),
            default_model: None,
            added_at_ms: 0,
            custom: Some(entry(base_url, ProviderKind::OpenAiCompatible)),
            model_caps: std::collections::BTreeMap::new(),
        }],
        ..ProviderConfig::default()
    };
    config.save(&config_path(env.storage.data_dir())).unwrap();
    LoopImageGenerate {
        sh: Arc::downgrade(&lp.sh),
        catalog: Arc::new(provider_catalog::Catalog::default()),
        store,
    }
}

fn call(model: &str) -> ImageCall<'_> {
    ImageCall {
        model,
        prompt: "a red circle",
        size: None,
        quality: Some("low"),
    }
}

#[tokio::test]
async fn the_plan_prices_the_official_host_and_refuses_the_rest() {
    let env = setup();
    let lp = agent(&env);
    let b = backend(&lp, &env, "https://api.openai.com/v1", true);
    let plan = b.plan(&call(MODEL)).unwrap();
    assert_eq!(plan.host, "api.openai.com");
    assert!(plan.cost_usd >= 0.011, "{}", plan.cost_usd);
    assert_eq!(plan.size.as_deref(), Some("1024x1024"));
    assert!(b.plan(&call("openai/gpt-image-99")).is_err());
    assert!(b.plan(&call("missing/gpt-image-1")).is_err());
    assert!(b.plan(&call("gpt-image-1")).is_err());
    // The same model behind any other host has no price.
    let proxy = backend(&lp, &env, "https://proxy.example.com/v1", true);
    let err = proxy.plan(&call(MODEL)).unwrap_err();
    assert!(err.contains("cost is not known"), "{err}");
}

#[tokio::test]
async fn unpriced_or_keyless_calls_never_reach_the_ledger_or_the_network() {
    let env = setup();
    let lp = agent(&env);
    let ctx = started(&lp, &env);
    let run = ctx.run_id.to_string();
    let bot = env.bot.to_string();
    let proxy = backend(&lp, &env, "https://127.0.0.1:9/v1", true);
    assert!(
        proxy
            .generate(&run, Some(&bot), &call(MODEL))
            .await
            .is_err()
    );
    // Key not in the secret store: refused (no environment fallback), nothing reserved.
    let keyless = backend(&lp, &env, "https://api.openai.com/v1", false);
    let err = keyless
        .generate(&run, Some(&bot), &call(MODEL))
        .await
        .unwrap_err();
    assert!(!err.contains("sk-"), "{err}");
    assert!(!actions(&env).iter().any(|a| a == "llm.call_started"));
}

#[tokio::test]
async fn a_call_over_the_limit_is_refused_before_the_provider_is_contacted() {
    let env = setup();
    let lp = agent(&env);
    lp.set_spend_limit(Some(1.0));
    let ctx = started(&lp, &env);
    // Spend $0.99 first, so a $0.011+ image no longer fits.
    drop(CallGuard::start_priced(&lp.sh, &ctx, "x/y", CallPurpose::ImageGeneration, 0.99).unwrap());
    let b = backend(&lp, &env, "https://api.openai.com/v1", true);
    let err = b
        .generate(
            &ctx.run_id.to_string(),
            Some(&env.bot.to_string()),
            &call(MODEL),
        )
        .await
        .unwrap_err();
    assert!(err.contains(SPEND_LIMIT_REACHED), "{err}");
    assert!(!err.contains("sk-test"), "{err}");
    assert_eq!(
        usage_rows(&env).len(),
        1,
        "only the earlier call is recorded"
    );
}

#[tokio::test]
async fn a_run_of_another_bot_is_refused() {
    let env = setup();
    let lp = agent(&env);
    let ctx = started(&lp, &env);
    let b = backend(&lp, &env, "https://api.openai.com/v1", true);
    let other = protocol::BotId::new().to_string();
    let err = b
        .generate(&ctx.run_id.to_string(), Some(&other), &call(MODEL))
        .await
        .unwrap_err();
    assert!(err.contains("does not match"), "{err}");
}

// ---------- registration and approval through the real loop ----------

struct HostGate;

#[async_trait::async_trait]
impl builtin_tools::ToolGate for HostGate {
    async fn authorize(&self, _: &builtin_tools::GateRequest) -> Result<(), String> {
        Err("the loop replaces this gate".into())
    }
}

/// A backend that prices every `openai/gpt-image-1` call and counts paid calls.
#[derive(Default)]
struct Counting {
    paid: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ImageGenerateBackend for Counting {
    fn prompt_allowed(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn plan(&self, call: &ImageCall<'_>) -> Result<builtin_tools::ImagePlan, String> {
        if call.model != MODEL {
            return Err("image generation was refused because its cost is not known".into());
        }
        Ok(builtin_tools::ImagePlan {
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
        _: &ImageCall<'_>,
    ) -> Result<builtin_tools::GeneratedImage, String> {
        self.paid.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err("not in this test".into())
    }
}

fn scripted(env: &Env, script: Vec<crate::tests::Reply>, backend: Arc<Counting>) -> AgentLoop {
    let fake = Fake::new(script);
    let mut tools =
        builtin_tools::BuiltinConfig::new(env.dir.path().join("bt"), Arc::new(HostGate));
    tools.image_generate = Some(backend as Arc<dyn ImageGenerateBackend>);
    make_loop(
        &env.storage,
        env.bot,
        &fake,
        &[],
        profile(""),
        cfg(Policy::full()),
    )
    .with_builtin_tools(tools)
}

/// The host wiring (catalog + secret store) registers the real tool in the loop's registry.
#[tokio::test]
async fn the_host_wiring_registers_the_paid_tool() {
    let env = setup();
    let mut tools =
        builtin_tools::BuiltinConfig::new(env.dir.path().join("bt"), Arc::new(HostGate));
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    tools.image_wiring = Some((Arc::new(provider_catalog::Catalog::default()), store));
    let lp = agent(&env).with_builtin_tools(tools);
    let tool = lp
        .sh
        .tools
        .get(builtin_tools::IMAGE_GENERATE)
        .expect("registered with the host wiring");
    assert_eq!(
        tool.spec().category,
        tool_registry::PermissionCategory::Money
    );
}

/// Full mode still asks for a paid image: the card names the price and the provider host,
/// and nothing is paid for while it waits or after it is denied.
#[tokio::test]
async fn full_mode_still_asks_and_the_card_shows_price_and_host() {
    use crate::tests::{calls, text, until};
    use protocol::Event;
    let env = setup();
    let backend = Arc::new(Counting::default());
    let lp = scripted(
        &env,
        vec![
            calls(&[(
                "c1",
                builtin_tools::IMAGE_GENERATE,
                json!({"prompt": "a red circle", "model": MODEL}),
            )]),
            text("ok"),
        ],
        Arc::clone(&backend),
    );
    let mut rx = lp.subscribe();
    let run = lp.run_turn(env.chat, "draw").unwrap();
    let Event::ApprovalNeeded(a) = until(&mut rx, |e| matches!(e, Event::ApprovalNeeded(_))).await
    else {
        unreachable!()
    };
    assert_eq!(a.tool_name, builtin_tools::IMAGE_GENERATE);
    let details = a.details.clone().expect("card details");
    assert_eq!(details["kind"], "image_generate");
    assert_eq!(details["host"], "api.openai.com");
    assert_eq!(details["cost_usd"], json!(0.042));
    assert_eq!(backend.paid.load(std::sync::atomic::Ordering::SeqCst), 0);
    lp.deny(a.call_id, env.user, None).unwrap();
    lp.wait(run).await.unwrap();
    assert_eq!(backend.paid.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// An unpriced model is refused before a card is shown and the provider is never called.
#[tokio::test]
async fn an_unpriced_model_never_reaches_a_card_or_the_provider() {
    use crate::tests::{calls, text, tool_messages};
    let env = setup();
    let backend = Arc::new(Counting::default());
    let fake = Fake::new(vec![
        calls(&[(
            "c1",
            builtin_tools::IMAGE_GENERATE,
            json!({"prompt": "a red circle", "model": "openai/some-new-model"}),
        )]),
        text("ok"),
    ]);
    let mut tools =
        builtin_tools::BuiltinConfig::new(env.dir.path().join("bt"), Arc::new(HostGate));
    tools.image_generate = Some(Arc::clone(&backend) as Arc<dyn ImageGenerateBackend>);
    let lp = make_loop(
        &env.storage,
        env.bot,
        &fake,
        &[],
        profile(""),
        cfg(Policy::full()),
    )
    .with_builtin_tools(tools);
    let run = lp.run_turn(env.chat, "draw").unwrap();
    lp.wait(run).await.unwrap();
    assert_eq!(env.storage.list_approvals(run).unwrap().len(), 0, "no card");
    assert_eq!(backend.paid.load(std::sync::atomic::Ordering::SeqCst), 0);
    let msgs = tool_messages(&fake.request(1));
    assert!(
        msgs.iter().any(|m| m.contains("cost is not known")),
        "{msgs:?}"
    );
}
