//! Pending paid charges and their reconciliation (`/v1/usage/pending-paid`).
//!
//! A paid web call whose settlement row was never written keeps counting at its
//! estimate (see `storage::PendingPaidCharge`). These owner-only routes list such
//! calls and, after the owner has checked the service's own records, clear one by
//! appending a zero-cost `usage` row. The audit log is never edited.

use axum::Json;
use axum::extract::{Path, State};
use serde::Serialize;
use storage::{PaidReconcile, PendingPaidCharge};
use utoipa::ToSchema;

use crate::AppState;
use crate::error::{ApiError, ErrorBody};

/// A paid call still counted at its estimate.
#[derive(Debug, Serialize, ToSchema)]
pub struct PendingPaidChargeDto {
    /// The call's ledger id (`call_id`).
    pub call_id: String,
    /// Run that made the call.
    pub run_id: String,
    /// Bot of that run, when the run still exists.
    pub bot_id: Option<String>,
    /// `service/operation`, e.g. `firecrawl/search`.
    pub model: String,
    /// The estimate that still counts (USD).
    pub estimate_usd: f64,
    /// When the call started (Unix ms).
    pub started_at_ms: i64,
}

impl From<PendingPaidCharge> for PendingPaidChargeDto {
    fn from(c: PendingPaidCharge) -> Self {
        Self {
            call_id: c.call_id,
            run_id: c.run_id.to_string(),
            bot_id: c.bot_id.map(|b| b.to_string()),
            model: c.model,
            estimate_usd: c.estimate_usd,
            started_at_ms: c.ts_ms,
        }
    }
}

/// Paid calls whose settlement was never recorded, oldest first (owner only).
/// Calls of a run that is still running or waiting for approval are left out.
#[utoipa::path(get, path = "/v1/usage/pending-paid", tag = "usage", security(("bearer" = [])),
    responses((status = 200, body = [PendingPaidChargeDto]), (status = 403, body = ErrorBody)))]
pub(crate) async fn list_pending_paid(
    State(s): State<AppState>,
) -> Result<Json<Vec<PendingPaidChargeDto>>, ApiError> {
    let list = s.storage().list_pending_paid_charges(s.user_id())?;
    Ok(Json(list.into_iter().map(Into::into).collect()))
}

/// Clear one pending paid charge the owner verified was not billed (owner only):
/// appends a `usage` row with `cost_usd: 0` and `cost_source: "reconciled"` for
/// the same run and `call_id`. Refused for an unknown or settled call.
#[utoipa::path(post, path = "/v1/usage/pending-paid/{call_id}/reconcile", tag = "usage",
    security(("bearer" = [])),
    params(("call_id" = String, Path, description = "Ledger id of the pending paid call")),
    responses(
        (status = 200, body = PendingPaidChargeDto),
        (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody),
        (status = 409, body = ErrorBody)
    ))]
pub(crate) async fn reconcile_pending_paid(
    State(s): State<AppState>,
    Path(call_id): Path<String>,
) -> Result<Json<PendingPaidChargeDto>, ApiError> {
    match s
        .storage()
        .reconcile_paid_charge(s.user_id(), &call_id, "user")?
    {
        PaidReconcile::Cleared(c) => Ok(Json(c.into())),
        PaidReconcile::NotFound => Err(ApiError::not_found("pending paid call")),
        PaidReconcile::Settled => Err(ApiError::conflict(
            "this call is already settled or reconciled",
        )),
        PaidReconcile::RunActive => Err(ApiError::conflict(
            "this call's run is still active and may settle by itself; try again after it ends",
        )),
    }
}
