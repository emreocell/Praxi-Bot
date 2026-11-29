//! Recognize checkout surfaces in the managed browser. Positive signals can
//! require a card, but their absence cannot prove what a site will do.

use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::Value;
use tool_registry::{CheckoutFacts, PaymentApproval, ToolError};

use super::{BrowserDriver, BrowserTool, Op, PAYMENT_APPROVAL, act};

/// A payment provider's own hosted page: what it charges is settled through the provider's
/// API, which the browser cannot check against an approved total.
fn provider_page(url: &url::Url) -> bool {
    matches!(
        url.host_str(),
        Some("checkout.stripe.com" | "buy.stripe.com" | "pay.google.com" | "payments.google.com")
    )
}

fn payment_url(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    provider_page(&url)
        || url.path_segments().is_some_and(|mut segments| {
            segments.any(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "checkout" | "payment" | "pay" | "confirm-purchase"
                )
            })
        })
}

pub(crate) fn payment_label(label: &str) -> bool {
    let label = label.to_lowercase();
    let label = label.trim();
    [
        "pay now",
        "confirm payment",
        "complete purchase",
        "place order",
        "buy now",
        "confirm transfer",
        "confirm subscription",
        "ödeme yap",
        "ödemeyi onayla",
        "şimdi satın al",
        "siparişi ver",
    ]
    .iter()
    .any(|p| {
        label == *p
            || label
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

fn takes_payment_input(op: Op) -> bool {
    matches!(
        op,
        Op::Click | Op::Fill | Op::Select | Op::Press | Op::Act | Op::Eval
    )
}

/// The token of a payment page that cannot be bound to a document (no capture epoch). `None`
/// from `payment_page` means "not a payment", so such a page is reported with this value
/// instead: it is asked about like any payment, and no approval can ever match it.
pub(super) const UNBOUND: u64 = 0;

/// What a checkout page states about the payment, as one owner decision is bound to it: the
/// merchant and the final total the page shows ([`final_total`], cleaned like the card shows
/// them). Two reads of an unchanged page give the same claims.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Claims {
    merchant: Option<String>,
    amount: Option<String>,
}

/// What [`COLLECT_FN`] read from the page (`{site, rows}`), as the page states it.
async fn read_page(driver: &dyn BrowserDriver) -> Value {
    tokio::time::timeout(FACTS_TIMEOUT, driver.checkout_claims())
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Most rows [`COLLECT_FN`] reads; it reads one more to tell that a page has more.
const MAX_ROWS: usize = 32;

fn claims_of(page: &Value) -> Claims {
    let rows: Vec<(&str, &str)> = page["rows"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| {
                    (
                        r["label"].as_str().unwrap_or_default(),
                        r["row"].as_str().unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    // Read in part (a page too big, too many rows that may label a total): the total could be
    // in the part not read, so there is none.
    let whole = page["cut"] != Value::Bool(true) && rows.len() <= MAX_ROWS;
    Claims {
        merchant: page["site"].as_str().and_then(clean_fact),
        amount: final_total(&rows)
            .filter(|_| whole)
            .as_deref()
            .and_then(clean_fact),
    }
}

async fn read_claims(driver: &dyn BrowserDriver) -> Claims {
    claims_of(&read_page(driver).await)
}

// ------------------------------------------------------------------ the final total

/// One amount of money in page text: an ISO code or a currency sign next to a number.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Money {
    /// The currency, as one code (`$` stays `$`: it names several).
    currency: &'static str,
    /// The number, normalized (`1234.50`): `1.234,50` and `1,234.50` are the same amount.
    value: String,
    /// The text as the page shows it.
    shown: String,
}

/// The currency that starts at `i`, and how many characters it takes.
fn currency_at(chars: &[char], i: usize) -> Option<(&'static str, usize)> {
    let sign = match chars[i] {
        '$' => Some("$"),
        '€' => Some("EUR"),
        '£' => Some("GBP"),
        '¥' => Some("JPY"),
        '₺' => Some("TRY"),
        _ => None,
    };
    if let Some(code) = sign {
        return Some((code, 1));
    }
    if i > 0 && chars[i - 1].is_alphanumeric() {
        return None;
    }
    [
        ("USD", "USD"),
        ("EUR", "EUR"),
        ("GBP", "GBP"),
        ("TRY", "TRY"),
        ("JPY", "JPY"),
        ("CHF", "CHF"),
        ("CAD", "CAD"),
        ("AUD", "AUD"),
        ("TL", "TRY"),
    ]
    .into_iter()
    .find_map(|(text, code)| {
        let n = text.chars().count();
        let word = chars.get(i..i + n)?;
        let ends = chars.get(i + n).is_none_or(|c| !c.is_alphanumeric());
        (word.iter().copied().eq(text.chars()) && ends).then_some((code, n))
    })
}

fn number_sep(c: char) -> bool {
    matches!(c, '.' | ',' | ' ' | '\u{a0}' | '\u{202f}' | '\'')
}

/// The end of the number that starts at `i` (digits, with separators between digits).
fn number_end(chars: &[char], i: usize) -> Option<usize> {
    if !chars[i].is_ascii_digit() || (i > 0 && chars[i - 1].is_ascii_digit()) {
        return None;
    }
    let mut end = i + 1;
    while end < chars.len() {
        if chars[end].is_ascii_digit() {
            end += 1;
        } else if number_sep(chars[end]) && chars.get(end + 1).is_some_and(char::is_ascii_digit) {
            end += 2;
        } else {
            break;
        }
    }
    Some(end)
}

/// `1.234,50` → `1234.50`: the last `.` or `,` followed by one or two digits is the decimal
/// point, every other separator groups thousands.
fn normalize_number(raw: &str) -> String {
    let digits: String = raw
        .chars()
        .filter(|c| !matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '\''))
        .collect();
    let (int, frac) = match digits.rfind(['.', ',']) {
        Some(at) if (1..=2).contains(&(digits.len() - at - 1)) => {
            (&digits[..at], &digits[at + 1..])
        }
        _ => (digits.as_str(), ""),
    };
    let int: String = int.chars().filter(char::is_ascii_digit).collect();
    let int = int.trim_start_matches('0');
    format!("{}.{frac:0<2}", if int.is_empty() { "0" } else { int })
}

/// Every amount in `text`, and how many currency marks it has. A currency between two numbers
/// is counted with both: such text is ambiguous.
fn money_in(text: &str) -> (Vec<Money>, usize) {
    let chars: Vec<char> = text.chars().collect();
    let mut currencies = Vec::new();
    let mut numbers = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if let Some((code, n)) = currency_at(&chars, i) {
            currencies.push((i, i + n, code));
            i += n;
        } else if let Some(end) = number_end(&chars, i) {
            numbers.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    // Next to each other: nothing, or one space, between them.
    let near = |a: usize, b: usize| b == a || (b == a + 1 && chars[a].is_whitespace());
    let mut found = Vec::new();
    for &(cs, ce, code) in &currencies {
        for &(ns, ne) in &numbers {
            let (start, end) = if near(ce, ns) {
                (cs, ne)
            } else if near(ne, cs) {
                (ns, ce)
            } else {
                continue;
            };
            found.push(Money {
                currency: code,
                value: normalize_number(&chars[ns..ne].iter().collect::<String>()),
                shown: chars[start..end].iter().collect(),
            });
        }
    }
    (found, currencies.len())
}

/// A label that names the final amount charged, never a part of it (`Subtotal`, `Shipping`,
/// `Tax`, `Discount`, `Total savings`) and never a guess (`Estimated total`).
fn final_total_label(label: &str) -> bool {
    // Notes in brackets go (`Total (incl. VAT)`, `Order total (3 items)`), then everything
    // from the amount on (`Total: €12.00`), then a trailing colon or dash.
    let mut plain = String::new();
    let mut depth = 0usize;
    for c in label.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            c if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    let chars: Vec<char> = plain.chars().collect();
    let cut = (0..chars.len())
        .find(|&i| chars[i].is_ascii_digit() || currency_at(&chars, i).is_some())
        .unwrap_or(chars.len());
    let head = chars[..cut].iter().collect::<String>().to_lowercase();
    let text = head
        .trim()
        .trim_end_matches([':', '-', '–'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    [
        "total",
        "order total",
        "grand total",
        "total due",
        "total due today",
        "due today",
        "amount due",
        "amount due today",
        "total amount",
        "total to pay",
        "amount to pay",
        "total payable",
        "total price",
        "you pay",
        "toplam",
        "genel toplam",
        "toplam tutar",
        "ödenecek tutar",
        "ödenecek toplam",
        "toplam ödenecek",
        "sipariş toplamı",
        "ödenecek",
    ]
    .contains(&text.as_str())
}

/// The final total of a checkout from the labelled rows the page shows (`(label, row text)`,
/// [`COLLECT_FN`]): `Some` only when it is unambiguous. Every row labelled as the final total
/// must show exactly one amount and one currency, and they must all be the same amount; rows
/// of parts of the total are ignored, and there is no guess from other text on the page.
/// Anything else (no labelled total, two different totals, two currencies, a total row that
/// also shows another amount) is `None`: the payment is not bound and is decided in the app.
fn final_total(rows: &[(&str, &str)]) -> Option<String> {
    let mut total: Option<Money> = None;
    for (label, row) in rows {
        if !final_total_label(label) {
            continue;
        }
        let (found, currencies) = money_in(row);
        let [money] = found.as_slice() else {
            return None;
        };
        if currencies != 1 {
            return None;
        }
        match &total {
            Some(seen) if seen.currency != money.currency || seen.value != money.value => {
                return None;
            }
            Some(_) => {}
            None => total = Some(money.clone()),
        }
    }
    total.map(|m| m.shown)
}

/// The token of one payment as the owner is asked about it: the document (capture epoch and
/// URL, which carries a hosted checkout's session) and what that document says it charges and
/// to whom. Never [`UNBOUND`].
fn token_of(epoch: &str, url: Option<&str>, claims: &Claims) -> u64 {
    let mut hasher = DefaultHasher::new();
    epoch.hash(&mut hasher);
    url.hash(&mut hasher);
    claims.hash(&mut hasher);
    hasher.finish().max(1)
}

/// Identifies one payment on the page right now: its document and its merchant and amount
/// ([`token_of`]). An approval of this token does not cover the same document once the page
/// shows another amount or merchant. `None` when the driver reports no epoch.
async fn document_token(driver: &dyn BrowserDriver, url: Option<&str>) -> Option<u64> {
    let epoch = driver.capture_epoch().await?;
    let claims = read_claims(driver).await;
    Some(token_of(&epoch, url, &claims))
}

impl BrowserTool {
    pub(super) async fn payment_page_with(
        &self,
        driver: &dyn BrowserDriver,
        input: &Value,
    ) -> Option<u64> {
        if !takes_payment_input(self.op) {
            return None;
        }
        let url = driver.current_url().await;
        // A script that names a payment API is a payment on any page, not only on a checkout.
        let mut detected = self.op == Op::Eval
            && input["js"]
                .as_str()
                .is_some_and(tool_registry::payment::script_names_payment_host);
        detected =
            detected || url.as_deref().is_some_and(payment_url) || driver.has_payment_form().await;
        if !detected {
            let refs = if self.op == Op::Act {
                act::parse_steps(input)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|step| step.ref_of().map(str::to_owned))
                    .collect()
            } else {
                input["ref"]
                    .as_str()
                    .map(str::to_owned)
                    .into_iter()
                    .collect::<Vec<_>>()
            };
            for r in refs {
                if driver
                    .ref_identity(&r)
                    .await
                    .is_some_and(|(_, label)| payment_label(&label))
                {
                    detected = true;
                    break;
                }
            }
            if self.op == Op::Press && !detected {
                detected = driver
                    .focused_target()
                    .await
                    .is_ok_and(|field| payment_label(&field.name));
            }
        }
        if !detected {
            return None;
        }
        // A recognized payment surface without a document identity may be shown
        // for approval, but nothing is sent if it cannot be bound to that page.
        Some(
            document_token(driver, url.as_deref())
                .await
                .unwrap_or(UNBOUND),
        )
    }

    /// Before a script of the model's own runs: unless the owner approved a payment on this
    /// page, requests to a payment API are refused at the network until the document changes.
    /// The script text is checked by name ([`payment_page_with`](Self::payment_page_with)); this
    /// catches a host the script only spells out at run time, and a timer it leaves behind.
    pub(super) async fn arm_payment_block(&self) -> Result<(), ToolError> {
        // A phone approval never lifts the block either (it covers no script).
        let armed = matches!(
            PAYMENT_APPROVAL.try_with(Clone::clone).unwrap_or_default(),
            PaymentApproval::Check | PaymentApproval::Remote(_)
        );
        self.shared
            .driver
            .set_payment_block(armed)
            .await
            .or_else(|e| {
                // Lifting a block that did not go on is harmless; failing to put it on is not.
                if armed {
                    Err(ToolError::PermissionDenied(format!(
                        "Script withheld: the guard against payment requests could not be put on the page ({e})."
                    )))
                } else {
                    Ok(())
                }
            })
    }

    // Each batch step goes through its single tool here, after taking
    // control. A page can enter checkout while an earlier step runs.
    //
    // `Some` only for a payment approved from the phone: the click must then be made with
    // [`guarded_click`], which checks the page against the approval in the same page task.
    pub(super) async fn check_payment_approval(
        &self,
        target: Option<&str>,
    ) -> Result<Option<GuardedPayment>, ToolError> {
        let payment = PAYMENT_APPROVAL.try_with(Clone::clone).unwrap_or_default();
        let driver = &*self.shared.driver;
        let valid = match payment {
            PaymentApproval::Unchecked => true,
            PaymentApproval::Check => {
                let input = serde_json::json!({ "ref": target });
                self.payment_page_with(driver, &input).await.is_none()
            }
            PaymentApproval::Approved(approved) => {
                let url = driver.current_url().await;
                // An approval of an unbound page binds nothing: two pages without an identity
                // are not the same document.
                let same = approved != UNBOUND
                    && document_token(driver, url.as_deref()).await == Some(approved);
                if same {
                    // The owner approved a payment on this document: its own requests to a payment
                    // API (a checkout tokenising a card) must go through.
                    let _ = driver.set_payment_block(false).await;
                } else if approved != UNBOUND {
                    return Err(ToolError::PermissionDenied(NOT_APPROVED.into()));
                }
                same
            }
            PaymentApproval::Remote(approved) => {
                return self
                    .remote_payment(driver, approved, target)
                    .await
                    .map(Some);
            }
        };
        if !valid {
            return Err(ToolError::PermissionDenied(
                "Payment input withheld. Take a fresh snapshot and request the payment action as a separate call."
                    .into(),
            ));
        }
        Ok(None)
    }

    /// A payment approved from the phone: one `browser_click` on the checkout's pay button, on
    /// the page the owner approved. Requests to payment APIs are refused before anything is
    /// read and stay refused (the daemon cannot check their amount); the page is read once more
    /// here and handed to [`guarded_click`], which compares it again in the click's own task.
    async fn remote_payment(
        &self,
        driver: &dyn BrowserDriver,
        approved: u64,
        target: Option<&str>,
    ) -> Result<GuardedPayment, ToolError> {
        let refuse = |why: &str| {
            Err(ToolError::PermissionDenied(format!(
                "Payment input withheld: {why} Take a fresh snapshot and request the payment again; decide it in the app."
            )))
        };
        let Some(target) = target.filter(|_| self.op == Op::Click && !super::step_guard().batch)
        else {
            return refuse(
                "a payment approved from the phone covers one click on the checkout's pay button, nothing else.",
            );
        };
        if !driver
            .ref_identity(target)
            .await
            .is_some_and(|(_, label)| payment_label(&label))
        {
            return refuse("the element is not the checkout's pay button.");
        }
        if let Err(e) = driver.set_payment_block(true).await {
            return refuse(&format!(
                "requests to payment APIs could not be kept refused ({e})."
            ));
        }
        let epoch = driver.capture_epoch().await;
        let url = driver.current_url().await;
        let page = read_page(driver).await;
        let claims = claims_of(&page);
        let same = approved != UNBOUND
            && claims.amount.is_some()
            && epoch.is_some_and(|e| token_of(&e, url.as_deref(), &claims) == approved);
        match url.filter(|_| same) {
            Some(href) => Ok(GuardedPayment { page, href }),
            None => Err(ToolError::PermissionDenied(NOT_APPROVED.into())),
        }
    }
}

const NOT_APPROVED: &str = "Payment input withheld: the checkout is not the one the owner approved (its page, amount or merchant changed). Take a fresh snapshot and request the payment action again; the owner is asked again.";

/// Whether a money card for this call may be approved from the phone ([`read_checkout`]'s
/// binding is kept only then): a single `browser_click` on a pay button, on a page that is not
/// a payment provider's own and shows no card or provider form. Those pay through a provider's
/// API from the browser, whose amount the daemon cannot check, and such requests stay refused
/// on a phone approval: they are decided in the app.
pub(super) async fn phone_eligible(op: Op, driver: &dyn BrowserDriver, input: &Value) -> bool {
    let Some(target) = input["ref"].as_str().filter(|_| op == Op::Click) else {
        return false;
    };
    let provider = driver
        .current_url()
        .await
        .and_then(|u| url::Url::parse(&u).ok())
        .is_none_or(|u| provider_page(&u));
    !provider
        && driver
            .ref_identity(target)
            .await
            .is_some_and(|(_, label)| payment_label(&label))
        && !driver.has_payment_form().await
}

/// A payment approved from the phone, ready to click: the page as read for the approval and
/// its address. [`guarded_click`] clicks only while the page still shows exactly this.
#[derive(Debug, Clone)]
pub(super) struct GuardedPayment {
    page: Value,
    href: String,
}

/// What [`BrowserDriver::guarded_click`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guarded {
    /// The page showed the approved checkout before and right after the click.
    Clicked,
    /// The page was not the approved checkout: nothing was clicked.
    Refused,
    /// The click ran, and its handler changed the checkout or left the page: loading the next
    /// page was stopped.
    Changed,
}

/// Click a payment approved from the phone ([`GuardedPayment`]).
pub(super) async fn guarded_click(
    driver: &dyn BrowserDriver,
    r: &str,
    payment: GuardedPayment,
) -> Result<String, String> {
    match driver
        .guarded_click(r, &payment.page, &payment.href)
        .await?
    {
        Guarded::Clicked => Ok(format!(
            "Clicked {r}: the checkout showed the total and merchant the owner approved before and right after the click. Requests to payment APIs stay refused on this page."
        )),
        Guarded::Refused => Err(NOT_APPROVED.into()),
        Guarded::Changed => Err(
            "The checkout changed while the pay button was clicked (its total, merchant or page): loading the next page was stopped and requests to payment APIs stay refused. Do not retry: take a fresh snapshot and tell the owner what the page shows now; a new payment is asked again."
                .into(),
        ),
    }
}

/// Page function that reads the merchant (`og:site_name`, else the title) and every visible
/// short text that may label a total, with the text of the row it sits in (the nearest
/// ancestor, up to three levels, that names a currency). [`final_total`] decides which row is
/// the final total. It only reads; what it returns is the page's claim (a page can rewrite the
/// DOM functions it calls).
pub(super) const COLLECT_FN: &str = r#"function () {
  const og = document.querySelector('meta[property="og:site_name"]');
  const site = ((og && og.getAttribute('content')) || document.title || '').slice(0, 200);
  const word = /total|amount due|to pay|you pay|due today|payable|toplam|tutar|ödenecek/i;
  const cur = /[$€£¥₺]|(?:USD|EUR|GBP|TRY|JPY|CHF|CAD|AUD|TL)/;
  const rows = [];
  const nodes = document.body ? document.body.querySelectorAll('*') : [];
  // A page too big to read whole is not read in part: `cut` makes its total unbound.
  const cut = nodes.length > 20000;
  for (let i = 0; i < nodes.length && i < 20000 && rows.length <= 32; i++) {
    const el = nodes[i];
    if (el.children.length > 0 || !el.getClientRects().length) continue;
    const own = (el.textContent || '').trim();
    if (!own || own.length > 80 || !word.test(own)) continue;
    let box = el, row = own;
    for (let up = 0; up < 3 && !cur.test(row) && box.parentElement; up++) {
      box = box.parentElement;
      row = (box.innerText || '').trim();
    }
    rows.push({ label: own, row: row.slice(0, 400) });
  }
  return { site, rows, cut };
}"#;

/// The expression that runs [`COLLECT_FN`].
pub(super) fn checkout_facts_js() -> String {
    format!("({COLLECT_FN})()")
}

/// Page function called on the pay button (`this`) with the page as read for the approval
/// (`expected`, from [`COLLECT_FN`]) and its address: in one task, so no timer, network
/// response or other actor of the page runs in between, it compares the page, clicks, and
/// compares again after the click handlers ran. A change after the click stops the navigation
/// the click started. Returns `"clicked"`, `"refused"` or `"changed"`.
pub(super) fn guarded_click_fn() -> String {
    format!(
        r"function (expected, href) {{
  const collect = ({COLLECT_FN});
  const same = (a, b) => !!a && !!b && a.site === b.site && Array.isArray(a.rows)
    && Array.isArray(b.rows) && a.rows.length === b.rows.length
    && a.rows.every((r, i) => r.label === b.rows[i].label && r.row === b.rows[i].row);
  if (window !== window.top || location.href !== href || !this.isConnected
      || !same(collect(), expected)) return 'refused';
  this.click();
  if (location.href !== href || !same(collect(), expected)) {{ window.stop(); return 'changed'; }}
  return 'clicked';
}}"
    )
}

/// Longest merchant or amount text kept.
const MAX_FACT_CHARS: usize = 80;
/// Largest screenshot kept for the phone page.
const MAX_SHOT_BYTES: usize = 4 * 1024 * 1024;
/// How long reading the checkout may delay the card.
const FACTS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// One line of page text: whitespace collapsed, control characters removed, at most
/// [`MAX_FACT_CHARS`] characters.
fn clean_fact(raw: &str) -> Option<String> {
    let line: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_FACT_CHARS)
        .collect();
    (!line.is_empty()).then_some(line)
}

fn image_mime(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// What the current page shows for the owner's money card: the browser's own host name, the
/// page's merchant and amount, a viewport screenshot, and the payment token those facts belong
/// to. Every part is best effort; `binding` is set only when the page did not change while it
/// was read (same document, same claims before and after the screenshot), so the facts and the
/// picture are the payment the token identifies.
pub(super) async fn read_checkout(driver: &dyn BrowserDriver) -> CheckoutFacts {
    let read = async {
        let epoch = driver.capture_epoch().await;
        let url = driver.current_url().await;
        let claims = read_claims(driver).await;
        let screenshot = driver
            .screenshot(false, None)
            .await
            .ok()
            .filter(|(bytes, _)| !bytes.is_empty() && bytes.len() <= MAX_SHOT_BYTES)
            .and_then(|(bytes, ext)| image_mime(ext).map(|mime| (bytes, mime)));
        let steady = epoch.is_some()
            && driver.capture_epoch().await == epoch
            && driver.current_url().await == url
            && read_claims(driver).await == claims;
        let binding = epoch
            .as_deref()
            .filter(|_| steady)
            .map(|e| token_of(e, url.as_deref(), &claims));
        CheckoutFacts {
            domain: url
                .as_deref()
                .and_then(|u| url::Url::parse(u).ok())
                .and_then(|u| u.host_str().map(str::to_owned)),
            merchant: claims.merchant,
            amount: claims.amount,
            screenshot,
            binding,
        }
    };
    tokio::time::timeout(FACTS_TIMEOUT * 3, read)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payment_urls_and_labels_are_specific() {
        assert!(payment_url("https://checkout.stripe.com/session"));
        assert!(payment_url("https://shop.example/checkout/confirm"));
        assert!(!payment_url("https://shop.example/help?article=checkout"));
        assert!(!payment_url("https://example.org/checkout-help"));
        assert!(payment_label("Pay now €12"));
        assert!(payment_label("Ödemeyi onayla"));
        assert!(!payment_label("Pay history"));
        assert!(!payment_label("Buy newsletter subscription tips"));
    }

    fn total(rows: &[(&str, &str)]) -> Option<String> {
        final_total(rows)
    }

    /// Second security review, finding 2: only an explicitly labelled final total binds a
    /// payment; parts of it never do, and there is no fallback to other money on the page.
    #[test]
    fn the_final_total_is_the_labelled_total_never_a_part_of_it() {
        // Subtotal before total: the total, not the first amount.
        let cart = [
            ("Subtotal", "Subtotal $10.00"),
            ("Shipping", "Shipping $5.00"),
            ("Discount", "Discount -$2.00"),
            ("Tax", "Tax $87.00"),
            ("Total", "Total $100.00"),
        ];
        assert_eq!(total(&cart).as_deref(), Some("$100.00"));
        // Parts alone are no total (and nothing else on the page stands in for one).
        assert_eq!(total(&cart[..4]), None);
        for part in [
            "Subtotal",
            "Sub-total",
            "Ara toplam",
            "Shipping total",
            "Total savings",
            "Total discount",
            "Tax total",
            "Estimated total",
            "Totals",
        ] {
            assert_eq!(total(&[(part, &format!("{part} $10.00"))]), None, "{part}");
        }
        // Labels as checkouts write them.
        for (label, row, want) in [
            ("Order total:", "Order total: €12.00", "€12.00"),
            ("Total (incl. VAT)", "Total (incl. VAT)\n12,00 €", "12,00 €"),
            (
                "Order total (3 items)",
                "Order total (3 items) €12.00",
                "€12.00",
            ),
            ("TOPLAM", "TOPLAM\t1.234,50 TL", "1.234,50 TL"),
            ("Ödenecek tutar", "Ödenecek tutar ₺99,90", "₺99,90"),
            ("Amount due today", "Amount due today USD 40", "USD 40"),
            ("Total: CHF 1'250.00", "Total: CHF 1'250.00", "CHF 1'250.00"),
        ] {
            assert_eq!(total(&[(label, row)]).as_deref(), Some(want), "{label}");
        }
        // The real total changes while the subtotal stays: a different claim.
        let before = total(&[("Subtotal", "Subtotal $10.00"), ("Total", "Total $100.00")]);
        let after = total(&[("Subtotal", "Subtotal $10.00"), ("Total", "Total $110.00")]);
        assert_ne!(before, after);
        assert_eq!(after.as_deref(), Some("$110.00"));
    }

    #[test]
    fn an_ambiguous_total_binds_nothing() {
        for rows in [
            // Two different totals.
            vec![("Total", "Total $10.00"), ("Total", "Total $100.00")],
            // The same number in two currencies.
            vec![("Total", "Total $10.00"), ("Total", "Total €10.00")],
            // One row, two currencies (a converted amount next to it).
            vec![("Total", "Total $100.00 (€92.00)")],
            vec![("Total", "Total $100.00 USD")],
            // A total row that also shows another amount (the box of the whole summary).
            vec![("Total", "Subtotal $10.00\nTotal $100.00")],
            // A currency without an amount, an amount without a currency.
            vec![("Total", "Total in EUR")],
            vec![("Total", "Total 100.00")],
            // A labelled total that cannot be read makes the page ambiguous too.
            vec![("Total", "Total $100.00"), ("Total", "Total: see below")],
        ] {
            assert_eq!(total(&rows), None, "{rows:?}");
        }
        // The same total shown twice (summary and footer), even written differently: one.
        assert_eq!(
            total(&[
                ("Total", "Total €1.234,50"),
                ("Order total", "Order total 1,234.50 EUR")
            ])
            .as_deref(),
            Some("€1.234,50")
        );
        // `$1,000` and `$10.00` are different amounts.
        assert_eq!(
            total(&[("Total", "Total $1,000"), ("Total", "Total $10.00")]),
            None
        );
    }

    /// A page read only in part (too big, too many rows that may label a total) has no total:
    /// the real one could be in the part not read.
    #[test]
    fn a_page_read_in_part_has_no_total() {
        let total_row = serde_json::json!({"label": "Total", "row": "Total €12.00"});
        let page = serde_json::json!({"site": "Shop", "rows": [total_row.clone()]});
        assert_eq!(claims_of(&page).amount.as_deref(), Some("€12.00"));
        let cut = serde_json::json!({"site": "Shop", "rows": [total_row.clone()], "cut": true});
        assert_eq!(claims_of(&cut).amount, None);
        let mut rows = vec![total_row; MAX_ROWS];
        let full = serde_json::json!({"site": "Shop", "rows": rows.clone()});
        assert_eq!(claims_of(&full).amount.as_deref(), Some("€12.00"));
        rows.push(serde_json::json!({"label": "Total", "row": "Total €12.00"}));
        let more = serde_json::json!({"site": "Shop", "rows": rows});
        assert_eq!(claims_of(&more).amount, None);
        assert_eq!(claims_of(&more).merchant.as_deref(), Some("Shop"));
    }

    #[test]
    fn amounts_are_read_with_their_currency() {
        assert_eq!(normalize_number("1.234,50"), "1234.50");
        assert_eq!(normalize_number("1,234.5"), "1234.50");
        assert_eq!(normalize_number("1,000"), "1000.00");
        assert_eq!(normalize_number("0.99"), "0.99");
        assert_eq!(normalize_number("1 000"), "1000.00");
        let (found, currencies) = money_in("Pay $12.00 now");
        assert_eq!(currencies, 1);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].currency, found[0].value.as_str()), ("$", "12.00"));
        // A code inside a word is not a currency.
        assert_eq!(money_in("TOTAL 12").1, 0);
        assert_eq!(money_in("TITLE 12").1, 0);
        assert_eq!(money_in("CADENCE 5").0, Vec::<Money>::new());
    }

    #[test]
    fn checkout_facts_are_one_short_line() {
        assert_eq!(
            clean_fact("  Shop\n\t Name\u{7}  ").as_deref(),
            Some("Shop Name")
        );
        assert_eq!(clean_fact(" \n "), None);
        assert_eq!(
            clean_fact(&"x".repeat(500)).map(|s| s.len()),
            Some(MAX_FACT_CHARS)
        );
        assert_eq!(image_mime("png"), Some("image/png"));
        assert_eq!(image_mime("svg"), None);
    }
}
