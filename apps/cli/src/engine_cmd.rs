//! `bot bots engine <bot> --mode native|governed`: who runs a bot's file and shell actions.
//!
//! The same switch the desktop's engine settings offer, for a terminal. It is owner-only on the
//! daemon (`PUT /v1/bots/{id}/engine`): the client attaches the owner key when it legitimately
//! holds one (see `client::load_owner_key`). Native mode hands files and shell to the coding CLI,
//! so it needs the owner's explicit `--yes` after the risk has been shown, the way the desktop
//! asks for its consent checkboxes.

use std::fmt::Write as _;
use std::io::Write;

use reqwest::Method;
use serde_json::{Value, json};

use crate::Result;
use crate::client::{Client, exit, fail, printable};
use crate::email_cmd::resolve_bot;

/// Which engine runs the bot's files and shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// The CLI runs file and shell actions itself, in the workspace folder.
    Native,
    /// Praxi runs them with its own tools and asks per action (the default).
    Governed,
}

/// Arguments of `bot bots engine`.
#[derive(Clone, Copy)]
pub struct EngineArgs<'a> {
    /// Bot name or id.
    pub bot: &'a str,
    /// Requested mode.
    pub mode: Mode,
    /// Approval level for native mode (`ask`, `accept_edits`, `auto`, `full`).
    pub level: &'a str,
    /// Workspace folder for native mode (empty: the daemon uses the bot's own folder).
    pub workspace: Option<&'a str>,
    /// The owner confirms what the risk text says.
    pub yes: bool,
}

/// Approval levels the daemon knows, as the engine route spells them.
pub const LEVELS: [&str; 4] = ["ask", "accept_edits", "auto", "full"];

/// What each level lets the CLI do (the desktop's wording).
fn level_text(level: &str) -> &'static str {
    match level {
        "accept_edits" => {
            "File edits in the workspace go through; commands and everything else still ask."
        }
        "auto" => {
            "The CLI's own automatic reviewer decides what is safe. Only where the CLI has one."
        }
        "full" => "No approval prompts. The CLI can change files and run commands without asking.",
        _ => "The CLI asks before it changes anything. Each question appears as an approval card.",
    }
}

/// The CLI's display name from a bot's executor model (`cli:codex/default` -> `Codex`).
fn cli_name(executor: &str) -> Option<String> {
    let id = executor.strip_prefix("cli:")?.split('/').next()?;
    Some(
        cli_provider::Driver::from_id(id)
            .map_or_else(|| id.to_owned(), |d| d.display_name().to_owned()),
    )
}

/// The risk the owner accepts with `--yes` (what the desktop shows next to its checkboxes).
fn consent_text(cli: &str, level: &str, workspace: Option<&str>) -> String {
    let folder = workspace.map_or_else(
        || "the folder Praxi makes for this bot".to_owned(),
        printable,
    );
    let mut text = format!(
        "{cli} will run file and shell actions on this computer, in this folder: {folder}\n\
         Praxi does not see or control those actions. Praxi's own tools (browser, apps, secrets, memory) keep Praxi's approvals.\n\
         Approval level \"{level}\": {}",
        level_text(level)
    );
    if level == "full" {
        let _ = write!(
            text,
            "\nFull access means {cli} will not ask before changing files or running commands."
        );
    }
    text
}

/// `word` as one shell word: unchanged when it is plain, else in single quotes.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-:\\~".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", printable(word).replace('\'', "'\\''"))
    }
}

/// The command that repeats this one with the confirmation.
fn confirm_command(args: &EngineArgs<'_>) -> String {
    let mut cmd = format!("bot bots engine {} --mode native", shell_word(args.bot));
    if args.level != "ask" {
        let _ = write!(cmd, " --level {}", args.level);
    }
    if let Some(w) = args.workspace {
        let _ = write!(cmd, " --workspace {}", shell_word(w));
    }
    cmd.push_str(" --yes");
    cmd
}

/// `bot bots engine <bot> --mode native|governed`.
///
/// # Errors
/// Unknown bot (exit 5), a bot without a coding CLI model, missing `--yes` for native mode
/// (exit 6), a missing owner key (exit 4), or the daemon's refusal.
pub async fn run(
    c: &Client,
    args: &EngineArgs<'_>,
    json_out: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let id = resolve_bot(c, args.bot).await?;
    let bot = c
        .request(Method::GET, &format!("/v1/bots/{id}"), None)
        .await?;
    let name = printable(bot["name"].as_str().unwrap_or(args.bot));
    let body = match args.mode {
        Mode::Governed => json!({"mode": "praxi_governed"}),
        Mode::Native => {
            let executor = bot["config"]["models"]["executor"]
                .as_str()
                .unwrap_or_default();
            let Some(cli) = cli_name(executor) else {
                return Err(fail(
                    exit::REJECTED,
                    format!(
                        "bot {name} does not use a coding CLI model ({}), so there are no CLI tools to switch on; give it a `cli:<engine>` model first (see `bot cli status`)",
                        if executor.is_empty() {
                            "none"
                        } else {
                            executor
                        }
                    ),
                ));
            };
            let risk = consent_text(&cli, args.level, args.workspace);
            if !args.yes {
                return Err(fail(
                    exit::REJECTED,
                    format!(
                        "native tools need your explicit confirmation.\n{risk}\nIf you accept this, run: {}",
                        confirm_command(args)
                    ),
                ));
            }
            if !json_out {
                writeln!(out, "{risk}")?;
            }
            let mut body = json!({
                "mode": "native_tools",
                "approval_level": args.level,
                "consent_native_tools": true,
                "consent_full_access": args.level == "full",
            });
            if let Some(w) = args.workspace {
                body["workspace"] = Value::String(w.to_owned());
            }
            body
        }
    };
    let updated = c
        .request(Method::PUT, &format!("/v1/bots/{id}/engine"), Some(body))
        .await?;
    if json_out {
        writeln!(out, "{}", serde_json::to_string(&updated)?)?;
        return Ok(());
    }
    let engine = &updated["config"]["engine"];
    match engine["mode"].as_str() {
        Some("native_tools") => writeln!(
            out,
            "bot {name} ({id}): the coding CLI now runs its own tools (level {}, folder {})",
            engine["approval_level"].as_str().unwrap_or("ask"),
            printable(engine["workspace"].as_str().unwrap_or("-")),
        )?,
        _ => writeln!(
            out,
            "bot {name} ({id}): Praxi runs files and shell with its own tools and asks per action; the CLI's own tools are off"
        )?,
    }
    Ok(())
}

#[cfg(test)]
#[path = "engine_cmd_tests.rs"]
mod tests;
