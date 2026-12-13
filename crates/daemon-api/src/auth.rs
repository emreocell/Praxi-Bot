//! Per-install API token and the request guard (Host / Origin / bearer).

use std::path::{Path, PathBuf};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::AppState;
use crate::error::ApiError;

/// File name of the token inside the data directory.
pub const TOKEN_FILE_NAME: &str = "api-token";

/// Path of the token file for a data directory.
#[must_use]
pub fn token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(TOKEN_FILE_NAME)
}

/// A loaded token and whether the file's permissions could be restricted.
#[derive(Debug, Clone)]
pub struct TokenInfo {
    /// The token (64 hex characters).
    pub token: String,
    /// `false` if restricting the file to the current user failed (best effort
    /// on Windows); callers should warn.
    pub restricted: bool,
}

fn valid_token(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Read the token written by the daemon (for clients such as the CLI or the
/// desktop app).
///
/// # Errors
/// I/O errors, or a malformed file.
pub fn read_token(data_dir: &Path) -> std::io::Result<String> {
    let s = std::fs::read_to_string(token_path(data_dir))?;
    let s = s.trim();
    if valid_token(s) {
        Ok(s.to_owned())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "api-token file is malformed",
        ))
    }
}

/// Load the install's token, creating a random one (256 bits) on first use.
///
/// On Unix the file is created `0600`; an existing file is checked through
/// the open descriptor (owner = the data directory's owner, no group / other
/// bits) and repaired to `0600`, or rejected.  On Windows the file is created
/// empty, restricted to the current user with `icacls`, and only then filled;
/// an existing file gets the same restriction re-applied.
/// [`TokenInfo::restricted`] reports what really happened.
///
/// # Errors
/// I/O errors, no OS randomness, or an existing token file that is a symlink,
/// owned by someone else, or whose permissions cannot be repaired.
pub fn load_or_create_token(data_dir: &Path) -> std::io::Result<TokenInfo> {
    load_or_create_named(data_dir, TOKEN_FILE_NAME)
}

/// File of the headless host's owner key (distinct from `api-token`).
pub const OWNER_KEY_FILE_NAME: &str = "owner-key";

/// The headless host's owner key, created `0600` on first use like the token.
/// It authorises exactly the owner-only operations (key export, administration
/// grants) and is never given to bots, engines or the MCP facade.
///
/// # Errors
/// As [`load_or_create_token`].
pub fn load_or_create_owner_key(data_dir: &Path) -> std::io::Result<String> {
    load_or_create_named(data_dir, OWNER_KEY_FILE_NAME).map(|i| i.token)
}

/// Read the owner key file (for the host's own `bot host ...` commands).
///
/// # Errors
/// I/O errors, or a malformed file.
pub fn read_owner_key(data_dir: &Path) -> std::io::Result<String> {
    let s = std::fs::read_to_string(data_dir.join(OWNER_KEY_FILE_NAME))?;
    let s = s.trim();
    if valid_token(s) {
        Ok(s.to_owned())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "owner-key file is malformed",
        ))
    }
}

/// Read the owner key file the way a client may trust it: a regular file (no symlink, no extra
/// hard links) owned by the current user that nobody else can read, in a data directory that
/// neither the group nor others can write (on Windows: a file whose ACL grants access only to
/// the current user, SYSTEM and Administrators). Stricter than the daemon's own token check,
/// which tolerates a group-writable data directory (umask 002): this key authorises the
/// owner-only operations, and a group member could otherwise swap the file in the window
/// before it is opened. Nothing is repaired here (the daemon does that when it starts): a file that
/// fails the check is an error, never a key a stranger could have planted or read.
///
/// # Errors
/// `NotFound` when there is no file, `PermissionDenied` when it fails the check, `InvalidData`
/// for a malformed key, other I/O errors as they are.
pub fn read_owner_key_checked(data_dir: &Path) -> std::io::Result<String> {
    let content = read_private_file(data_dir, &data_dir.join(OWNER_KEY_FILE_NAME))?;
    let s = content.trim();
    if valid_token(s) {
        Ok(s.to_owned())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "owner-key file is malformed",
        ))
    }
}

#[cfg(unix)]
fn read_private_file(data_dir: &Path, path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let deny = |m: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, m.to_owned());
    if std::fs::metadata(data_dir)?.mode() & 0o022 != 0 {
        return Err(deny("data directory is writable by its group or by others"));
    }
    let flags =
        rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(checked_open_flags(flags.bits())?)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(deny("owner-key is not a regular file"));
    }
    if meta.nlink() != 1 {
        return Err(deny("owner-key has more than one hard link"));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(deny("owner-key is not owned by the current user"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(deny("owner-key is readable by other users"));
    }
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

/// Windows: besides refusing a symlink or a non-file, the file's ACL (as SDDL, from
/// `icacls /save`, which names SIDs rather than localised account names) must grant access to
/// the current user alone, which is what `restrict_permissions` leaves when the daemon creates
/// the file. Nothing is repaired here.
#[cfg(not(unix))]
fn read_private_file(_data_dir: &Path, path: &Path) -> std::io::Result<String> {
    let deny = |m: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, m.to_owned());
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(deny("owner-key is not a regular file"));
    }
    let sid = current_user_sid()?;
    let scratch = tempfile::tempdir()?;
    let saved = scratch.path().join("acl.txt");
    let status = std::process::Command::new(system_command("icacls.exe")?)
        .arg(path)
        .arg("/save")
        .arg(&saved)
        .arg("/q")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        return Err(deny("owner-key permissions could not be checked"));
    }
    if !acl_is_private(&decode_icacls_save(&std::fs::read(&saved)?), &sid) {
        return Err(deny("owner-key is accessible to other users"));
    }
    std::fs::read_to_string(path)
}

/// `icacls /save` writes UTF-16LE with a byte-order mark (UTF-8 is tolerated).
#[cfg(any(not(unix), test))]
fn decode_icacls_save(bytes: &[u8]) -> String {
    match bytes.strip_prefix(&[0xFF, 0xFE]) {
        Some(utf16) => String::from_utf16_lossy(
            &utf16
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect::<Vec<_>>(),
        ),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Whether the DACL in an `icacls /save` listing (`<path>` line, then SDDL such as
/// `D:PAI(A;;FA;;;S-1-5-21-...)`) has at least one entry and every entry names `user_sid`.
/// Anything not understood (a conditional or otherwise unusual entry, no DACL) counts as foreign:
/// fail closed.
#[cfg(any(not(unix), test))]
fn acl_is_private(listing: &str, user_sid: &str) -> bool {
    let Some(dacl) = listing.lines().find_map(|l| l.trim().strip_prefix("D:")) else {
        return false;
    };
    // The DACL ends where an SACL starts.
    let dacl = dacl.split_once("S:").map_or(dacl, |(d, _)| d);
    let mut rest = dacl.trim_start_matches(|c: char| c != '(');
    let mut entries = 0;
    while let Some(after) = rest.strip_prefix('(') {
        let Some((ace, tail)) = after.split_once(')') else {
            return false;
        };
        // type;flags;rights;object guid;inherit guid;trustee
        let f: Vec<&str> = ace.split(';').collect();
        if f.len() != 6 || !matches!(f[0], "A" | "D") || !f[5].eq_ignore_ascii_case(user_sid) {
            return false;
        }
        entries += 1;
        rest = tail;
    }
    entries > 0 && rest.trim().is_empty()
}

fn load_or_create_named(data_dir: &Path, name: &str) -> std::io::Result<TokenInfo> {
    if let Some(info) = existing_token(data_dir, name)? {
        return Ok(info);
    }
    std::fs::create_dir_all(data_dir)?;
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut token = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(token, "{b:02x}");
    }
    let path = data_dir.join(name);
    let restricted = write_private(&path, &token)?;
    Ok(TokenInfo { token, restricted })
}

/// The token of an existing, usable file with its permissions verified;
/// `None` when there is none or it is malformed (a new one replaces it).
fn existing_token(data_dir: &Path, name: &str) -> std::io::Result<Option<TokenInfo>> {
    let path = data_dir.join(name);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "api-token is not a regular file",
            ));
        }
        Ok(_) => {}
    }
    let (content, restricted) = read_verified(data_dir, &path)?;
    let t = content.trim();
    Ok(valid_token(t).then(|| TokenInfo {
        token: t.to_owned(),
        restricted,
    }))
}

#[cfg(unix)]
fn read_verified(data_dir: &Path, path: &Path) -> std::io::Result<(String, bool)> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let deny = |m: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, m.to_owned());
    // The data directory must not be world writable (anyone could swap the
    // file); group-writable stays allowed (umask 002 is the common default).
    if std::fs::metadata(data_dir)?.mode() & 0o002 != 0 {
        return Err(deny("data directory is world writable"));
    }
    let flags =
        rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;
    // No symlink is followed (O_NOFOLLOW, atomic with the open), no FIFO blocks.
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(checked_open_flags(flags.bits())?)
        .open(path)?;
    let meta = f.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.is_file() {
        return Err(deny("api-token is not a regular file"));
    }
    if meta.nlink() != 1 {
        return Err(deny("api-token has more than one hard link"));
    }
    if meta.uid() != euid {
        return Err(deny("api-token is not owned by the current user"));
    }
    if meta.mode() & 0o077 != 0 {
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        if f.metadata()?.mode() & 0o077 != 0 {
            return Err(deny("api-token permissions could not be restricted"));
        }
    }
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok((s, true))
}

#[cfg(unix)]
fn checked_open_flags(bits: u32) -> std::io::Result<i32> {
    i32::try_from(bits).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "api-token open flags cannot be represented by the operating system",
        )
    })
}

/// Windows: the ACL is restricted *before* the secret is read; failing to do
/// so is an error (no token is served from a file we could not protect).
#[cfg(not(unix))]
fn read_verified(_data_dir: &Path, path: &Path) -> std::io::Result<(String, bool)> {
    restrict_permissions(path)?;
    Ok((std::fs::read_to_string(path)?, true))
}

#[cfg(unix)]
pub(crate) fn write_private(path: &Path, content: &str) -> std::io::Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(content.as_bytes())?;
    Ok(true)
}

/// Create the file empty, restrict it, then write the secret: the token never
/// sits in a file with inherited (wider) permissions.  If the restriction
/// fails the file is removed and the error returned (startup fails visibly).
#[cfg(not(unix))]
pub(crate) fn write_private(path: &Path, content: &str) -> std::io::Result<bool> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    if let Err(e) = restrict_permissions(path) {
        drop(f);
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    f.write_all(content.as_bytes())?;
    Ok(true)
}

/// SID of the current user (`whoami /user`), not a spoofable env var.
#[cfg(not(unix))]
fn current_user_sid() -> std::io::Result<String> {
    let out = std::process::Command::new(system_command("whoami.exe")?)
        .args(["/user", "/fo", "csv", "/nh"])
        .output()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .rsplit(',')
        .next()
        .map(|f| f.trim().trim_matches('"').to_owned())
        .filter(|sid| out.status.success() && sid.starts_with("S-1-"))
        .ok_or_else(|| std::io::Error::other("cannot determine the current user's SID"))
}

/// Security utilities must never be resolved through the working directory or PATH.
#[cfg(not(unix))]
fn system_command(name: &str) -> std::io::Result<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| std::io::Error::other("SystemRoot must be an absolute path"))?;
    Ok(root.join("System32").join(name))
}

#[cfg(not(unix))]
fn restrict_permissions(path: &Path) -> std::io::Result<()> {
    let sid = current_user_sid()?;
    let icacls = |args: &[&std::ffi::OsStr]| -> std::io::Result<()> {
        let st = std::process::Command::new(system_command("icacls.exe")?)
            .arg(path)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        st.success().then_some(()).ok_or_else(|| {
            std::io::Error::other("icacls failed: api-token permissions could not be restricted")
        })
    };
    let grant = std::ffi::OsString::from(format!("*{sid}:(R,W)"));
    // Drop explicit entries first (a pre-existing file may carry any), then
    // the inherited ones, then grant the current user alone.
    icacls(&["/reset".as_ref()])?;
    icacls(&[
        "/inheritance:r".as_ref(),
        "/grant:r".as_ref(),
        grant.as_ref(),
    ])
}

/// Constant-time equality (length leaks, content does not).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether a `Host` header value names a loopback host (any port).
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let name = if let Some(rest) = h.strip_prefix('[') {
        match rest.split_once(']') {
            Some((inner, tail)) if tail.is_empty() || is_port(tail.strip_prefix(':')) => inner,
            _ => return false,
        }
    } else {
        match h.rsplit_once(':') {
            Some((n, p)) if is_port(Some(p)) => n,
            Some(_) => return false,
            None => h.as_str(),
        }
    };
    matches!(name, "localhost" | "127.0.0.1" | "::1")
}

fn is_port(p: Option<&str>) -> bool {
    p.is_some_and(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

/// Request guard, outermost layer: Host check, Origin check, CORS preflight,
/// then bearer auth (except `GET /v1/health`).
pub(crate) async fn guard(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    // DNS-rebinding protection: only loopback host names.
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(is_loopback_host);
    if !host_ok {
        return ApiError::forbidden("host not allowed").into_response();
    }
    // Browsers always send Origin on cross-origin requests; only the desktop
    // app's origins are accepted.  Non-browser clients send none.
    let origin = match req.headers().get(header::ORIGIN) {
        None => None,
        Some(o) => match o.to_str() {
            Ok(s) if state.origin_allowed(s) => Some(o.clone()),
            // The phone approval page posts its own forms from the owner's tunnel address.
            Ok(s)
                if crate::phone_approval::is_page_route(req.method(), req.uri().path())
                    && crate::phone_approval::origin_is_address(&state, s) =>
            {
                None
            }
            _ => return ApiError::forbidden("origin not allowed").into_response(),
        },
    };
    if req.method() == Method::OPTIONS && origin.is_some() {
        return with_cors(StatusCode::NO_CONTENT.into_response(), origin, true);
    }
    // `GET /v1/health`, and the webhooks, which carry an HMAC of the body
    // instead of the bearer token (the route verifies it).
    let public = (req.method() == Method::GET && req.uri().path() == "/v1/health")
        || is_webhook_route(&req)
        || is_incoming_webhook(&req)
        || crate::phone_approval::is_page_route(req.method(), req.uri().path());
    if !public {
        let presented = match bearer(req.headers()) {
            Some(t) => Some(t),
            // A browser `EventSource` cannot set headers: the events route (and
            // only that one) also takes `?token=`.  Host / Origin were already
            // checked above; an `Authorization` header, when present, wins.
            None if is_events_route(&req) => query_token(req.uri().query()),
            None => None,
        };
        let scoped = presented.filter(|t| crate::mcp_server::looks_scoped(t));
        if let Some(token) = scoped {
            let Some(principal) = crate::mcp_server::authenticate(&state, token) else {
                return with_cors(ApiError::unauthorized().into_response(), origin, false);
            };
            if !crate::mcp_server::scoped_path_allowed(req.method(), req.uri().path()) {
                return with_cors(
                    ApiError::forbidden("scoped MCP token does not allow this endpoint")
                        .into_response(),
                    origin,
                    false,
                );
            }
            req.extensions_mut().insert(principal);
        } else if !presented.is_some_and(|t| ct_eq(t.as_bytes(), state.token().as_bytes())) {
            return with_cors(ApiError::unauthorized().into_response(), origin, false);
        }
    }
    if crate::live_view::reject_query_credentials(&req) {
        return ApiError::bad_request("URL credentials are forbidden").into_response();
    }
    // A bearer alone (CLI engines, bot children, scripts) is low-privilege for
    // approval/control events; the owner key makes the local app the manager.
    let decisions = state.owner_ok(req.headers());
    req.extensions_mut().insert(crate::live_view::Actor {
        decisions,
        ..crate::live_view::Actor::local(&state)
    });
    with_cors(next.run(req).await, origin, false)
}

fn is_webhook_route(req: &Request) -> bool {
    req.method() == Method::POST && req.uri().path().starts_with("/v1/webhooks/")
}

/// `POST /v1/incoming-webhooks/{id}` only. Management lives under `/v1/bots/…`.
fn is_incoming_webhook(req: &Request) -> bool {
    if req.method() != Method::POST {
        return false;
    }
    let path = req.uri().path().trim_end_matches('/');
    let Some(id) = path.strip_prefix("/v1/incoming-webhooks/") else {
        return false;
    };
    !id.is_empty() && !id.contains('/')
}

fn is_events_route(req: &Request) -> bool {
    req.method() == Method::GET && req.uri().path() == "/v1/events"
}

/// The `token` query parameter (raw: tokens are hex, nothing to decode).
fn query_token(query: Option<&str>) -> Option<&str> {
    query?
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .filter(|t| !t.is_empty())
}

fn with_cors(mut resp: Response, origin: Option<HeaderValue>, preflight: bool) -> Response {
    let Some(origin) = origin else { return resp };
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    if preflight {
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(
                "authorization, content-type, last-event-id, x-praxi-owner-key, x-praxi-message-source",
            ),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_parsing() {
        for ok in [
            "localhost",
            "localhost:8080",
            "LOCALHOST:1",
            "127.0.0.1",
            "127.0.0.1:47821",
            "[::1]",
            "[::1]:9",
        ] {
            assert!(is_loopback_host(ok), "{ok}");
        }
        for bad in [
            "",
            "evil.com",
            "evil.com:80",
            "localhost.evil.com",
            "127.0.0.1.evil.com",
            "evil.localhost",
            "localhost:",
            "localhost:abc",
            "[::1]x",
            "0.0.0.0",
            "::1",
            "192.168.1.5:80",
        ] {
            assert!(!is_loopback_host(bad), "{bad}");
        }
    }

    #[test]
    fn token_is_created_once_and_reread() {
        let d = tempfile::tempdir().unwrap();
        let a = load_or_create_token(d.path()).unwrap();
        assert!(valid_token(&a.token));
        let b = load_or_create_token(d.path()).unwrap();
        assert_eq!(a.token, b.token);
        assert_eq!(read_token(d.path()).unwrap(), a.token);
        std::fs::write(token_path(d.path()), "short").unwrap();
        assert!(read_token(d.path()).is_err());
        assert_ne!(load_or_create_token(d.path()).unwrap().token, a.token);
    }

    #[cfg(unix)]
    #[test]
    fn loose_token_file_is_repaired_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let a = load_or_create_token(d.path()).unwrap();
        let p = token_path(d.path());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let b = load_or_create_token(d.path()).unwrap();
        assert_eq!(a.token, b.token);
        assert!(b.restricted);
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn hard_linked_token_and_writable_data_dir_are_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        load_or_create_token(d.path()).unwrap();
        let link = d.path().join("other-name");
        std::fs::hard_link(token_path(d.path()), &link).unwrap();
        assert!(load_or_create_token(d.path()).is_err(), "nlink > 1");
        std::fs::remove_file(&link).unwrap();
        assert!(load_or_create_token(d.path()).is_ok());
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            load_or_create_token(d.path()).is_err(),
            "world-writable dir"
        );
    }

    #[cfg(unix)]
    #[test]
    fn token_symlink_is_rejected() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("elsewhere");
        std::fs::write(&target, "a".repeat(64)).unwrap();
        std::os::unix::fs::symlink(&target, token_path(d.path())).unwrap();
        assert!(load_or_create_token(d.path()).is_err());
    }

    /// An existing token file with a wider ACL is tightened (SEC-14).
    #[cfg(windows)]
    #[test]
    fn existing_token_file_acl_is_restricted() {
        let d = tempfile::tempdir().unwrap();
        let p = token_path(d.path());
        std::fs::write(&p, "ab".repeat(32)).unwrap();
        let st = std::process::Command::new(system_command("icacls.exe").unwrap())
            .arg(&p)
            .args(["/grant", "*S-1-1-0:(R)"])
            .output()
            .unwrap();
        assert!(st.status.success());
        let info = load_or_create_token(d.path()).unwrap();
        assert_eq!(info.token, "ab".repeat(32));
        assert!(info.restricted, "restriction must succeed and be reported");
        let acl = std::process::Command::new(system_command("icacls.exe").unwrap())
            .arg(&p)
            .output()
            .unwrap();
        let acl = String::from_utf8_lossy(&acl.stdout).to_lowercase();
        assert!(!acl.contains("everyone"), "{acl}");
    }

    #[test]
    fn query_token_parsing() {
        assert_eq!(query_token(Some("token=abc")), Some("abc"));
        assert_eq!(query_token(Some("run_id=1&token=abc&x=2")), Some("abc"));
        assert_eq!(query_token(Some("token=")), None);
        assert_eq!(query_token(Some("mytoken=abc")), None);
        assert_eq!(query_token(None), None);
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_open_flag_bits_are_rejected_instead_of_dropped() {
        assert_eq!(
            checked_open_flags(u32::MAX).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        let flags = rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC;
        assert_eq!(
            u32::try_from(checked_open_flags(flags.bits()).unwrap()).unwrap(),
            flags.bits()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_checked_owner_key_reader_accepts_only_a_private_regular_file() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        std::fs::set_permissions(data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = data.join(OWNER_KEY_FILE_NAME);
        let key = "ab".repeat(32);
        assert_eq!(
            read_owner_key_checked(data).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        std::fs::write(&path, format!("{key}\n")).unwrap();
        // readable by the group or others: refused, and NOT silently repaired
        for mode in [0o640, 0o604, 0o644] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                read_owner_key_checked(data).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied,
                "{mode:o}"
            );
            let after = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(after, mode, "reading must not change the file");
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_owner_key_checked(data).unwrap(), key);
        // a malformed key
        std::fs::write(&path, "short").unwrap();
        assert_eq!(
            read_owner_key_checked(data).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        // a symlink is never followed
        let target = data.join("elsewhere");
        std::fs::write(&target, &key).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert!(read_owner_key_checked(data).is_err());
        // a data directory the group or others can write could have the file swapped
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, &key).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        for mode in [0o770, 0o720, 0o702, 0o707, 0o775, 0o777] {
            std::fs::set_permissions(data, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                read_owner_key_checked(data).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied,
                "data dir {mode:o}"
            );
        }
        // group may read and traverse the directory, just not write it
        for mode in [0o700, 0o750, 0o755] {
            std::fs::set_permissions(data, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                read_owner_key_checked(data).unwrap(),
                key,
                "data dir {mode:o}"
            );
        }
    }

    const ME: &str = "S-1-5-21-111-222-333-1001";

    #[test]
    fn a_dacl_naming_only_the_current_user_is_private() {
        let ok = |sddl: &str| acl_is_private(&format!("owner-key\n{sddl}\n"), ME);
        assert!(ok(&format!("D:PAI(A;;FA;;;{ME})")));
        assert!(ok(&format!("D:P(A;;FRFW;;;{})", ME.to_lowercase())));
        assert!(ok(&format!("D:PAI(A;;FA;;;{ME})(A;;FR;;;{ME})")));
    }

    #[test]
    fn a_dacl_naming_anyone_else_or_nothing_is_refused() {
        let bad = |sddl: &str| !acl_is_private(&format!("owner-key\n{sddl}\n"), ME);
        // Everyone, Users, Authenticated Users, SYSTEM, Administrators, another user
        for other in [
            "WD",
            "S-1-1-0",
            "BU",
            "AU",
            "SY",
            "BA",
            "S-1-5-21-111-222-333-1002",
        ] {
            assert!(
                bad(&format!("D:PAI(A;;FA;;;{ME})(A;;FR;;;{other})")),
                "{other}"
            );
            assert!(bad(&format!("D:PAI(A;;FR;;;{other})")), "{other}");
        }
        // no entries, no DACL, a conditional or truncated entry
        assert!(bad("D:PAI"));
        assert!(bad("S:AI"));
        assert!(!acl_is_private("", ME));
        assert!(bad(&format!("D:PAI(XA;;FA;;;{ME};(@User.x==1))")));
        assert!(bad(&format!("D:PAI(A;;FA;;;{ME}")));
        assert!(bad(&format!("D:PAI(A;;FA;;;{ME})junk")));
        // a prefix of the user's SID is not the user
        assert!(bad("D:PAI(A;;FA;;;S-1-5-21-111-222-333-100)"));
    }

    #[test]
    fn icacls_save_output_decodes_from_utf16_and_utf8() {
        let text = "owner-key\r\nD:PAI(A;;FA;;;SY)\r\n";
        let mut utf16 = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_icacls_save(&utf16), text);
        assert_eq!(decode_icacls_save(text.as_bytes()), text);
    }

    /// A file the daemon would create (current user only) passes; one widened to Everyone is
    /// refused without being repaired.
    #[cfg(windows)]
    #[test]
    fn the_checked_owner_key_reader_checks_the_windows_acl() {
        let d = tempfile::tempdir().unwrap();
        let key = "ab".repeat(32);
        let path = d.path().join(OWNER_KEY_FILE_NAME);
        write_private(&path, &key).unwrap();
        assert_eq!(read_owner_key_checked(d.path()).unwrap(), key);
        let st = std::process::Command::new(system_command("icacls.exe").unwrap())
            .arg(&path)
            .args(["/grant", "*S-1-1-0:(R)"])
            .output()
            .unwrap();
        assert!(st.status.success());
        assert_eq!(
            read_owner_key_checked(d.path()).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(windows)]
    #[test]
    fn acl_utilities_resolve_to_absolute_system_paths() {
        for executable in ["whoami.exe", "icacls.exe"] {
            let path = system_command(executable).unwrap();
            assert!(path.is_absolute());
            assert_eq!(path.file_name().unwrap(), executable);
            assert_eq!(path.parent().unwrap().file_name().unwrap(), "System32");
        }
    }
}
