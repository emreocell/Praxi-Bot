//! Metering of paid calls a tool makes to an outside service (not model calls).
//!
//! A tool that spends the owner's money (for example a Firecrawl Cloud search)
//! asks the run's [`PaidCallMeter`] for a [`PaidCallTicket`] before the call. The
//! host checks the bot and installation limits against the estimate, holds it
//! while the call is in flight and writes the usage-ledger row when the ticket
//! ends, so the call counts like a model call. Dropping a ticket that was
//! neither settled nor released keeps the estimate (an unknown outcome is never
//! free).

use std::fmt::Debug;

/// One paid call about to be made.
#[derive(Debug, Clone, PartialEq)]
pub struct PaidCall {
    /// Service id used as the model label in the ledger (`firecrawl`).
    pub service: &'static str,
    /// What the call does (`search`, `scrape`); also the usage purpose detail.
    pub operation: &'static str,
    /// Conservative cost of this call in USD. `0.0` means free (self-hosted):
    /// the call is recorded but never refused.
    pub estimate_usd: f64,
    /// Credits the estimate assumes, for the ledger row.
    pub estimate_credits: u64,
}

/// The run-bound meter the loop puts in the tool context.
pub trait PaidCallMeter: Send + Sync + Debug {
    /// Admit one call: refuse it when the bot (or the bot that asked, for a
    /// helper) or the installation is at a limit, otherwise hold the estimate.
    ///
    /// # Errors
    /// A plain-language reason the call must not be made.
    fn begin(&self, call: &PaidCall) -> Result<Box<dyn PaidCallTicket>, String>;
}

/// The hold on one admitted call. The ledger row is written when it is dropped.
pub trait PaidCallTicket: Send {
    /// The call finished and was billed `credits` (when the service said so)
    /// worth `usd`.
    fn settle(&mut self, usd: f64, credits: Option<u64>);
    /// The service did not bill this call (refused before work, for example a
    /// rejected key or an HTTP error): the row records zero cost.
    fn release(&mut self);
}
