//! Phone approval of money asks (ADR `docs/design/phone-money-approval-adr.md`): the link is
//! single-use, bound to one money ask and to the checkout the tool re-checks before it pays,
//! expires, and never works without the PIN; a chat channel alone can never approve money, and
//! only the person at the host's own app chooses the PIN and the address.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

const ADDRESS: &str = "https://pay.example.org";
const PIN: &str = "246810";

/// The checkout the fake payment tool acts on, standing in for the managed browser's page: the
/// total it shows now, and the payments that really went out.
struct Checkout {
    amount: parking_lot::Mutex<String>,
    /// The card's facts are read off another state of the page than the call is bound to (the
    /// page changed between the two reads).
    drift: AtomicBool,
    paid: AtomicUsize,
    /// Payments that ran with the phone's narrower approval (`PaymentApproval::Remote`).
    paid_remote: AtomicUsize,
}

impl Checkout {
    /// The payment token of the page as it is now (like the browser's: document and claims).
    fn token(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.amount.lock().hash(&mut h);
        h.finish().max(1)
    }
}

/// A browser-like tool that moves money: the money floor asks on every level. Like the browser,
/// it reports a payment token and re-checks it right before it pays.
struct Pay(Arc<Checkout>);

#[async_trait]
impl Tool for Pay {
    fn spec(&self) -> &ToolSpec {
        static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
        SPEC.get_or_init(|| ToolSpec {
            name: "pay_now".to_owned(),
            description: "pays".to_owned(),
            input_schema: json!({"type": "object"}),
            effect: Effect::Write,
            category: PermissionCategory::Money,
            platforms: vec![Platform::All],
            content: tool_registry::ContentClass::none(),
        })
    }
    async fn call(&self, ctx: &ToolContext, _: Value) -> Result<ToolOutput, ToolError> {
        match ctx.payment {
            tool_registry::PaymentApproval::Approved(t) if t == self.0.token() => {
                self.0.paid.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::text("paid"))
            }
            tool_registry::PaymentApproval::Remote(t) if t == self.0.token() => {
                self.0.paid.fetch_add(1, Ordering::SeqCst);
                self.0.paid_remote.fetch_add(1, Ordering::SeqCst);
                Ok(ToolOutput::text("paid"))
            }
            _ => Err(ToolError::PermissionDenied(
                "Payment input withheld: the checkout is not the one the owner approved".into(),
            )),
        }
    }
    async fn payment_page(&self, _: &ToolContext, _: &Value) -> Option<u64> {
        Some(self.0.token())
    }
    async fn checkout_facts(
        &self,
        _: &ToolContext,
        _: &Value,
    ) -> Option<tool_registry::CheckoutFacts> {
        let token = self.0.token();
        Some(tool_registry::CheckoutFacts {
            domain: Some("shop.example".into()),
            merchant: Some("<b>Evil</b> Shop".into()),
            amount: Some(self.0.amount.lock().clone()),
            screenshot: Some((SHOT.to_vec(), "image/png")),
            binding: Some(if self.0.drift.load(Ordering::SeqCst) {
                token ^ 1
            } else {
                token
            }),
        })
    }
}

/// A payment program (no browser checkout): money, but nothing binds the card to what it pays.
struct PayCli;

#[async_trait]
impl Tool for PayCli {
    fn spec(&self) -> &ToolSpec {
        static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
        SPEC.get_or_init(|| ToolSpec {
            name: "pay_cli".to_owned(),
            description: "pays from a program".to_owned(),
            input_schema: json!({"type": "object"}),
            effect: Effect::Write,
            category: PermissionCategory::Money,
            platforms: vec![Platform::All],
            content: tool_registry::ContentClass::none(),
        })
    }
    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("paid"))
    }
}

/// The checkout screenshot the fake payment tool reports.
const SHOT: &[u8] = b"\x89PNG-checkout-pixels";

/// A daemon with the payment tools on the Full level (a browser checkout is bound to its
/// payment there).
fn setup_money() -> T {
    setup_checkout(true).0
}

fn setup_checkout(full: bool) -> (T, Arc<Checkout>) {
    let checkout = Arc::new(Checkout {
        amount: parking_lot::Mutex::new("€12.00".into()),
        drift: AtomicBool::new(false),
        paid: AtomicUsize::new(0),
        paid_remote: AtomicUsize::new(0),
    });
    let config = LoopConfig {
        legacy_tool_surface: true,
        ..LoopConfig::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(Storage::open(dir.path()).unwrap());
    let tools = ToolRegistry::new();
    tools.register(Arc::new(Danger));
    tools.register(Arc::new(Pay(Arc::clone(&checkout))));
    tools.register(Arc::new(PayCli));
    let agent = AgentLoop::new(
        Arc::clone(&storage),
        tools,
        Providers::single(Arc::new(FakeProvider)),
        config,
    );
    if full {
        agent.set_global_policy(permission_engine::Policy::full());
    }
    let state = AppState::new(agent.clone(), storage, DaemonConfig::new(TOKEN)).unwrap();
    state.set_owner_key(OWNER_KEY.into());
    (
        T {
            app: router(state.clone()),
            state,
            agent,
            _dir: dir,
        },
        checkout,
    )
}

async fn turn_on(t: &T) {
    let r = call(
        t,
        Method::PUT,
        "/v1/phone-approval",
        Some(json!({"address": format!("{ADDRESS}/"), "pin": PIN})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
    assert_eq!(r.json()["enabled"], true);
    assert_eq!(r.json()["address"], ADDRESS);
}

/// Like [`turn_on`], and lets the fake payment tool's bound-checkout asks be eligible for a
/// phone link. No ask is eligible in production (`phone_approval::phone_eligible` is a constant
/// `false`; `no_checkout_gets_a_phone_link` pins that, and uses plain [`turn_on`]). The switch is
/// test-only state of the daemon's `PhoneBook`, so these tests can exercise the retained
/// machinery (PIN and budget, single-use nonce, expiry, revocation) without any production path
/// that can mint a link.
async fn turn_on_with_links(t: &T) {
    turn_on(t).await;
    t.state.phone_book().lock().test_eligible = true;
}

/// Start a run whose tool call asks; returns `(call_id, run_id)`.
async fn ask(t: &T, tool: &str) -> (String, String) {
    let (_, chat) = make_chat(t).await;
    send_msg(t, &chat, &format!("call:{tool} {{}}"), "queue").await;
    pending_call(t).await
}

/// Mint a link; returns the nonce.
async fn mint(t: &T, call_id: &str) -> String {
    let r = call(
        t,
        Method::POST,
        "/v1/phone-approval/links",
        Some(json!({"call_id": call_id})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
    let url = r.json()["url"].as_str().unwrap().to_owned();
    let nonce = url
        .strip_prefix(&format!("{ADDRESS}/v1/phone-approval/p/"))
        .unwrap_or_else(|| panic!("{url}"))
        .to_owned();
    assert_eq!(nonce.len(), 43, "32 random bytes");
    nonce
}

/// A phone browser request: no bearer, an optional form body, the page's own origin.
async fn phone(t: &T, method: Method, path: &str, form: Option<&str>, origin: &str) -> Resp {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:47821")
        .header("accept-language", "en-US,en;q=0.9");
    if !origin.is_empty() {
        b = b.header("origin", origin);
    }
    let req = match form {
        Some(f) => b
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(f.to_owned())),
        None => b.body(Body::empty()),
    }
    .unwrap();
    let resp = t.app.clone().oneshot(req).await.unwrap();
    let (parts, body) = resp.into_parts();
    Resp {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

fn text(r: &Resp) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

async fn unlock(t: &T, nonce: &str, pin: &str) -> Resp {
    phone(
        t,
        Method::POST,
        &format!("/v1/phone-approval/p/{nonce}/unlock"),
        Some(&format!("pin={pin}")),
        ADDRESS,
    )
    .await
}

async fn decide(t: &T, nonce: &str, confirm: &str, decision: &str) -> Resp {
    phone(
        t,
        Method::POST,
        &format!("/v1/phone-approval/p/{nonce}/decide"),
        Some(&format!("confirm={confirm}&decision={decision}")),
        ADDRESS,
    )
    .await
}

fn confirm_of(r: &Resp) -> String {
    let page = text(r);
    let start = page
        .find("name=confirm value=\"")
        .unwrap_or_else(|| panic!("{page}"))
        + "name=confirm value=\"".len();
    page[start..].split('"').next().unwrap().to_owned()
}

async fn approval_state(t: &T, run: &str, call_id: &str) -> Value {
    let r = call(t, Method::GET, &format!("/v1/approvals?run_id={run}"), None).await;
    r.json()
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["call_id"] == call_id)
        .map_or(Value::Null, |a| a["decision"].clone())
}

#[tokio::test]
async fn a_payment_is_approved_from_the_phone_once_with_the_pin() {
    let (t, checkout) = setup_checkout(true);
    turn_on_with_links(&t).await;
    let (call_id, run) = ask(&t, "pay_now").await;
    let nonce = mint(&t, &call_id).await;

    let r = phone(
        &t,
        Method::GET,
        &format!("/v1/phone-approval/p/{nonce}"),
        None,
        "",
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let page = text(&r);
    assert!(
        page.contains("Approve a payment") && page.contains("pay_now"),
        "{page}"
    );
    assert!(!page.contains("decision"), "no decision before the PIN");
    assert_eq!(r.headers["cache-control"], "no-store");
    assert_eq!(r.headers["referrer-policy"], "same-origin");
    assert!(
        r.headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );

    let r = unlock(&t, &nonce, PIN).await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    let confirm = confirm_of(&r);
    let r = decide(&t, &nonce, &confirm, "approve").await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    assert!(text(&r).contains("Approved"));
    wait_state(&t, &run, "succeeded").await;
    assert_eq!(approval_state(&t, &run, &call_id).await, "approved");
    assert_eq!(checkout.paid.load(Ordering::SeqCst), 1, "paid once");
    assert_eq!(
        checkout.paid_remote.load(Ordering::SeqCst),
        1,
        "a phone approval reaches the tool as the narrower remote approval"
    );

    // Replay: the link was used up.
    let r = decide(&t, &nonce, &confirm, "approve").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = unlock(&t, &nonce, PIN).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_phone_can_deny_a_payment() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (call_id, run) = ask(&t, "pay_now").await;
    let nonce = mint(&t, &call_id).await;
    let confirm = confirm_of(&unlock(&t, &nonce, PIN).await);
    let r = decide(&t, &nonce, &confirm, "deny").await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    assert!(text(&r).contains("Denied"));
    wait_state(&t, &run, "succeeded").await;
    assert_eq!(approval_state(&t, &run, &call_id).await, "denied");
}

#[tokio::test]
async fn a_chat_channel_alone_can_never_approve_money() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (call_id, run) = ask(&t, "pay_now").await;
    let (k, v) = auth();
    // The Telegram bridge holds the owner key and marks its requests: approving money is refused.
    for scope in ["once", "this_chat", "always"] {
        let r = send(
            &t.app,
            Method::POST,
            &format!("/v1/approvals/{call_id}"),
            Some(json!({"decision": "approve", "scope": scope})),
            &[(k, v.as_str()), ("x-praxi-channel", "telegram")],
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{scope}");
        assert_eq!(
            r.json()["error"]["code"],
            "phone_approval_required",
            "{scope}"
        );
    }
    assert!(
        approval_state(&t, &run, &call_id).await.is_null(),
        "still pending"
    );
    // The link alone (what Telegram carries) cannot decide: the decision needs the PIN step.
    let nonce = mint(&t, &call_id).await;
    for confirm in ["", "AAAA", &"A".repeat(43)] {
        let nonce = if confirm.is_empty() {
            nonce.clone()
        } else {
            mint(&t, &call_id).await
        };
        let r = decide(&t, &nonce, confirm, "approve").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{confirm}");
        // The failed press burned the link: the right PIN no longer opens it.
        let r = unlock(&t, &nonce, PIN).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{confirm}");
    }
    assert!(
        approval_state(&t, &run, &call_id).await.is_null(),
        "still pending"
    );
    // The desktop app (owner key, no channel mark) still decides as before.
    let r = call(
        &t,
        Method::POST,
        &format!("/v1/approvals/{call_id}"),
        Some(json!({"decision": "approve", "scope": "once"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
}

#[tokio::test]
async fn a_channel_still_decides_an_ordinary_card() {
    let (t, _) = setup_checkout(false);
    let (call_id, _) = ask(&t, "danger_run").await;
    let (k, v) = auth();
    let r = send(
        &t.app,
        Method::POST,
        &format!("/v1/approvals/{call_id}"),
        Some(json!({"decision": "approve", "scope": "once"})),
        &[(k, v.as_str()), ("x-praxi-channel", "telegram")],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
}

#[tokio::test]
async fn wrong_nonces_wrong_pins_and_expired_links_are_refused() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (call_id, run) = ask(&t, "pay_now").await;
    // A nonce nobody minted, and malformed ones.
    let fake = "B".repeat(43);
    for n in [fake.as_str(), "short", "%3Cscript%3E"] {
        let r = phone(
            &t,
            Method::GET,
            &format!("/v1/phone-approval/p/{n}"),
            None,
            "",
        )
        .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{n}");
        assert_eq!(
            unlock(&t, n, PIN).await.status,
            StatusCode::NOT_FOUND,
            "{n}"
        );
    }
    // Wrong PINs: three per link, then the link is burned even for the right PIN.
    let nonce = mint(&t, &call_id).await;
    let r = unlock(&t, &nonce, "111111").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(
        text(&r).contains("Tries left on this link: 2"),
        "{}",
        text(&r)
    );
    assert!(!text(&r).contains("name=confirm"));
    assert_eq!(
        unlock(&t, &nonce, "1234567").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        unlock(&t, &nonce, "abc").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(unlock(&t, &nonce, PIN).await.status, StatusCode::NOT_FOUND);
    // Expired: ten minutes after minting the link is dead.
    let nonce = mint(&t, &call_id).await;
    t.state.phone_book().lock().skew_ms = crate::phone_approval::LINK_TTL_MS;
    let r = phone(
        &t,
        Method::GET,
        &format!("/v1/phone-approval/p/{nonce}"),
        None,
        "",
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(unlock(&t, &nonce, PIN).await.status, StatusCode::NOT_FOUND);
    t.state.phone_book().lock().skew_ms = 0;
    // Unlocked, then expired before the press.
    let nonce = mint(&t, &call_id).await;
    let confirm = confirm_of(&unlock(&t, &nonce, PIN).await);
    t.state.phone_book().lock().skew_ms = crate::phone_approval::LINK_TTL_MS;
    assert_eq!(
        decide(&t, &nonce, &confirm, "approve").await.status,
        StatusCode::NOT_FOUND
    );
    t.state.phone_book().lock().skew_ms = 0;
    // A newer link replaces the older one for the same ask.
    let old = mint(&t, &call_id).await;
    let new = mint(&t, &call_id).await;
    assert_eq!(unlock(&t, &old, PIN).await.status, StatusCode::NOT_FOUND);
    assert_eq!(unlock(&t, &new, PIN).await.status, StatusCode::OK);
    assert!(
        approval_state(&t, &run, &call_id).await.is_null(),
        "still pending"
    );
}

#[tokio::test]
async fn five_wrong_pins_lock_phone_approval() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (call_id, _) = ask(&t, "pay_now").await;
    let a = mint(&t, &call_id).await;
    for _ in 0..3 {
        unlock(&t, &a, "000000").await;
    }
    let b = mint(&t, &call_id).await;
    unlock(&t, &b, "000000").await;
    let r = unlock(&t, &b, "000000").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", text(&r));
    let r = call(
        &t,
        Method::POST,
        "/v1/phone-approval/links",
        Some(json!({"call_id": call_id})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["error"]["code"], "phone_approval_locked");
    let r = call(&t, Method::GET, "/v1/phone-approval", None).await;
    assert!(r.json()["locked_until_ms"].as_i64().is_some());
}

#[tokio::test]
async fn links_are_minted_only_for_pending_money_asks_by_the_owner() {
    // Off: no link, even for an ask that would otherwise qualify (test-only switch on, a bound
    // payment). The money and eligibility checks come before the settings read, so this needs
    // an eligible ask to reach it.
    {
        let (t, _) = setup_checkout(true);
        t.state.phone_book().lock().test_eligible = true;
        let (pay_id, _) = ask(&t, "pay_now").await;
        let r = call(
            &t,
            Method::POST,
            "/v1/phone-approval/links",
            Some(json!({"call_id": pay_id})),
        )
        .await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.json());
        assert_eq!(r.json()["error"]["code"], "phone_approval_off");
    }
    let (t, _) = setup_checkout(false);
    let (call_id, run) = ask(&t, "danger_run").await;
    let body = || Some(json!({"call_id": call_id}));
    turn_on(&t).await;
    // Not a money ask.
    let r = call(&t, Method::POST, "/v1/phone-approval/links", body()).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["error"]["code"], "not_a_money_ask");
    // Not the owner.
    let r = call_token_only(&t, Method::POST, "/v1/phone-approval/links", body()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.json()["error"]["code"], "owner_key_required");
    for (m, b) in [
        (Method::GET, None),
        (
            Method::PUT,
            Some(json!({"address": ADDRESS, "pin": "999999"})),
        ),
        (Method::DELETE, None),
    ] {
        let r = call_token_only(&t, m.clone(), "/v1/phone-approval", b).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{m}");
    }
    // Not pending.
    let r = call(
        &t,
        Method::POST,
        &format!("/v1/approvals/{call_id}"),
        Some(json!({"decision": "deny"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    wait_state(&t, &run, "succeeded").await;
    let r = call(&t, Method::POST, "/v1/phone-approval/links", body()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_link_dies_with_its_ask_and_with_a_new_pin() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (call_id, _) = ask(&t, "pay_now").await;
    // Changing the PIN drops every open link.
    let nonce = mint(&t, &call_id).await;
    let r = call(
        &t,
        Method::PUT,
        "/v1/phone-approval",
        Some(json!({"address": ADDRESS, "pin": "13579135"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        unlock(&t, &nonce, "13579135").await.status,
        StatusCode::NOT_FOUND
    );
    // The old PIN no longer works, the new one does.
    let nonce = mint(&t, &call_id).await;
    assert_eq!(unlock(&t, &nonce, PIN).await.status, StatusCode::FORBIDDEN);
    let confirm = confirm_of(&unlock(&t, &nonce, "13579135").await);
    // Decided in the app meanwhile: the phone link is dead.
    let r = call(
        &t,
        Method::POST,
        &format!("/v1/approvals/{call_id}"),
        Some(json!({"decision": "deny"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        decide(&t, &nonce, &confirm, "approve").await.status,
        StatusCode::NOT_FOUND
    );
    // Turned off: the settings say so and the PIN file is gone.
    let r = call(&t, Method::DELETE, "/v1/phone-approval", None).await;
    assert_eq!(r.json()["enabled"], false);
    assert!(!t.state.data_dir().join("phone-approval.json").exists());
}

#[tokio::test]
async fn the_page_accepts_only_its_own_origin_and_the_pin_is_never_shown() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let stored = std::fs::read_to_string(t.state.data_dir().join("phone-approval.json")).unwrap();
    assert!(
        stored.contains("$argon2id$") && !stored.contains(PIN),
        "{stored}"
    );
    let r = call(&t, Method::GET, "/v1/phone-approval", None).await;
    assert!(!r.json().to_string().contains("argon2"), "{:?}", r.json());
    let (call_id, _) = ask(&t, "pay_now").await;
    let nonce = mint(&t, &call_id).await;
    let r = phone(
        &t,
        Method::POST,
        &format!("/v1/phone-approval/p/{nonce}/unlock"),
        Some(&format!("pin={PIN}")),
        "https://evil.example",
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // The bearer-free exemption covers the page routes only.
    let r = phone(&t, Method::GET, "/v1/phone-approval", None, "").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = phone(
        &t,
        Method::POST,
        "/v1/phone-approval/links",
        Some("call_id=x"),
        ADDRESS,
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "foreign origin on an API route"
    );
    // The link still works for its owner.
    assert_eq!(unlock(&t, &nonce, PIN).await.status, StatusCode::OK);
}

#[tokio::test]
async fn the_checkout_shows_its_facts_and_the_screenshot_only_after_the_pin() {
    use base64::Engine as _;
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (call_id, run) = ask(&t, "pay_now").await;
    let cid = protocol::ToolCallId(call_id.parse().unwrap());
    // The card carries the facts (the app shows them too); the screenshot stays in memory.
    let r = call(
        &t,
        Method::GET,
        &format!("/v1/approvals?run_id={run}"),
        None,
    )
    .await;
    let card = r.json()[0]["details"].clone();
    assert_eq!(card["money_movement"], true, "{card}");
    assert_eq!(card["risk"], "high", "a payment is never a low-risk card");
    assert_eq!(card["checkout"]["domain"], "shop.example");
    assert_eq!(card["checkout"]["amount"], "€12.00");
    assert!(!card.to_string().contains("PNG"), "{card}");
    assert!(t.agent.checkout_screenshot(cid).is_some());

    let shot = base64::engine::general_purpose::STANDARD.encode(SHOT);
    let nonce = mint(&t, &call_id).await;
    let page = text(
        &phone(
            &t,
            Method::GET,
            &format!("/v1/phone-approval/p/{nonce}"),
            None,
            "",
        )
        .await,
    );
    assert!(
        page.contains("shop.example") && page.contains("€12.00"),
        "{page}"
    );
    // Page text is escaped: a merchant name cannot inject markup.
    assert!(
        page.contains("&lt;b&gt;Evil&lt;/b&gt; Shop") && !page.contains("<b>Evil"),
        "{page}"
    );
    assert!(
        !page.contains(&shot) && !page.contains("data:image"),
        "no screenshot before the PIN"
    );
    // A wrong PIN does not show it either.
    let wrong = text(&unlock(&t, &nonce, "111111").await);
    assert!(
        !wrong.contains(&shot) && !wrong.contains("data:image"),
        "{wrong}"
    );
    let r = unlock(&t, &nonce, PIN).await;
    assert!(
        text(&r).contains(&format!("data:image/png;base64,{shot}")),
        "{}",
        text(&r)
    );
    let confirm = confirm_of(&r);
    decide(&t, &nonce, &confirm, "deny").await;
    wait_state(&t, &run, "succeeded").await;
    // The screenshot is dropped with the ask.
    assert!(t.agent.checkout_screenshot(cid).is_none());
}

#[tokio::test]
async fn a_link_is_bound_to_its_own_ask() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (_, chat) = make_chat(&t).await;
    send_msg(&t, &chat, "call:pay_now {}", "queue").await;
    let (first, first_run) = pending_call(&t).await;
    let nonce = mint(&t, &first).await;
    let confirm = confirm_of(&unlock(&t, &nonce, PIN).await);
    // The first ask is decided in the app; a second payment waits now. The old link and its
    // confirm value do not carry over to it.
    let r = call(
        &t,
        Method::POST,
        &format!("/v1/approvals/{first}"),
        Some(json!({"decision": "deny"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    wait_state(&t, &first_run, "succeeded").await;
    send_msg(&t, &chat, "call:pay_now {}", "queue").await;
    let (second, run) = pending_call(&t).await;
    assert_ne!(first, second);
    assert_eq!(
        decide(&t, &nonce, &confirm, "approve").await.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        approval_state(&t, &run, &second).await.is_null(),
        "still pending"
    );
    // A confirm value from one link does not open another link.
    let a = mint(&t, &second).await;
    let confirm = confirm_of(&unlock(&t, &a, PIN).await);
    let b = mint(&t, &second).await;
    assert_eq!(
        decide(&t, &b, &confirm, "approve").await.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        approval_state(&t, &run, &second).await.is_null(),
        "still pending"
    );
}

/// Security review of #1067, finding 2: the approval is bound to the live checkout. The owner
/// approved what the page showed (€12.00); the same page now asks €99.00. The tool re-checks
/// the checkout right before it pays and withholds the payment: nothing is paid on the old
/// approval, and paying needs a new ask.
#[tokio::test]
async fn a_checkout_that_changes_after_the_phone_approval_is_not_paid() {
    let (t, checkout) = setup_checkout(true);
    turn_on_with_links(&t).await;
    let (call_id, run) = ask(&t, "pay_now").await;
    let nonce = mint(&t, &call_id).await;
    let r = unlock(&t, &nonce, PIN).await;
    assert!(text(&r).contains("€12.00"), "{}", text(&r));
    let confirm = confirm_of(&r);
    // Same document, new total (a page script rewrote it after the card was built).
    *checkout.amount.lock() = "€99.00".into();
    let r = decide(&t, &nonce, &confirm, "approve").await;
    assert_eq!(r.status, StatusCode::OK, "{}", text(&r));
    wait_state(&t, &run, "succeeded").await;
    assert_eq!(
        checkout.paid.load(Ordering::SeqCst),
        0,
        "an approval of €12.00 never pays €99.00"
    );
    // The model is told to ask again: a new card, read off the page as it is now.
    let log = storage::read_event_log(
        t.state.storage().data_dir(),
        protocol::RunId(run.parse().unwrap()),
    )
    .unwrap();
    assert!(
        format!("{log:?}").contains("not the one the owner approved"),
        "{log:?}"
    );
    let (_, chat) = make_chat(&t).await;
    send_msg(&t, &chat, "call:pay_now {}", "queue").await;
    let (again, run) = pending_call(&t).await;
    let card = call(
        &t,
        Method::GET,
        &format!("/v1/approvals?run_id={run}"),
        None,
    )
    .await;
    assert_eq!(card.json()[0]["details"]["checkout"]["amount"], "€99.00");
    let nonce = mint(&t, &again).await;
    let confirm = confirm_of(&unlock(&t, &nonce, PIN).await);
    decide(&t, &nonce, &confirm, "approve").await;
    wait_state(&t, &run, "succeeded").await;
    assert_eq!(checkout.paid.load(Ordering::SeqCst), 1);
}

/// Even with the test-only eligibility switch on, an ask whose card is not bound to the payment
/// the tool re-checks never gets a link: the switch is not a blanket "yes".
#[tokio::test]
async fn the_test_switch_still_refuses_unbound_asks() {
    let (t, checkout) = setup_checkout(true);
    turn_on_with_links(&t).await;
    let refused = |call_id: String| {
        let t = &t;
        async move {
            let r = call(
                t,
                Method::POST,
                "/v1/phone-approval/links",
                Some(json!({"call_id": call_id})),
            )
            .await;
            assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json());
            assert_eq!(r.json()["error"]["code"], "phone_approval_unbound");
        }
    };
    let deny = |call_id: String, run: String| {
        let t = &t;
        async move {
            call(
                t,
                Method::POST,
                &format!("/v1/approvals/{call_id}"),
                Some(json!({"decision": "deny"})),
            )
            .await;
            wait_state(t, &run, "succeeded").await;
        }
    };
    // A payment program: money, no checkout to bind.
    let (call_id, run) = ask(&t, "pay_cli").await;
    refused(call_id.clone()).await;
    deny(call_id, run).await;
    // A page that changed between the payment check and reading its facts.
    checkout.drift.store(true, Ordering::SeqCst);
    let (call_id, run) = ask(&t, "pay_now").await;
    refused(call_id.clone()).await;
    deny(call_id, run).await;
    // Below the Full level a browser click is not bound to a payment token either.
    let (t, _) = setup_checkout(false);
    turn_on_with_links(&t).await;
    let (call_id, _) = ask(&t, "pay_now").await;
    let r = call(
        &t,
        Method::POST,
        "/v1/phone-approval/links",
        Some(json!({"call_id": call_id})),
    )
    .await;
    assert_eq!(r.json()["error"]["code"], "phone_approval_unbound");
}

/// Production eligibility: no ask can mint a phone link, whatever the checkout looks like (the
/// app still decides). Uses plain [`turn_on`], without the test-only eligibility switch.
#[tokio::test]
async fn no_checkout_gets_a_phone_link() {
    let (t, checkout) = setup_checkout(true);
    turn_on(&t).await;
    let link = |call_id: String| {
        let t = &t;
        async move {
            call(
                t,
                Method::POST,
                "/v1/phone-approval/links",
                Some(json!({"call_id": call_id})),
            )
            .await
        }
    };
    // A payment program: money, but no checkout to bind.
    let (call_id, run) = ask(&t, "pay_cli").await;
    let r = link(call_id.clone()).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.json());
    assert_eq!(r.json()["error"]["code"], "phone_approval_unbound");
    call(
        &t,
        Method::POST,
        &format!("/v1/approvals/{call_id}"),
        Some(json!({"decision": "deny"})),
    )
    .await;
    wait_state(&t, &run, "succeeded").await;
    // Even a browser-like checkout whose card is bound cannot mint a phone link.
    let (call_id, run) = ask(&t, "pay_now").await;
    let card = call(
        &t,
        Method::GET,
        &format!("/v1/approvals?run_id={run}"),
        None,
    )
    .await;
    assert_eq!(card.json()[0]["details"]["checkout"]["bound"], true);
    let r = link(call_id.clone()).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["error"]["code"], "phone_approval_unbound");
    call(
        &t,
        Method::POST,
        &format!("/v1/approvals/{call_id}"),
        Some(json!({"decision": "deny"})),
    )
    .await;
    wait_state(&t, &run, "succeeded").await;
    // A page that changed between the payment check and reading its facts: the card shows
    // facts the call is not bound to.
    checkout.drift.store(true, Ordering::SeqCst);
    let (call_id, run) = ask(&t, "pay_now").await;
    let card = call(
        &t,
        Method::GET,
        &format!("/v1/approvals?run_id={run}"),
        None,
    )
    .await;
    assert_eq!(card.json()[0]["details"]["checkout"]["bound"], false);
    let r = link(call_id.clone()).await;
    assert_eq!(r.json()["error"]["code"], "phone_approval_unbound");
    call(
        &t,
        Method::POST,
        &format!("/v1/approvals/{call_id}"),
        Some(json!({"decision": "deny"})),
    )
    .await;
    wait_state(&t, &run, "succeeded").await;
    // Below the Full level a browser click is not bound to a payment token either.
    let (t, _) = setup_checkout(false);
    turn_on(&t).await;
    let (call_id, _) = ask(&t, "pay_now").await;
    let r = call(
        &t,
        Method::POST,
        "/v1/phone-approval/links",
        Some(json!({"call_id": call_id})),
    )
    .await;
    assert_eq!(r.json()["error"]["code"], "phone_approval_unbound");
}

/// Finding 3: the daemon-wide budget of wrong PINs is taken before each PIN is checked, so a
/// holder of several links cannot have more than five wrong PINs checked at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_wrong_pins_over_many_links_never_exceed_the_budget() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    for _ in 0..3 {
        let (_, chat) = make_chat(&t).await;
        send_msg(&t, &chat, "call:pay_now {}", "queue").await;
    }
    let mut calls = Vec::new();
    for _ in 0..200 {
        let r = call(&t, Method::GET, "/v1/approvals", None).await;
        calls = r
            .json()
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["call_id"].as_str().unwrap().to_owned())
            .collect();
        if calls.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(calls.len(), 3);
    let mut links = Vec::new();
    for c in &calls {
        links.push(mint(&t, c).await);
    }
    // Every link, all its three tries, at once: nine guesses.
    let guesses = links
        .iter()
        .flat_map(|n| std::iter::repeat_n(n.clone(), 3))
        .map(|n| {
            let t = &t;
            async move { unlock(t, &n, "000000").await.status }
        });
    let statuses = futures::future::join_all(guesses).await;
    let audit = t.state.storage().list_audit(t.state.user_id()).unwrap();
    let checked = audit
        .iter()
        .filter(|a| a.action == "phone_approval.wrong_pin" || a.action == "phone_approval.locked")
        .count();
    assert!(checked <= 5, "{checked} wrong PINs checked: {statuses:?}");
    assert!(
        audit.iter().any(|a| a.action == "phone_approval.locked"),
        "{statuses:?}"
    );
    // Locked: no link works, the right PIN included.
    for n in &links {
        assert_ne!(unlock(&t, n, PIN).await.status, StatusCode::OK);
    }
}

/// Finding 4: a link minted across a change of the settings is never stored; one minted before
/// a change never works after it, even once phone approval is turned on again.
#[tokio::test]
async fn a_settings_change_kills_links_minted_before_or_during_it() {
    let t = setup_money();
    turn_on_with_links(&t).await;
    let (call_id, _) = ask(&t, "pay_now").await;
    let nonce = mint(&t, &call_id).await;
    // Off and on again with the same PIN: the old link stays dead.
    let r = call(&t, Method::DELETE, "/v1/phone-approval", None).await;
    assert_eq!(r.status, StatusCode::OK);
    turn_on_with_links(&t).await;
    assert_eq!(unlock(&t, &nonce, PIN).await.status, StatusCode::NOT_FOUND);
    // Mint and change at once, many times: whichever wins, no link of the old settings
    // survives the change.
    for _ in 0..10 {
        let (minted, changed) = tokio::join!(
            call(
                &t,
                Method::POST,
                "/v1/phone-approval/links",
                Some(json!({"call_id": call_id})),
            ),
            call(
                &t,
                Method::PUT,
                "/v1/phone-approval",
                Some(json!({"address": ADDRESS})),
            )
        );
        assert_eq!(changed.status, StatusCode::OK, "{:?}", changed.json());
        if minted.status == StatusCode::OK {
            let url = minted.json()["url"].as_str().unwrap().to_owned();
            let n = url.rsplit('/').next().unwrap().to_owned();
            // Minted before the change: dropped by it. (Minted after it: works.)
            let r = unlock(&t, &n, PIN).await;
            assert!(
                r.status == StatusCode::NOT_FOUND || r.status == StatusCode::OK,
                "{}",
                text(&r)
            );
        } else {
            assert_eq!(minted.json()["error"]["code"], "phone_approval_changed");
        }
    }
}

/// Second review, finding 3: a settings change (turn off, new PIN, new address) that lands
/// while a phone decision is on its way, after the link was taken out and checked, still
/// revokes it. The decision's last check and its commit run under the settings lock, so the
/// change is either before them (refused, the ask still waits) or after the commit.
#[tokio::test]
async fn a_settings_change_during_a_phone_decision_revokes_it() {
    for change in ["off", "new_pin", "new_address"] {
        let (t, checkout) = setup_checkout(true);
        turn_on_with_links(&t).await;
        let (call_id, run) = ask(&t, "pay_now").await;
        let nonce = mint(&t, &call_id).await;
        let confirm = confirm_of(&unlock(&t, &nonce, PIN).await);
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        t.state.phone_book().lock().pause_decision = Some((reached_tx, resume_rx));
        let change_settings = async {
            // The decision has taken its link out and checked the ask; now the settings change.
            reached_rx.await.unwrap();
            let r = match change {
                "off" => call(&t, Method::DELETE, "/v1/phone-approval", None).await,
                "new_pin" => {
                    call(
                        &t,
                        Method::PUT,
                        "/v1/phone-approval",
                        Some(json!({"address": ADDRESS, "pin": "135791"})),
                    )
                    .await
                }
                _ => {
                    call(
                        &t,
                        Method::PUT,
                        "/v1/phone-approval",
                        Some(json!({"address": "https://other.example.org"})),
                    )
                    .await
                }
            };
            assert_eq!(r.status, StatusCode::OK, "{change}: {:?}", r.json());
            resume_tx.send(()).unwrap();
        };
        let (r, ()) = tokio::join!(decide(&t, &nonce, &confirm, "approve"), change_settings);
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{change}: {}", text(&r));
        let call_uuid = protocol::ToolCallId(call_id.parse().unwrap());
        assert!(
            t.agent.is_pending(call_uuid),
            "{change}: the ask still waits for the app"
        );
        assert_eq!(checkout.paid.load(Ordering::SeqCst), 0, "{change}");
        assert_eq!(
            approval_state(&t, &run, &call_id).await,
            Value::Null,
            "{change}"
        );
    }
}

/// Finding 1: the host's administrator desktop must not choose the second factor. It may read
/// the settings and turn phone approval off; setting its own PIN or tunnel address (to approve
/// a payment through the owner's tunnel with a link it reaches there) is refused, at the peer
/// guard and in the handler.
#[tokio::test]
async fn an_administrator_desktop_cannot_set_the_phone_pin_or_address() {
    let r = super::host_admin::rig().await;
    let admin = Some((r.admin_key.as_str(), crate::PeerRole::Desktop));
    let owner_on = call(
        &r.t,
        Method::PUT,
        "/v1/phone-approval",
        Some(json!({"address": ADDRESS, "pin": PIN})),
    )
    .await;
    assert_eq!(owner_on.status, StatusCode::OK, "{:?}", owner_on.json());
    let stored = std::fs::read(r.t.state.data_dir().join("phone-approval.json")).unwrap();
    for body in [
        json!({"address": "https://attacker.example", "pin": "999999"}),
        json!({"address": "https://attacker.example"}),
        json!({"address": ADDRESS, "pin": "999999"}),
    ] {
        let resp = super::host_admin::peer_call(
            &r.t,
            admin,
            Method::PUT,
            "/v1/phone-approval",
            Some(body.clone()),
        )
        .await;
        assert_eq!(resp.status, StatusCode::FORBIDDEN, "{body}");
    }
    // Nothing changed: the owner's address and PIN hash are as the owner set them.
    assert_eq!(
        std::fs::read(r.t.state.data_dir().join("phone-approval.json")).unwrap(),
        stored
    );
    let resp =
        super::host_admin::peer_call(&r.t, admin, Method::GET, "/v1/phone-approval", None).await;
    assert_eq!(resp.status, StatusCode::OK, "{:?}", resp.json());
    assert_eq!(resp.json()["address"], ADDRESS);
    // Even past the peer guard, the handler takes the PIN only from the host's own app.
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/v1/phone-approval")
        .header("content-type", "application/json")
        .extension(crate::live_view::Actor {
            local: false,
            admin: true,
            ..crate::live_view::Actor::local(&r.t.state)
        })
        .body(Body::from(
            json!({"address": "https://attacker.example", "pin": "999999"}).to_string(),
        ))
        .unwrap();
    let handler = axum::Router::new()
        .route(
            "/v1/phone-approval",
            axum::routing::put(crate::phone_approval::put_phone_approval),
        )
        .with_state(r.t.state.clone());
    let resp = handler.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        std::fs::read(r.t.state.data_dir().join("phone-approval.json")).unwrap(),
        stored
    );
    // Turning it off only takes the phone path away: the administrator may.
    let resp =
        super::host_admin::peer_call(&r.t, admin, Method::DELETE, "/v1/phone-approval", None).await;
    assert_eq!(resp.status, StatusCode::OK, "{:?}", resp.json());
    assert_eq!(resp.json()["enabled"], false);
}
