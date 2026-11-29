//! Thin HTTP client of the daemon API used by `bot status|chat|bots|approve`.

use std::fmt;
use std::time::Duration;

use futures_util::StreamExt;
use protocol::{Envelope, Event};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::Result;

/// Process exit codes (stable; see `bot --help`).
pub mod exit {
    /// Any other failure.
    pub const GENERIC: i32 = 1;
    /// The daemon is not reachable.
    pub const UNREACHABLE: i32 = 3;
    /// Missing / wrong token, or a Host / Origin rejection.
    pub const AUTH: i32 = 4;
    /// The requested object does not exist.
    pub const NOT_FOUND: i32 = 5;
    /// The daemon rejected the request (invalid input, conflict, ...).
    pub const REJECTED: i32 = 6;
    /// The run ended with an error or was cancelled.
    pub const RUN_FAILED: i32 = 7;
}

/// An error that carries the process exit code.
#[derive(Debug)]
pub struct ExitError {
    /// Exit code.
    pub code: i32,
    /// Message for stderr.
    pub msg: String,
}

impl fmt::Display for ExitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for ExitError {}

pub fn fail(code: i32, msg: impl Into<String>) -> Box<dyn std::error::Error> {
    Box::new(ExitError {
        code,
        msg: msg.into(),
    })
}

/// Replace every Unicode control character with a space so a name or title
/// cannot emit terminal escape sequences or split a line.
pub fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Owner key of the daemons the tests start.
#[cfg(test)]
pub const TEST_OWNER_KEY: &str = "ownerkey0123456789abcdef0123456789abcdef0123456789abcdef";

/// What this client holds of the owner's authority, so an `owner_key_required` answer can be
/// explained truthfully (the key itself never appears in any message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerAccess {
    /// The key of this data dir's `owner-key` file is held and sent on the routes that need it.
    Held,
    /// The connection is not to the verified daemon of a local data dir (a `--url`, a paired
    /// remote host, a token from the environment): no owner key is ever read for it.
    NotLocal,
    /// The verified local daemon has no `owner-key` file in this data dir.
    NoKeyFile,
    /// The file exists but may not be trusted or read (reason, no content).
    Unreadable(String),
}

/// The owner key of `data_dir` for the verified local daemon, and what that means for messages.
/// The file must be a regular file of this user that nobody else can read.
#[must_use]
pub fn load_owner_key(data_dir: &std::path::Path) -> (Option<String>, OwnerAccess) {
    match daemon_api::read_owner_key_checked(data_dir) {
        Ok(key) => (Some(key), OwnerAccess::Held),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, OwnerAccess::NoKeyFile),
        Err(e) => (None, OwnerAccess::Unreadable(e.to_string())),
    }
}

/// Why the daemon refused an owner-only action, in words that match this client's situation.
fn owner_required_message(access: &OwnerAccess) -> String {
    match access {
        OwnerAccess::Held => "owner authorization required: the daemon did not accept the key in this data directory's `owner-key` file. A daemon started by the desktop app keeps its own owner key in memory only, so that file is not its key: run this action in the desktop app, or stop the app and start `bot serve` in a terminal (it then uses the `owner-key` file)".to_owned(),
        OwnerAccess::NoKeyFile => "owner authorization required, and this data directory has no `owner-key` file. A daemon started with `bot serve` creates it; a daemon started by the desktop app keeps its owner key in memory only, so run this action in the desktop app (or stop the app and start `bot serve` in a terminal)".to_owned(),
        OwnerAccess::Unreadable(why) => format!(
            "owner authorization required, but this data directory's `owner-key` file cannot be used ({why}); it must be a regular file owned by you that only you can read. Restart `bot serve` to repair it"
        ),
        OwnerAccess::NotLocal => "owner authorization required: this connection is not to the verified daemon of a local data directory, so the CLI sends no owner key to it. Run the command on the machine that hosts the daemon, as the account that runs it (`bot serve` or the Praxi service), or use the desktop app".to_owned(),
    }
}

/// A connected client.
pub struct Client {
    base: String,
    token: String,
    /// The owner key of this data dir (the `owner-key` file), sent on the
    /// owner-only routes (`daemon_api::owner::OWNER_ROUTES`) and the ones that are owner-only for
    /// some bodies (`OWNER_WHEN_NEEDED_ROUTES`: bot create / edit) and nowhere else.
    owner_key: Option<String>,
    /// Why `owner_key` is or is not held (for the error shown when the daemon wants it).
    owner_access: OwnerAccess,
    /// Re-proves the daemon owns the loopback socket; run before EVERY request that
    /// carries the token or owner key (the earlier proof can go stale).
    guard: Option<PeerGuard>,
    http: reqwest::Client,
}

/// Fail-closed check that the peer behind `base` is still the verified daemon.
pub type PeerGuard = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

impl Client {
    /// A scoped MCP connection is loopback-only and never follows redirects.
    /// Callers supply the scoped credential, not the daemon owner token.
    pub fn scoped(base: &str, token: String) -> Result<Self> {
        let url =
            url::Url::parse(base).map_err(|_| fail(exit::REJECTED, "invalid MCP daemon URL"))?;
        let local = url
            .host_str()
            .is_some_and(|h| h == "localhost" || h == "127.0.0.1" || h == "[::1]" || h == "::1");
        if !local
            || url.scheme() != "http"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(fail(
                exit::REJECTED,
                "MCP daemon URL must be an HTTP loopback origin",
            ));
        }
        if !token.starts_with("praxi-mcp.") {
            return Err(fail(exit::AUTH, "MCP serve requires a scoped credential"));
        }
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            token,
            owner_key: None,
            owner_access: OwnerAccess::NotLocal,
            guard: None,
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| fail(exit::GENERIC, "cannot build scoped MCP client"))?,
        })
    }

    /// Bounded MCP facade request. Errors never echo response content, request
    /// arguments, URLs or bearer strings supplied by an untrusted daemon.
    pub async fn mcp_request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let endpoint = path.split('?').next().unwrap_or_default();
        if !((method == Method::GET && endpoint == "/v1/mcp-server/tools")
            || (method == Method::POST && endpoint == "/v1/mcp-server/call"))
        {
            return Err(fail(exit::REJECTED, "not an MCP facade endpoint"));
        }
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(daemon_api::mcp_server::MCP_APPROVAL_WAIT + Duration::from_secs(5));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| fail(exit::UNREACHABLE, "MCP daemon request failed"))?;
        if !response.status().is_success() {
            return Err(fail(
                exit::REJECTED,
                format!(
                    "MCP daemon refused the request ({})",
                    response.status().as_u16()
                ),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| fail(exit::GENERIC, "MCP response could not be read"))?
        {
            if bytes.len().saturating_add(chunk.len()) > 128 * 1024 {
                return Err(fail(exit::GENERIC, "MCP response exceeds its byte budget"));
            }
            bytes.extend_from_slice(&chunk);
        }
        // The daemon applies the production redactor. Independently keep this
        // process's own bearer out of any echoed success payload as well.
        // Decode first: JSON escapes must not let a reflected bearer evade
        // masking and become visible only after the caller parses the value.
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| fail(exit::GENERIC, "invalid MCP response"))?;
        let mut redactor = secret_store::Redactor::new();
        redactor.add_secret(&self.token);
        serde_json::from_str(&redactor.redact(&value.to_string()))
            .map_err(|_| fail(exit::GENERIC, "invalid MCP response"))
    }

    /// Client for `base` (e.g. `http://127.0.0.1:47821`) with a bearer token.
    pub fn new(base: &str, token: String) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            token,
            owner_key: None,
            owner_access: OwnerAccess::NotLocal,
            guard: None,
            http: reqwest::Client::new(),
        }
    }

    /// Present `key` on the owner-only routes (the terminal owner's authority).
    #[must_use]
    pub fn with_owner_key(mut self, key: Option<String>) -> Self {
        self.owner_access = if key.is_some() {
            OwnerAccess::Held
        } else {
            OwnerAccess::NotLocal
        };
        self.owner_key = key;
        self
    }

    #[must_use]
    pub fn owner_key(&self) -> Option<&str> {
        self.owner_key.as_deref()
    }

    /// Record why the owner key is missing (see [`load_owner_key`]); used for messages only.
    #[must_use]
    pub fn with_owner_access(mut self, access: OwnerAccess) -> Self {
        self.owner_access = access;
        self
    }

    /// Re-prove the peer immediately before a request carries a secret.
    #[must_use]
    pub fn with_guard(mut self, guard: PeerGuard) -> Self {
        self.guard = Some(guard);
        self
    }

    fn verify_peer(&self) -> Result<()> {
        match &self.guard {
            Some(g) if !g() => Err(fail(
                exit::AUTH,
                "the daemon behind this connection is no longer the verified Praxi daemon;                  refusing to send the API token",
            )),
            _ => Ok(()),
        }
    }

    fn unreachable(&self, e: &reqwest::Error) -> Box<dyn std::error::Error> {
        if e.is_connect() {
            fail(
                exit::UNREACHABLE,
                format!(
                    "daemon not reachable at {}; start it with `bot serve` or check `--port` / `--url`",
                    self.base
                ),
            )
        } else if e.is_timeout() {
            // Same code as before the message was reworded: scripts that retry
            // on 3 keep working; only the text says the daemon may be busy.
            fail(
                exit::UNREACHABLE,
                format!(
                    "daemon request to {} timed out; the daemon may still be working — retry or check `bot status`",
                    self.base
                ),
            )
        } else {
            fail(
                exit::GENERIC,
                format!("daemon request to {} failed: {e}", self.base),
            )
        }
    }

    /// Map an error response to an [`ExitError`].
    async fn check(&self, resp: reqwest::Response) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let msg = body["error"]["message"]
            .as_str()
            .map_or_else(|| status.to_string(), str::to_owned);
        if body["error"]["code"] == daemon_api::owner::OWNER_REQUIRED {
            return Err(fail(exit::AUTH, owner_required_message(&self.owner_access)));
        }
        if body["error"]["code"] == "setup_required" {
            return Err(fail(
                exit::REJECTED,
                "setup required: no LLM provider is configured yet, so the daemon cannot run chats; run `bot setup` for interactive setup or `bot providers add <id>` to add a provider",
            ));
        }
        let code = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => exit::AUTH,
            StatusCode::NOT_FOUND => exit::NOT_FOUND,
            s if s.is_client_error() => exit::REJECTED,
            _ => exit::GENERIC,
        };
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(fail(
                code,
                format!(
                    "daemon authentication failed ({status}): {msg}; check `BOT_API_TOKEN` or use the same `--data-dir` as `bot serve`"
                ),
            ));
        }
        Err(fail(code, format!("{status}: {msg}")))
    }

    /// Send a request, return the JSON body (`Null` for empty bodies).
    pub async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        self.request_with(method, path, body, None, Duration::from_secs(30))
            .await
    }

    /// Like [`Self::request`] but with a longer HTTP timeout (MCP server enablement).
    pub async fn request_long(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        self.request_with(method, path, body, None, timeout).await
    }

    /// Send a request and return the raw body. Chat export answers with
    /// Markdown or JSON, so its response cannot go through [`Self::request`].
    pub async fn request_bytes(&self, method: Method, path: &str) -> Result<Vec<u8>> {
        self.verify_peer()?;
        let owner_key = self
            .owner_key
            .as_deref()
            .filter(|_| daemon_api::owner::wants_owner_key(method.as_str(), path));
        let mut rb = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(30));
        if let Some(key) = owner_key {
            rb = rb.header(daemon_api::owner::OWNER_HEADER, key);
        }
        let resp = rb.send().await.map_err(|e| self.unreachable(&e))?;
        let resp = self.check(resp).await?;
        Ok(resp
            .bytes()
            .await
            .map_err(|e| self.unreachable(&e))?
            .to_vec())
    }

    /// An owner-only request: also carries the owner key (host: the data dir's
    /// `owner-key` file) in `x-praxi-owner-key`.
    pub async fn request_owner(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        owner_key: &str,
    ) -> Result<Value> {
        self.request_with(method, path, body, Some(owner_key), Duration::from_secs(30))
            .await
    }

    async fn request_with(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        owner_key: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        self.verify_peer()?;
        let owner_key = owner_key.or_else(|| {
            self.owner_key
                .as_deref()
                .filter(|_| daemon_api::owner::wants_owner_key(method.as_str(), path))
        });
        let mut rb = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(timeout);
        if let Some(key) = owner_key {
            rb = rb.header(daemon_api::owner::OWNER_HEADER, key);
        }
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let resp = rb.send().await.map_err(|e| self.unreachable(&e))?;
        let resp = self.check(resp).await?;
        if resp.status() == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let bytes = resp.bytes().await?;
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|e| {
            fail(
                exit::GENERIC,
                format!("daemon returned invalid JSON from {path}: {e}"),
            )
        })
    }

    /// `GET /v1/health` (no token needed).
    pub async fn health(&self) -> Result<Value> {
        let resp = self
            .http
            .get(format!("{}/v1/health", self.base))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| self.unreachable(&e))?;
        Ok(self.check(resp).await?.json().await?)
    }

    /// The owner key (when this terminal has it) marks the event stream as the
    /// manager's: without it the daemon withholds approval/question events.
    fn owner_headers(&self) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        if let Some(v) = self
            .owner_key
            .as_deref()
            .and_then(|k| reqwest::header::HeaderValue::from_str(k).ok())
        {
            h.insert(daemon_api::owner::OWNER_HEADER, v);
        }
        h
    }

    /// Open the daemon-wide event stream (live events from now on).  Open it
    /// *before* sending a message, then hand it to [`Self::follow_tree`], so
    /// no early event is missed.
    ///
    /// # Errors
    /// Daemon errors.
    pub async fn open_events(&self) -> Result<reqwest::Response> {
        self.verify_peer()?;
        let resp = self
            .http
            .get(format!("{}/v1/events", self.base))
            .bearer_auth(&self.token)
            .headers(self.owner_headers())
            .send()
            .await
            .map_err(|e| self.unreachable(&e))?;
        self.check(resp).await
    }

    /// The outcome of a run that has already ended, from `GET /v1/runs/{id}`
    /// (`None` while it is still running or the lookup fails).  The outer
    /// `Option` is "finished?", the inner one the run's error.
    async fn finished_result(&self, run_id: &str) -> Option<Option<String>> {
        let run = self
            .request(Method::GET, &format!("/v1/runs/{run_id}"), None)
            .await
            .ok()?;
        let error = run["error"].as_str().map(str::to_owned);
        match run["state"].as_str()? {
            "succeeded" => Some(error),
            "failed" => Some(Some(error.unwrap_or_else(|| "run failed".to_owned()))),
            "cancelled" => Some(Some(error.unwrap_or_else(|| "run cancelled".to_owned()))),
            _ => None,
        }
    }

    /// Follow a run **and its subagents** on the global stream `first` (from
    /// [`Self::open_events`]), reconnecting with the daemon-wide
    /// `Last-Event-ID`.  Returns the root run's final error (`None` = success).
    ///
    /// # Errors
    /// The stream cannot be kept alive.
    pub async fn follow_tree(
        &self,
        first: reqwest::Response,
        run_id: &str,
        mut on_event: impl FnMut(&str, &Envelope),
    ) -> Result<Option<String>> {
        let mut tree = RunTree::new(run_id);
        let mut last: Option<u64> = None;
        let mut failures = 0u32;
        let mut resp = Some(first);
        loop {
            let reconnecting = resp.is_none();
            let current = if let Some(r) = resp.take() {
                r
            } else {
                self.verify_peer()?;
                let mut rb = self
                    .http
                    .get(format!("{}/v1/events", self.base))
                    .bearer_auth(&self.token)
                    .headers(self.owner_headers());
                if let Some(l) = last {
                    rb = rb.header("Last-Event-ID", l.to_string());
                }
                match rb.send().await {
                    Ok(r) => self.check(r).await?,
                    Err(e) => return Err(self.unreachable(&e)),
                }
            };
            // Reconnected without a cursor (the first stream ended before it
            // delivered anything): the daemon only sends live events now, so a
            // run that finished in between would never report.  The stream is
            // already open, hence anything after this check arrives live.
            if reconnecting
                && last.is_none()
                && let Some(result) = self.finished_result(run_id).await
            {
                return Ok(result);
            }
            let mut stream = current.bytes_stream();
            let mut buf = SseBuf::default();
            while let Some(chunk) = stream.next().await {
                let Ok(chunk) = chunk else { break };
                buf.push(&chunk);
                while let Some(block) = buf.next_block() {
                    if let Some(id) = sse_id(&block) {
                        last = Some(id);
                    }
                    let Some(data) = sse_data(&block) else {
                        continue;
                    };
                    let Ok(env) = serde_json::from_str::<Envelope>(&data) else {
                        continue;
                    };
                    if !tree.accepts(&env) {
                        continue;
                    }
                    on_event(&data, &env);
                    if tree.is_root_finished(&env)
                        && let Event::RunFinished(f) = &env.event
                    {
                        return Ok(f.error.clone());
                    }
                }
            }
            failures += 1;
            if failures > 5 {
                return Err(fail(
                    exit::GENERIC,
                    "event stream ended before the run finished",
                ));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    #[cfg(test)]
    /// Follow a run's SSE stream, reconnecting with `Last-Event-ID` when the
    /// connection drops before `run_finished`.  `on_event` gets the raw JSON
    /// data line and the parsed envelope; returns the run's final error
    /// (`None` = success).
    pub async fn follow_run(
        &self,
        run_id: &str,
        mut on_event: impl FnMut(&str, &Envelope),
    ) -> Result<Option<String>> {
        let mut last: Option<u64> = None;
        let mut failures = 0u32;
        loop {
            self.verify_peer()?;
            let mut rb = self
                .http
                .get(format!("{}/v1/events?run_id={run_id}", self.base))
                .bearer_auth(&self.token)
                .headers(self.owner_headers());
            if let Some(l) = last {
                rb = rb.header("Last-Event-ID", l.to_string());
            }
            let outcome = match rb.send().await {
                Ok(resp) => {
                    let resp = self.check(resp).await?;
                    let mut stream = resp.bytes_stream();
                    let mut buf = SseBuf::default();
                    let mut finished = None;
                    'read: while let Some(chunk) = stream.next().await {
                        let Ok(chunk) = chunk else { break };
                        buf.push(&chunk);
                        while let Some(block) = buf.next_block() {
                            let Some(data) = sse_data(&block) else {
                                continue;
                            };
                            let Ok(env) = serde_json::from_str::<Envelope>(&data) else {
                                continue;
                            };
                            last = Some(env.seq);
                            on_event(&data, &env);
                            if let Event::RunFinished(f) = &env.event {
                                finished = Some(f.error.clone());
                                break 'read;
                            }
                        }
                    }
                    finished
                }
                Err(e) => return Err(self.unreachable(&e)),
            };
            if let Some(result) = outcome {
                return Ok(result);
            }
            failures += 1;
            if failures > 5 {
                return Err(fail(
                    exit::GENERIC,
                    "event stream ended before the run finished",
                ));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

/// The runs of one request: the root run and every subagent below it.
///
/// The global event stream carries all runs; this picks the ones a `bot chat`
/// call must show (so an approval raised inside a subagent is not missed).
#[derive(Debug)]
pub struct RunTree {
    root: String,
    ids: std::collections::HashSet<String>,
}

impl RunTree {
    /// A tree with only `root`.
    #[must_use]
    pub fn new(root: &str) -> Self {
        Self {
            root: root.to_owned(),
            ids: std::iter::once(root.to_owned()).collect(),
        }
    }

    /// Whether `env` belongs to the tree (remembering new children).
    pub fn accepts(&mut self, env: &Envelope) -> bool {
        let payload = serde_json::to_value(&env.event).unwrap_or(Value::Null);
        let run = payload["run_id"].as_str();
        let parent = env
            .parent_run_id
            .map(|p| p.to_string())
            .or_else(|| payload["parent_run_id"].as_str().map(str::to_owned));
        if run.is_some_and(|r| self.ids.contains(r)) {
            return true;
        }
        match (parent, run) {
            (Some(p), Some(r)) if self.ids.contains(&p) => {
                self.ids.insert(r.to_owned());
                true
            }
            // Child events without a payload run id (workflow events).
            (Some(p), None) => self.ids.contains(&p),
            _ => false,
        }
    }

    /// Whether `env` is the end of the root run.
    #[must_use]
    pub fn is_root_finished(&self, env: &Envelope) -> bool {
        matches!(&env.event, Event::RunFinished(f) if f.run_id.to_string() == self.root)
    }
}

/// Receive buffer of an SSE stream.  It holds *bytes*: a network chunk may end
/// in the middle of a multi-byte character, so text is only decoded once a
/// whole block (terminated by a blank line, `\n` or `\r\n`) is there.
#[derive(Debug, Default)]
pub struct SseBuf {
    buf: Vec<u8>,
}

impl SseBuf {
    /// Append a network chunk.
    pub fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// The next complete block (line endings normalised to `\n`, ending in a
    /// blank line), if one is buffered.
    pub fn next_block(&mut self) -> Option<String> {
        let mut line_start = 0;
        while let Some(rel) = self.buf[line_start..].iter().position(|b| *b == b'\n') {
            let end = line_start + rel;
            let line = &self.buf[line_start..end];
            let blank = line.is_empty() || line == b"\r";
            if blank && line_start == 0 {
                // Stray blank line between blocks.
                self.buf.drain(..=end);
                continue;
            }
            if blank {
                let raw: Vec<u8> = self.buf.drain(..=end).collect();
                return Some(String::from_utf8_lossy(&raw).replace("\r\n", "\n"));
            }
            line_start = end + 1;
        }
        None
    }
}

/// The `id:` of an SSE block.
fn sse_id(block: &str) -> Option<u64> {
    block
        .lines()
        .find_map(|l| l.strip_prefix("id:"))
        .and_then(|v| v.trim().parse().ok())
}

/// The joined `data:` lines of one SSE block.
pub fn sse_data(block: &str) -> Option<String> {
    let data: Vec<&str> = block
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    (!data.is_empty()).then(|| data.join("\n"))
}

/// Body of `POST /v1/approvals/{id}`.
pub fn decision_body(deny: bool, scope: &str, reason: Option<&str>) -> Value {
    if deny {
        json!({"decision": "deny", "reason": reason})
    } else {
        json!({"decision": "approve", "scope": scope})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sse_blocks() {
        let b = "id: 3\nevent: message_delta\ndata: {\"a\":1}\n\n";
        assert_eq!(sse_data(b).as_deref(), Some("{\"a\":1}"));
        assert_eq!(sse_data(": keep-alive\n\n"), None);
        assert_eq!(sse_data("data: a\ndata: b\n\n").as_deref(), Some("a\nb"));
    }

    fn env(event: Event, parent: Option<protocol::RunId>) -> Envelope {
        Envelope::new(0, event).with_parent(parent)
    }

    #[test]
    fn run_tree_follows_children_and_grandchildren_only() {
        use protocol::RunId;
        use protocol::event::{MessageDelta, RunFinished, SubagentStarted};
        let (root, child, grand, other) = (RunId::new(), RunId::new(), RunId::new(), RunId::new());
        let mut t = RunTree::new(&root.to_string());
        let delta = |r| {
            Event::MessageDelta(MessageDelta {
                run_id: r,
                text: "x".into(),
            })
        };
        assert!(t.accepts(&env(delta(root), None)));
        assert!(!t.accepts(&env(delta(other), None)));
        // The child announces itself on the parent stream, then speaks with `parent_run_id`.
        let started = Event::SubagentStarted(SubagentStarted {
            run_id: child,
            parent_run_id: root,
            task: "t".into(),
            call_id: None,
            helper: None,
        });
        assert!(t.accepts(&env(started, None)));
        assert!(t.accepts(&env(delta(child), Some(root))));
        assert!(t.accepts(&env(delta(grand), Some(child))));
        assert!(t.accepts(&env(delta(grand), Some(child))));
        assert!(!t.accepts(&env(delta(other), Some(other))));
        let fin = |r| {
            Event::RunFinished(RunFinished {
                run_id: r,
                error: None,
            })
        };
        assert!(!t.is_root_finished(&env(fin(child), Some(root))));
        assert!(t.is_root_finished(&env(fin(root), None)));
    }

    #[test]
    fn sse_buffer_keeps_multibyte_characters_split_across_chunks() {
        let block = "id: 1\ndata: {\"t\":\"şğ😀\"}\n\n";
        let bytes = block.as_bytes();
        // Every possible split point, including inside each character.
        for cut in 0..=bytes.len() {
            let mut b = SseBuf::default();
            b.push(&bytes[..cut]);
            let early = b.next_block();
            b.push(&bytes[cut..]);
            let got = early.or_else(|| b.next_block()).unwrap();
            assert_eq!(got, block, "cut at {cut}");
            assert_eq!(b.next_block(), None);
        }
    }

    #[test]
    fn sse_buffer_handles_crlf_and_several_blocks() {
        let mut b = SseBuf::default();
        b.push(b"id: 1\r\ndata: a\r\n\r\nid: 2\r\ndata: b\r\n\r\nid: 3\r\nda");
        assert_eq!(b.next_block().as_deref(), Some("id: 1\ndata: a\n\n"));
        assert_eq!(b.next_block().as_deref(), Some("id: 2\ndata: b\n\n"));
        assert_eq!(b.next_block(), None, "the third block is incomplete");
        b.push(b"ta: c\n\n");
        assert_eq!(b.next_block().as_deref(), Some("id: 3\ndata: c\n\n"));
    }

    #[tokio::test]
    async fn a_failed_peer_guard_stops_the_request_before_any_secret_is_sent() {
        // Nothing listens on port 1: if the guard did not stop the request the error
        // would be "unreachable", not the guard's refusal.
        let client = Client::new("http://127.0.0.1:1", "t".repeat(64))
            .with_owner_key(Some("k".to_owned()))
            .with_guard(std::sync::Arc::new(|| false));
        let err = client
            .request(Method::GET, "/v1/chats", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no longer the verified"), "{err}");
        assert!(client.open_events().await.is_err());
    }

    #[tokio::test]
    async fn follow_tree_polls_the_run_when_it_reconnects_without_a_cursor() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let run = "11111111-1111-1111-1111-111111111111";
        let server = MockServer::start().await;
        // Every event stream ends at once, without a single event.
        Mock::given(method("GET"))
            .and(path("/v1/events"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                ": keep-alive

",
            ))
            .mount(&server)
            .await;
        // The run finished while no stream was connected.
        Mock::given(method("GET"))
            .and(path(format!("/v1/runs/{run}")))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": run, "state": "failed", "error": "boom"})),
            )
            .mount(&server)
            .await;
        let c = Client::new(&server.uri(), "t".into());
        let first = c.open_events().await.unwrap();
        let got =
            tokio::time::timeout(Duration::from_secs(5), c.follow_tree(first, run, |_, _| {}))
                .await
                .expect("must not hang or retry forever")
                .unwrap();
        assert_eq!(got.as_deref(), Some("boom"));
    }

    #[test]
    fn sse_ids_are_parsed() {
        assert_eq!(sse_id("id: 42\nevent: x\ndata: {}\n\n"), Some(42));
        assert_eq!(sse_id("data: {}\n\n"), None);
    }

    #[test]
    fn decision_bodies() {
        assert_eq!(
            decision_body(false, "always", None),
            json!({"decision": "approve", "scope": "always"})
        );
        assert_eq!(
            decision_body(true, "once", Some("no")),
            json!({"decision": "deny", "reason": "no"})
        );
    }

    #[tokio::test]
    async fn the_owner_required_message_matches_why_no_key_was_sent() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/v1/bots/b/engine"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": daemon_api::owner::OWNER_REQUIRED, "message": "needs key"}
            })))
            .mount(&server)
            .await;
        let cases = [
            (OwnerAccess::NotLocal, "sends no owner key"),
            (OwnerAccess::NoKeyFile, "has no `owner-key` file"),
            (
                OwnerAccess::Unreadable("owner-key is readable by other users".into()),
                "cannot be used (owner-key is readable by other users)",
            ),
            (OwnerAccess::Held, "did not accept the key"),
        ];
        for (access, expect) in cases {
            let c = Client::new(&server.uri(), "tok".into()).with_owner_access(access);
            let err = c
                .request(Method::PUT, "/v1/bots/b/engine", Some(json!({})))
                .await
                .unwrap_err();
            let e = err.downcast_ref::<ExitError>().unwrap();
            assert_eq!(e.code, exit::AUTH);
            assert!(e.msg.contains(expect), "{}", e.msg);
        }
    }

    #[tokio::test]
    async fn the_owner_key_goes_on_owner_routes_and_bot_edits_and_nowhere_else() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let key = "k".repeat(64);
        let server = MockServer::start().await;
        for (m, p) in [("POST", "/v1/bots"), ("PUT", "/v1/bots/b/engine")] {
            Mock::given(method(m))
                .and(path(p))
                .and(header(daemon_api::owner::OWNER_HEADER, key.as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
                .expect(1)
                .mount(&server)
                .await;
        }
        // a plain token route: checked below that no owner key header went with it
        Mock::given(method("POST"))
            .and(path("/v1/chats"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
        let c = Client::new(&server.uri(), "tok".into()).with_owner_key(Some(key.clone()));
        c.request(Method::POST, "/v1/bots", Some(json!({})))
            .await
            .unwrap();
        c.request(Method::PUT, "/v1/bots/b/engine", Some(json!({})))
            .await
            .unwrap();
        c.request(Method::POST, "/v1/chats", Some(json!({})))
            .await
            .unwrap();
        let received = server.received_requests().await.unwrap();
        let chats = received
            .iter()
            .find(|r| r.url.path() == "/v1/chats")
            .unwrap();
        assert!(
            !chats.headers.contains_key(daemon_api::owner::OWNER_HEADER),
            "the key must not travel on a token route"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_owner_key_is_read_only_from_a_private_file_of_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        std::fs::set_permissions(data, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(load_owner_key(data), (None, OwnerAccess::NoKeyFile));
        let key = "cd".repeat(32);
        let file = data.join(daemon_api::OWNER_KEY_FILE_NAME);
        std::fs::write(&file, &key).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (none, access) = load_owner_key(data);
        assert!(none.is_none());
        let OwnerAccess::Unreadable(why) = access else {
            panic!("a world-readable key file must not be used");
        };
        assert!(!why.contains(&key), "{why}");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load_owner_key(data), (Some(key), OwnerAccess::Held));
    }
}
