//! `bot chats list|export|import`: read, archive and load chat transcripts.

use std::io::{Read, Write};
use std::path::PathBuf;

use clap::Subcommand;
use reqwest::Method;

use crate::Result;
use crate::client::{Client, exit, fail, printable};

/// The daemon's import body limit; refuse a larger file before reading it.
const MAX_IMPORT_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// `bot chats` subcommands.
#[derive(Subcommand)]
pub(crate) enum ChatsCmd {
    /// List chats.
    List {
        /// Only show chats of this bot.
        #[arg(long)]
        bot: Option<String>,
    },
    /// Export one chat as Markdown or JSON (owner only).
    Export {
        /// Chat id.
        chat_id: String,
        /// Output format: `md` (default) or `json`; global `--json` forces JSON.
        #[arg(long, value_parser = ["md", "json"])]
        format: Option<String>,
        /// Write to this file instead of stdout.
        #[arg(long, short = 'o', value_name = "FILE")]
        output: Option<PathBuf>,
        /// Replace an existing file. Files are refused by default, and a
        /// symlink is never followed.
        #[arg(long)]
        force: bool,
    },
    /// Import a JSON export as a new chat (owner only).
    Import {
        /// JSON export file.
        file: PathBuf,
        /// Bot that will own the new chat.
        #[arg(long)]
        bot: String,
    },
}

pub(crate) async fn run(
    c: &Client,
    action: &ChatsCmd,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    match action {
        ChatsCmd::List { bot } => list(c, bot.as_deref(), json, out).await,
        ChatsCmd::Export {
            chat_id,
            format,
            output,
            force,
        } => {
            export(
                c,
                chat_id,
                format.as_deref(),
                output.as_deref(),
                *force,
                json,
                out,
            )
            .await
        }
        ChatsCmd::Import { file, bot } => import(c, file, bot, json, out).await,
    }
}

async fn list(c: &Client, bot: Option<&str>, json: bool, out: &mut dyn Write) -> Result<()> {
    let bot = match bot {
        None => None,
        Some(wanted) => Some(crate::bot_ref::resolve_bot(c, wanted).await?),
    };
    let mut chats = c.request(Method::GET, "/v1/chats", None).await?;
    if let Some(bot) = &bot
        && let Some(items) = chats.as_array_mut()
    {
        items.retain(|chat| chat["bot_id"].as_str() == Some(bot.as_str()));
    }
    if json {
        writeln!(out, "{}", serde_json::to_string(&chats)?)?;
        return Ok(());
    }
    let chats = chats.as_array().cloned().unwrap_or_default();
    if chats.is_empty() {
        writeln!(out, "(no chats)")?;
        return Ok(());
    }
    for chat in chats {
        let title = printable(chat["title"].as_str().unwrap_or("?"));
        let flags = match (chat["pinned"].as_bool(), chat["archived"].as_bool()) {
            (Some(true), _) => " [pinned]",
            (_, Some(true)) => " [archived]",
            _ => "",
        };
        writeln!(
            out,
            "{}  bot={}  {title}{flags}",
            chat["id"].as_str().unwrap_or("?"),
            chat["bot_id"].as_str().unwrap_or("?"),
        )?;
    }
    Ok(())
}

async fn export(
    c: &Client,
    chat_id: &str,
    format: Option<&str>,
    output: Option<&std::path::Path>,
    force: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let chat_id = uuid::Uuid::parse_str(chat_id)
        .map_err(|_| fail(exit::REJECTED, "chat id must be a UUID"))?;
    let format = if json { "json" } else { format.unwrap_or("md") };
    let api_format = if format == "json" { "json" } else { "markdown" };
    let path = format!("/v1/chats/{chat_id}/export?format={api_format}");
    let bytes = c.request_bytes(Method::GET, &path).await?;
    if let Some(output) = output {
        write_export(output, &bytes, force)?;
        if json {
            writeln!(
                out,
                "{}",
                serde_json::json!({"file": output.display().to_string(), "bytes": bytes.len()})
            )?;
        } else {
            writeln!(out, "wrote {} ({} bytes)", output.display(), bytes.len())?;
        }
    } else {
        out.write_all(&bytes)?;
    }
    Ok(())
}

async fn import(
    c: &Client,
    file: &std::path::Path,
    bot: &str,
    json: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let data = read_import_file(file)?;
    let doc: serde_json::Value = serde_json::from_slice(&data).map_err(|_| {
        fail(
            exit::REJECTED,
            format!("{} is not a valid JSON chat export", file.display()),
        )
    })?;
    let bot = crate::bot_ref::resolve_bot(c, bot).await?;
    let report = c
        .request(
            Method::POST,
            &format!("/v1/chats/import?bot_id={bot}"),
            Some(doc),
        )
        .await?;
    if json {
        writeln!(out, "{}", serde_json::to_string(&report)?)?;
    } else {
        writeln!(
            out,
            "imported chat {}: {} message(s); {} step(s) and {} approval(s) not imported",
            report["chat_id"].as_str().unwrap_or("?"),
            report["messages"].as_u64().unwrap_or(0),
            report["steps_ignored"].as_u64().unwrap_or(0),
            report["approvals_ignored"].as_u64().unwrap_or(0),
        )?;
    }
    Ok(())
}

/// Read a regular import file without following a symlink. On Unix the
/// `O_NOFOLLOW` open closes the check/open race; the opened handle is also
/// checked and read with a hard byte cap.
fn read_import_file(path: &std::path::Path) -> Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::NotFound {
            exit::NOT_FOUND
        } else {
            exit::GENERIC
        };
        fail(code, format!("cannot read {}: {error}", path.display()))
    })?;
    if meta.file_type().is_symlink() {
        return Err(fail(
            exit::REJECTED,
            format!(
                "refusing to import through symlink {}; pass the regular file",
                path.display()
            ),
        ));
    }
    if !meta.is_file() {
        return Err(fail(
            exit::REJECTED,
            format!("{} is not a regular file", path.display()),
        ));
    }
    if meta.len() > MAX_IMPORT_FILE_BYTES {
        return Err(too_large(path));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|error| {
        fail(
            exit::GENERIC,
            format!("cannot read {}: {error}", path.display()),
        )
    })?;
    let opened = file.metadata().map_err(|error| {
        fail(
            exit::GENERIC,
            format!("cannot inspect {}: {error}", path.display()),
        )
    })?;
    if !opened.is_file() {
        return Err(fail(
            exit::REJECTED,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut data = Vec::new();
    file.take(MAX_IMPORT_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|error| {
            fail(
                exit::GENERIC,
                format!("cannot read {}: {error}", path.display()),
            )
        })?;
    if data.len() as u64 > MAX_IMPORT_FILE_BYTES {
        return Err(too_large(path));
    }
    Ok(data)
}

fn too_large(path: &std::path::Path) -> Box<dyn std::error::Error> {
    fail(
        exit::REJECTED,
        format!(
            "{} is larger than the {} MiB import limit",
            path.display(),
            MAX_IMPORT_FILE_BYTES / (1024 * 1024)
        ),
    )
}

/// Create a private export file. `create_new` refuses an existing path and a
/// symlink atomically; with `--force` only a regular file is removed first.
fn write_export(path: &std::path::Path, bytes: &[u8], force: bool) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(fail(
                exit::GENERIC,
                format!(
                    "refusing to write through symlink {}; choose another path",
                    path.display()
                ),
            ));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(fail(
                exit::GENERIC,
                format!("{} is a directory; choose a file path", path.display()),
            ));
        }
        Ok(_) if !force => {
            return Err(fail(
                exit::REJECTED,
                format!(
                    "{} already exists; pass --force to replace it",
                    path.display()
                ),
            ));
        }
        Ok(_) => {
            std::fs::remove_file(path).map_err(|error| {
                fail(
                    exit::GENERIC,
                    format!("cannot replace {}: {error}", path.display()),
                )
            })?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(fail(
                exit::GENERIC,
                format!("cannot inspect {}: {error}", path.display()),
            ));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| {
        fail(
            exit::GENERIC,
            format!("cannot create {}: {error}", path.display()),
        )
    })?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(fail(
            exit::GENERIC,
            format!("cannot write {}: {error}", path.display()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn mock_bots(server: &MockServer, bot: uuid::Uuid) {
        Mock::given(method("GET"))
            .and(path("/v1/bots"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": bot.to_string(),
                    "name": "B",
                }])),
            )
            .mount(server)
            .await;
    }

    fn chat(id: u128, bot: u128, title: &str) -> serde_json::Value {
        serde_json::json!({
            "id": uuid::Uuid::from_u128(id).to_string(),
            "chat_id": uuid::Uuid::from_u128(id).to_string(),
            "bot_id": uuid::Uuid::from_u128(bot).to_string(),
            "title": title,
            "created_at_ms": 1,
            "pinned": false,
            "archived": false,
        })
    }

    #[tokio::test]
    async fn list_filters_by_bot_and_prints_json() {
        let server = MockServer::start().await;
        mock_bots(&server, uuid::Uuid::from_u128(10)).await;
        Mock::given(method("GET"))
            .and(path("/v1/chats"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                chat(1, 10, "first"),
                chat(2, 20, "second"),
            ])))
            .mount(&server)
            .await;
        let client = Client::new(&server.uri(), "tok".into());

        let mut out = Vec::new();
        run(
            &client,
            &ChatsCmd::List {
                bot: Some(uuid::Uuid::from_u128(10).to_string()),
            },
            false,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("first"), "{text}");
        assert!(!text.contains("second"), "{text}");

        let mut out = Vec::new();
        run(&client, &ChatsCmd::List { bot: None }, true, &mut out)
            .await
            .unwrap();
        let listed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn list_filters_by_bot_name() {
        let bot_id = uuid::Uuid::from_u128(10);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/bots"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": bot_id.to_string(),
                    "name": "Atlas",
                }])),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/chats"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                chat(1, 10, "mine"),
                chat(2, 20, "other"),
            ])))
            .mount(&server)
            .await;
        let client = Client::new(&server.uri(), "tok".into());
        let mut out = Vec::new();
        run(
            &client,
            &ChatsCmd::List {
                bot: Some("Atlas".into()),
            },
            false,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("mine"), "{text}");
        assert!(!text.contains("other"), "{text}");
    }

    #[tokio::test]
    async fn export_writes_the_daemon_body_and_carries_the_owner_key() {
        let server = MockServer::start().await;
        let chat_id = uuid::Uuid::from_u128(7);
        Mock::given(method("GET"))
            .and(path(format!("/v1/chats/{chat_id}/export")))
            .and(query_param("format", "markdown"))
            .and(header("x-praxi-owner-key", "owner-key"))
            .respond_with(ResponseTemplate::new(200).set_body_string("# chat\n"))
            .mount(&server)
            .await;
        let client =
            Client::new(&server.uri(), "tok".into()).with_owner_key(Some("owner-key".into()));

        let mut out = Vec::new();
        run(
            &client,
            &ChatsCmd::Export {
                chat_id: chat_id.to_string(),
                format: None,
                output: None,
                force: false,
            },
            false,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(out, b"# chat\n");

        let dir = tempfile::tempdir().unwrap();
        let json_file = dir.path().join("chat.json");
        Mock::given(method("GET"))
            .and(path(format!("/v1/chats/{chat_id}/export")))
            .and(query_param("format", "json"))
            .and(header("x-praxi-owner-key", "owner-key"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{\"format_version\":1}"))
            .mount(&server)
            .await;
        let mut out = Vec::new();
        run(
            &client,
            &ChatsCmd::Export {
                chat_id: chat_id.to_string(),
                format: Some("json".into()),
                output: Some(json_file.clone()),
                force: false,
            },
            false,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(json_file).unwrap(),
            "{\"format_version\":1}"
        );

        // The global `--json` wins over an explicit `--format md`.
        let mut out = Vec::new();
        run(
            &client,
            &ChatsCmd::Export {
                chat_id: chat_id.to_string(),
                format: Some("md".into()),
                output: None,
                force: false,
            },
            true,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(out, b"{\"format_version\":1}");

        let file = dir.path().join("chat.md");
        let mut out = Vec::new();
        run(
            &client,
            &ChatsCmd::Export {
                chat_id: chat_id.to_string(),
                format: None,
                output: Some(file.clone()),
                force: false,
            },
            false,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "# chat\n");
        assert!(String::from_utf8(out).unwrap().contains("wrote"));
    }

    #[tokio::test]
    async fn export_rejects_a_malformed_chat_id() {
        let server = MockServer::start().await;
        let client = Client::new(&server.uri(), "tok".into());
        let error = run(
            &client,
            &ChatsCmd::Export {
                chat_id: "../secrets".into(),
                format: None,
                output: None,
                force: false,
            },
            false,
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::client::ExitError>()
                .map(|error| error.code),
            Some(exit::REJECTED)
        );
    }

    #[tokio::test]
    async fn import_posts_the_file_with_the_owner_key_and_prints_the_report() {
        use wiremock::matchers::body_json;

        let server = MockServer::start().await;
        let bot = uuid::Uuid::from_u128(4);
        mock_bots(&server, bot).await;
        let chat_id = uuid::Uuid::from_u128(5);
        let doc = serde_json::json!({
            "format_version": 1,
            "title": "Imported",
            "messages": [{"role": "user", "content": "hello"}],
            "steps": [],
            "approvals": []
        });
        Mock::given(method("POST"))
            .and(path("/v1/chats/import"))
            .and(query_param("bot_id", bot.to_string()))
            .and(header("x-praxi-owner-key", "owner-key"))
            .and(body_json(doc.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "chat_id": chat_id.to_string(),
                "title": "Imported",
                "messages": 1,
                "steps_ignored": 0,
                "approvals_ignored": 0
            })))
            .mount(&server)
            .await;
        let client =
            Client::new(&server.uri(), "tok".into()).with_owner_key(Some("owner-key".into()));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("chat.json");
        std::fs::write(&file, serde_json::to_vec(&doc).unwrap()).unwrap();

        let mut out = Vec::new();
        run(
            &client,
            &ChatsCmd::Import {
                file,
                bot: bot.to_string(),
            },
            true,
            &mut out,
        )
        .await
        .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(report["chat_id"], chat_id.to_string());
        assert_eq!(report["messages"], 1);
    }

    #[tokio::test]
    async fn import_rejects_malformed_json_and_never_calls_the_daemon() {
        let server = MockServer::start().await;
        let client = Client::new(&server.uri(), "tok".into());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bad.json");
        std::fs::write(&file, b"{not json").unwrap();
        let error = run(
            &client,
            &ChatsCmd::Import {
                file,
                bot: uuid::Uuid::from_u128(4).to_string(),
            },
            false,
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::client::ExitError>()
                .map(|error| error.code),
            Some(exit::REJECTED)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn import_refuses_a_symlink_even_when_it_points_at_json() {
        let server = MockServer::start().await;
        let client = Client::new(&server.uri(), "tok".into());
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("chat.json");
        std::fs::write(&target, b"{\"format_version\":1,\"messages\":[]}").unwrap();
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = run(
            &client,
            &ChatsCmd::Import {
                file: link,
                bot: uuid::Uuid::from_u128(4).to_string(),
            },
            false,
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::client::ExitError>()
                .map(|error| error.code),
            Some(exit::REJECTED)
        );
    }

    #[tokio::test]
    async fn import_rejects_an_oversized_file_before_reading_it() {
        let server = MockServer::start().await;
        let client = Client::new(&server.uri(), "tok".into());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("huge.json");
        std::fs::File::create(&file)
            .unwrap()
            .set_len(MAX_IMPORT_FILE_BYTES + 1)
            .unwrap();
        let error = run(
            &client,
            &ChatsCmd::Import {
                file,
                bot: uuid::Uuid::from_u128(4).to_string(),
            },
            false,
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::client::ExitError>()
                .map(|error| error.code),
            Some(exit::REJECTED)
        );
    }

    #[test]
    fn export_files_are_private_and_never_overwritten_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.md");
        write_export(&path, b"first", false).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let error = write_export(&path, b"second", false).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        write_export(&path, b"second", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
    }

    #[cfg(unix)]
    #[test]
    fn export_refuses_a_symlink_even_with_force() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for force in [false, true] {
            let error = write_export(&link, b"new", force).unwrap_err();
            assert!(error.to_string().contains("symlink"), "{error}");
            assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        }
    }

    #[tokio::test]
    async fn list_sanitizes_control_characters_in_titles_and_keeps_unicode() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/chats"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                chat(1, 10, "\u{1b}[2JProje\tnotları\0"),
                chat(2, 10, "Türkçe başlık — üğışçö"),
            ])))
            .mount(&server)
            .await;
        let client = Client::new(&server.uri(), "tok".into());

        let mut out = Vec::new();
        run(&client, &ChatsCmd::List { bot: None }, false, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        for line in &lines {
            assert!(
                !line.chars().any(char::is_control),
                "control character leaked into output: {line:?}"
            );
        }
        assert!(lines[0].contains("Proje"), "{text}");
        assert!(lines[0].contains("notları"), "{text}");
        assert!(lines[1].contains("Türkçe başlık — üğışçö"), "{text}");
    }
}
