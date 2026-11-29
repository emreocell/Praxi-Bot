//! What a Firecrawl call costs and how it is reported to the run's spend meter.
//!
//! Firecrawl Cloud bills credits (<https://docs.firecrawl.dev/billing>): a basic
//! scrape is 1 credit per page, a search 2 credits per 10 results (rounded up per
//! 10). A call is reserved at a conservative estimate before it is made and
//! settled with the `creditsUsed` the service reports (the estimate stands when
//! it reports none). A self-hosted server costs no money unless the owner sets a
//! price per credit; its calls are still recorded.

use std::sync::Arc;

use serde_json::Value;
use tool_registry::{PaidCall, PaidCallMeter, PaidCallTicket};

/// Host of Firecrawl's hosted service.
pub const CLOUD_HOST: &str = "api.firecrawl.dev";

/// Default price of one Firecrawl Cloud credit in USD. The highest public rate
/// (pay-as-you-go extra credits on the Hobby plan: $5 per 1,000 credits), so the
/// reservation errs high; plan rates are lower. Owner-adjustable.
pub const DEFAULT_CREDIT_USD: f64 = 0.005;
/// Largest price per credit the settings accept (USD).
pub const MAX_CREDIT_USD: f64 = 1.0;

/// Credits Firecrawl bills for a search, per started group of 10 results.
const SEARCH_CREDITS_PER_10: u64 = 2;
/// Credits reserved for one scrape: 1 for the page plus 1 for the PDF surcharge
/// (the only add-on a plain markdown or HTML request can trigger).
const SCRAPE_CREDITS: u64 = 2;

/// Whether `host` is Firecrawl's hosted service.
#[must_use]
pub fn is_cloud_host(host: Option<&str>) -> bool {
    host.is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case(CLOUD_HOST))
}

/// The price per credit in effect: the owner's choice, else the public price for
/// the hosted service and zero for a self-hosted server. Invalid persisted values
/// use the positive default rather than allowing an unmetered call.
#[must_use]
pub fn price_per_credit(configured: Option<f64>, cloud: bool) -> f64 {
    match configured {
        Some(p) if p.is_finite() && p <= MAX_CREDIT_USD && (p > 0.0 || (!cloud && p == 0.0)) => p,
        None if !cloud => 0.0,
        _ => DEFAULT_CREDIT_USD,
    }
}

/// Money for `credits` at `price` USD per credit.
#[allow(clippy::cast_precision_loss)] // credit counts are tiny
fn usd_of(price: f64, credits: u64) -> f64 {
    price * credits as f64
}

/// Credits a search for `limit` results is assumed to cost.
#[must_use]
pub fn search_credits(limit: usize) -> u64 {
    (limit.max(1) as u64).div_ceil(10) * SEARCH_CREDITS_PER_10
}

/// Credits one scrape is assumed to cost.
#[must_use]
pub fn scrape_credits() -> u64 {
    SCRAPE_CREDITS
}

/// One call in flight: its ticket and what it is priced at.
pub(crate) struct Metered {
    ticket: Option<Box<dyn PaidCallTicket>>,
    price: f64,
    estimate_credits: u64,
    minimum_credits: u64,
}

impl Metered {
    /// Admit one call. With a meter the call is checked against the limits and
    /// recorded; without one (no bot run) priced calls and cloud calls are refused.
    /// An unpriced self-hosted call may go ahead unrecorded.
    pub(crate) fn begin(
        meter: Option<&Arc<dyn PaidCallMeter>>,
        cloud: bool,
        price: f64,
        operation: &'static str,
        credits: u64,
    ) -> Result<Self, String> {
        let ticket = match meter {
            Some(m) => Some(m.begin(&PaidCall {
                service: "firecrawl",
                operation,
                estimate_usd: usd_of(price, credits),
                estimate_credits: credits,
            })?),
            None if cloud || price > 0.0 => {
                return Err(
                    "Paid Firecrawl calls are only made while a bot runs, where they count against the spending limits."
                        .into(),
                );
            }
            None => None,
        };
        Ok(Self {
            ticket,
            price,
            estimate_credits: credits,
            // A successful search costs at least one group of ten; a scrape
            // costs at least one page. The reservation includes PDF surcharge.
            minimum_credits: if operation == "search" { 2 } else { 1 },
        })
    }

    /// The service answered: settle with the credits it reported, else keep the estimate.
    pub(crate) fn settle(mut self, reported_credits: Option<u64>) {
        if let Some(t) = self.ticket.as_mut() {
            match reported_credits {
                Some(c) => {
                    let charged = c.max(self.minimum_credits).min(self.estimate_credits);
                    // Preserve the raw report even when the booked charge is capped.
                    t.settle(usd_of(self.price, charged), Some(c));
                }
                None => t.settle(usd_of(self.price, self.estimate_credits), None),
            }
        }
    }

    /// The service refused the call before doing any work: nothing was billed.
    pub(crate) fn release(mut self) {
        if let Some(t) = self.ticket.as_mut() {
            t.release();
        }
    }
}

/// `creditsUsed` of a reply: at the top level (search) or in `data` / `data.metadata`.
pub(crate) fn reported_credits(reply: &Value) -> Option<u64> {
    [
        "/creditsUsed",
        "/data/creditsUsed",
        "/data/metadata/creditsUsed",
    ]
    .iter()
    .find_map(|p| reply.pointer(p).and_then(Value::as_u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_estimates_follow_the_public_price_list() {
        assert_eq!(search_credits(1), 2);
        assert_eq!(search_credits(10), 2);
        assert_eq!(search_credits(11), 4);
        assert_eq!(search_credits(25), 6);
        assert_eq!(scrape_credits(), 2);
    }

    #[test]
    fn price_defaults_to_the_public_rate_for_cloud_and_zero_for_self_hosted() {
        assert!((price_per_credit(None, true) - DEFAULT_CREDIT_USD).abs() < f64::EPSILON);
        assert!(price_per_credit(None, false).abs() < f64::EPSILON);
        assert!((price_per_credit(Some(0.002), true) - 0.002).abs() < f64::EPSILON);
        assert!((price_per_credit(Some(0.002), false) - 0.002).abs() < f64::EPSILON);
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, MAX_CREDIT_USD + 1.0] {
            assert!(
                (price_per_credit(Some(invalid), true) - DEFAULT_CREDIT_USD).abs() < f64::EPSILON
            );
        }
        assert!(
            (price_per_credit(Some(f64::NAN), false) - DEFAULT_CREDIT_USD).abs() < f64::EPSILON
        );
        assert!(is_cloud_host(Some("API.firecrawl.dev.")));
        assert!(!is_cloud_host(Some("fc.example.com")));
    }

    #[test]
    fn priced_self_hosted_calls_require_a_meter() {
        assert!(Metered::begin(None, false, 0.01, "search", 2).is_err());
        assert!(Metered::begin(None, false, 0.0, "search", 2).is_ok());
    }

    #[test]
    fn credits_are_read_from_where_firecrawl_reports_them() {
        assert_eq!(
            reported_credits(&serde_json::json!({"creditsUsed": 4})),
            Some(4)
        );
        assert_eq!(
            reported_credits(&serde_json::json!({"data": {"metadata": {"creditsUsed": 1}}})),
            Some(1)
        );
        assert_eq!(
            reported_credits(&serde_json::json!({"success": true})),
            None
        );
    }
}
