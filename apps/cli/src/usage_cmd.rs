//! `bot usage pending|reconcile`: paid web calls whose settlement was never recorded.
//!
//! Such a call keeps counting at its estimate until its spending window ends. After the
//! owner has checked the service's own records (the Firecrawl dashboard, the invoice), one
//! call can be cleared: the daemon appends a zero-cost `usage` row for it. Both routes are
//! owner-only; the client attaches the owner key when it holds one.

use std::io::Write;

use clap::Subcommand;
use reqwest::Method;
use serde_json::Value;

use crate::Result;
use crate::client::{Client, exit, fail, printable};

/// `bot usage` subcommands.
#[derive(Subcommand)]
pub(crate) enum UsageCmd {
    /// List paid calls still counted at their estimate because no settlement was recorded.
    Pending,
    /// Clear one pending paid charge after checking it was not billed (owner only).
    Reconcile {
        /// Call id shown by `bot usage pending`.
        call_id: String,
        /// Confirm that the service's own records show this call was not billed.
        #[arg(long)]
        yes: bool,
    },
}

pub(crate) async fn run(
    c: &Client,
    action: &UsageCmd,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    match action {
        UsageCmd::Pending => pending(c, json, out).await,
        UsageCmd::Reconcile { call_id, yes } => reconcile(c, call_id, *yes, json, out).await,
    }
}

fn line(c: &Value) -> String {
    format!(
        "{}  {}  ${:.4}  run {}",
        printable(c["call_id"].as_str().unwrap_or("?")),
        printable(c["model"].as_str().unwrap_or("?")),
        c["estimate_usd"].as_f64().unwrap_or(0.0),
        printable(c["run_id"].as_str().unwrap_or("?")),
    )
}

async fn pending(c: &Client, json: bool, out: &mut dyn Write) -> Result<()> {
    let list = c
        .request(Method::GET, "/v1/usage/pending-paid", None)
        .await?;
    if json {
        writeln!(out, "{}", serde_json::to_string(&list)?)?;
        return Ok(());
    }
    let items = list.as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        writeln!(out, "(no pending paid charges)")?;
    }
    for item in &items {
        writeln!(out, "{}", line(item))?;
    }
    Ok(())
}

async fn reconcile(
    c: &Client,
    call_id: &str,
    yes: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    if !yes {
        return Err(fail(
            exit::REJECTED,
            "check the service's own records first; if this call was not billed, run again with --yes",
        ));
    }
    let Ok(call_id) = uuid::Uuid::parse_str(call_id) else {
        return Err(fail(exit::REJECTED, "the call id must be a UUID"));
    };
    let path = format!("/v1/usage/pending-paid/{call_id}/reconcile");
    let cleared = c.request(Method::POST, &path, None).await?;
    if json {
        writeln!(out, "{}", serde_json::to_string(&cleared)?)?;
        return Ok(());
    }
    writeln!(out, "cleared: {}", line(&cleared))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const TOKEN: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd";
    const CALL: &str = "0190f000-0000-7000-8000-000000000001";

    #[tokio::test]
    async fn reconcile_needs_yes_and_then_posts_the_call_id() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/v1/usage/pending-paid/{CALL}/reconcile")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "call_id": CALL, "run_id": "r1", "model": "firecrawl/search",
                "estimate_usd": 0.01, "started_at_ms": 1,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let c = Client::new(&server.uri(), TOKEN.to_owned());
        let mut out = Vec::new();
        let refused = UsageCmd::Reconcile {
            call_id: CALL.into(),
            yes: false,
        };
        assert!(run(&c, &refused, false, &mut out).await.is_err());
        let bad = UsageCmd::Reconcile {
            call_id: "../x".into(),
            yes: true,
        };
        assert!(run(&c, &bad, false, &mut out).await.is_err());
        let ok = UsageCmd::Reconcile {
            call_id: CALL.into(),
            yes: true,
        };
        run(&c, &ok, false, &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("cleared:") && text.contains("firecrawl/search"),
            "{text}"
        );
    }
}
