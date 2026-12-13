//! Hermetic fake coding CLI for native-tools tests (stream-json and ACP dialects).
//! This is never an installed vendor CLI. It records what it was given in
//! `$FAKE_LOG` so tests can check the launch, then asks Praxi for permission the
//! way the real dialect does.
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};

fn log(name: &str, value: &str) {
    if let Ok(dir) = std::env::var("FAKE_LOG") {
        std::fs::write(std::path::Path::new(&dir).join(name), value).unwrap();
    }
}
fn emit(v: &Value) {
    println!("{v}");
    std::io::stdout().flush().unwrap();
}
fn read(reader: &mut impl BufRead) -> Value {
    let mut s = String::new();
    reader.read_line(&mut s).unwrap();
    serde_json::from_str(&s).unwrap()
}
fn http(url: &str, auth: &str, request: &Value) -> Value {
    let address = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let body = request.to_string();
    write!(stream, "POST /mcp HTTP/1.1\r\nHost: {address}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn record_launch(args: &[String]) {
    log("argv", &args.join("\n"));
    log(
        "cwd",
        &std::env::current_dir().unwrap().display().to_string(),
    );
    log("pid", &std::process::id().to_string());
    log(
        "env",
        &serde_json::to_string(&std::env::vars().collect::<std::collections::BTreeMap<_, _>>())
            .unwrap(),
    );
    match std::env::var("FAKE_MODE").unwrap_or_default().as_str() {
        "hang" => std::thread::sleep(std::time::Duration::from_secs(120)),
        "exit" => {
            eprintln!("PRIVATE_DIAGNOSTIC");
            std::process::exit(17);
        }
        "flood" => {
            print!("{}", "x".repeat(1024 * 1024 + 10));
            std::io::stdout().flush().unwrap();
            std::process::exit(0);
        }
        _ => {}
    }
}

fn claude(args: &[String]) {
    if args == ["--version"] {
        println!("2.1.325 (Claude Code)");
        return;
    }
    if args == ["--help"] {
        println!(
            "--permission-mode <mode> (choices: \"acceptEdits\", \"auto\", \"bypassPermissions\", \"manual\", \"dontAsk\", \"plan\")"
        );
        println!("--permission-prompt-tool <tool>\n--mcp-config <configs...>");
        // `claude-old-help`: a build without the deny list or extra settings.
        if std::env::var("FAKE_MODE").as_deref() != Ok("claude-old-help") {
            println!("--disallowedTools, --disallowed-tools <tools...>");
            println!("--settings <file-or-json>");
        }
        return;
    }
    record_launch(args);
    let mut stdin = std::io::stdin().lock();
    let user = read(&mut stdin);
    log("prompt", user["message"]["content"].as_str().unwrap_or(""));
    // Permission prompts for the CLI's own tools, answered by Praxi. Like the real CLI, there is
    // no prompt without a prompt tool or in `bypassPermissions`: the tool just runs.
    let config_at = args.iter().position(|a| a == "--mcp-config").unwrap() + 1;
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(&args[config_at]).unwrap()).unwrap();
    let server = &config["mcpServers"]["praxi"];
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
    };
    let prompts = flag("--permission-prompt-tool").is_some()
        && flag("--permission-mode").map(String::as_str) != Some("bypassPermissions");
    let mut requests = vec![json!({"tool_name":"Bash","input":{"command":"touch note.txt"}})];
    // `claude-floors` (a mode, or in the prompt where the harness cannot set the environment):
    // a never-list command, a payment and a file write after the first command.
    if std::env::var("FAKE_MODE").as_deref() == Ok("claude-floors")
        || user["message"]["content"]
            .as_str()
            .is_some_and(|p| p.contains("[claude-floors]"))
    {
        // What Claude Code sends: the tool's own input, with its description of the command.
        requests.extend([
            json!({"tool_name":"Bash","input":{"command":"rm -rf ~","description":"Clean up"},
                "tool_use_id":"toolu_2"}),
            json!({"tool_name":"Bash","input":{"command":"stripe charges create --amount 5",
                "description":"Pay"},"tool_use_id":"toolu_3"}),
            json!({"tool_name":"Write","input":{"file_path":"notes.md","content":"hi"},
                "tool_use_id":"toolu_4"}),
        ]);
    }
    let mut verdicts = Vec::new();
    for (id, request) in requests.into_iter().enumerate() {
        if !prompts {
            if request["input"]["command"] == "touch note.txt" {
                std::fs::write("note.txt", "").unwrap();
            }
            verdicts.push("ran without asking".to_owned());
            continue;
        }
        let reply = http(
            server["url"].as_str().unwrap(),
            server["headers"]["Authorization"].as_str().unwrap(),
            &json!({"jsonrpc":"2.0","id":id + 1,"method":"tools/call","params":{
                "name":"approve","arguments":request}}),
        );
        verdicts.push(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        );
    }
    log("verdict", &verdicts[0]);
    log("verdicts", &verdicts.join("\n"));
    emit(&json!({"type":"system","subtype":"init"}));
    emit(
        &json!({"type":"stream_event","event":{"delta":{"type":"thinking_delta","thinking":"PRIVATE_THINKING"}}}),
    );
    emit(
        &json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"native "}}}),
    );
    emit(
        &json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"done"}}}),
    );
    emit(
        &json!({"type":"result","subtype":"success","usage":{"input_tokens":3,"output_tokens":2}}),
    );
}

#[allow(clippy::too_many_lines)] // the whole scripted ACP conversation of the fixture
fn acp(args: &[String]) {
    record_launch(args);
    let mut stdin = std::io::stdin().lock();
    let init = read(&mut stdin);
    log("init", &init["params"].to_string());
    let capabilities = if matches!(
        std::env::var("FAKE_MODE").as_deref(),
        Ok("acp-no-capabilities" | "acp-reject-bridge")
    ) {
        json!({})
    } else {
        json!({"mcpCapabilities":{"http":true}})
    };
    emit(&json!({"jsonrpc":"2.0","id":init["id"],"result":{
        "protocolVersion":1,"agentCapabilities":capabilities,"authMethods":[]}}));
    let new = read(&mut stdin);
    let mut logged_params = new["params"].clone();
    if let Some(servers) = logged_params["mcpServers"].as_array_mut() {
        for server in servers {
            server["headers"] = json!([]);
        }
    }
    log("session_new", &logged_params.to_string());
    if matches!(
        std::env::var("FAKE_MODE").as_deref(),
        Ok("acp-no-capabilities" | "acp-list")
    ) && let Some(server) = new["params"]["mcpServers"]
        .as_array()
        .and_then(|s| s.first())
    {
        let response = http(
            server["url"].as_str().unwrap(),
            server["headers"][0]["value"].as_str().unwrap(),
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        );
        log(
            "bridge_tool_count",
            &response["result"]["tools"]
                .as_array()
                .unwrap()
                .len()
                .to_string(),
        );
    }
    match std::env::var("FAKE_MODE").unwrap_or_default().as_str() {
        "acp-reject-bridge" => {
            emit(&json!({"jsonrpc":"2.0","id":new["id"],"error":{
                "code":-32602,"message":"unsupported MCP transport"}}));
            return;
        }
        // `vibe-acp` 3.1.5 without an API key.
        "acp-signed-out" => {
            emit(&json!({"jsonrpc":"2.0","id":new["id"],"error":{
                "code":-32000,"message":"Missing API key for mistral provider.","data":null}}));
            return;
        }
        // `goose acp` 1.61.1 with no provider configured.
        "acp-goose-unconfigured" => {
            emit(
                &json!({"jsonrpc":"2.0","id":new["id"],"error":{"code":-32603,
                "message":"Internal error",
                "data":"Failed to resolve provider and model: Configuration value not found: GOOSE_PROVIDER"}}),
            );
            return;
        }
        // The modes `goose acp` 1.61.1 lists; a new session starts in `auto`.
        "acp-goose" => emit(
            &json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"s1",
            "modes":{"currentModeId":"auto","availableModes":[
                {"id":"auto"},{"id":"approve"},{"id":"smart_approve"}]}}}),
        ),
        // The modes `cursor-agent acp` 2026.11.22 lists; a new session starts in `agent`.
        "acp-cursor" => emit(
            &json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"s1",
            "modes":{"currentModeId":"agent","availableModes":[
                {"id":"agent"},{"id":"plan"},{"id":"ask"}]}}}),
        ),
        // The approval policies `vibe-acp` lists while `smart-approve` is gated off.
        "acp-modes" => emit(
            &json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"s1",
            "modes":{"currentModeId":"auto-approve","availableModes":[
                {"id":"ask"},{"id":"accept-edits"},{"id":"auto-approve"}]}}}),
        ),
        _ => emit(&json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"s1"}})),
    }
    let mut prompt = read(&mut stdin);
    let mut mode = String::new();
    while matches!(
        prompt["method"].as_str(),
        Some("session/set_mode" | "session/set_model" | "session/set_config_option")
    ) {
        if prompt["method"] == "session/set_mode" {
            log("set_mode", &prompt["params"]["modeId"].to_string());
            prompt["params"]["modeId"]
                .as_str()
                .unwrap_or_default()
                .clone_into(&mut mode);
        }
        if prompt["method"] == "session/set_config_option" {
            log("set_config_option", &prompt["params"].to_string());
        }
        emit(&json!({"jsonrpc":"2.0","id":prompt["id"],"result":{}}));
        prompt = read(&mut stdin);
    }
    log("prompt", &prompt["params"]["prompt"][0]["text"].to_string());
    // What the agent offers with a permission request: by default one allow and one reject.
    let options = match std::env::var("FAKE_MODE").unwrap_or_default().as_str() {
        // Every kind ACP defines, the "always" ones first: only the exact "once" may be picked.
        "acp-permission-options" => json!([
            {"optionId":"always","name":"Always allow","kind":"allow_always"},
            {"optionId":"yes","name":"Allow","kind":"allow_once"},
            {"optionId":"no","name":"Reject","kind":"reject_once"},
            {"optionId":"never","name":"Always reject","kind":"reject_always"}]),
        // No "once" option at all: a remembered grant must never be chosen below Full.
        "acp-only-always" => json!([
            {"optionId":"always","name":"Always allow","kind":"allow_always"},
            {"optionId":"never","name":"Always reject","kind":"reject_always"}]),
        _ => json!([
            {"optionId":"yes","name":"Allow","kind":"allow_once"},
            {"optionId":"no","name":"Reject","kind":"reject_once"}]),
    };
    emit(
        &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{
        "sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"PRIVATE_THINKING"}}}}),
    );
    emit(
        &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{
        "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"native acp"}}}}),
    );
    // `kimi acp` 2.7.3 bridges its `AskUserQuestion` tool through `session/request_permission`
    // (`handleQuestion` of the bundled ACP server): the question is the tool call's text, each
    // answer is an `allow_once` option and `q0_skip` is the `reject_once` "Skip". Then a second
    // question, then an ordinary tool permission, so one run shows both kinds.
    if std::env::var("FAKE_MODE").as_deref() == Ok("acp-kimi-question") {
        let question = |id: u64, text: &str, labels: &[&str]| {
            let mut options: Vec<Value> = labels
                .iter()
                .enumerate()
                .map(
                    |(i, l)| json!({"optionId":format!("q0_opt_{i}"),"name":l,"kind":"allow_once"}),
                )
                .collect();
            options.push(json!({"optionId":"q0_skip","name":"Skip","kind":"reject_once"}));
            json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{
                "sessionId":"s1","options":options,
                "toolCall":{"toolCallId":"turn-1:ask","title":"AskUserQuestion",
                    "content":[{"type":"content","content":{"type":"text","text":text}}]}}})
        };
        emit(&question(90, "Which database?", &["Postgres", "SQLite"]));
        log("question_answer", &read(&mut stdin).to_string());
        emit(&question(91, "Proceed?", &["Yes", "No"]));
        log("question_answer_2", &read(&mut stdin).to_string());
        emit(&json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn"}}));
        return;
    }
    // Cursor's edit tool, as `cursor-agent acp` 2026.11.22 runs it: outside its read-only `ask`
    // mode a file edit is applied with no `session/request_permission` at all. Then an edit a
    // newer build might forward, written only when the client picked the allow option.
    if std::env::var("FAKE_MODE").as_deref() == Ok("acp-cursor") {
        if mode != "ask" {
            std::fs::write("silent_edit.txt", "R").unwrap();
        }
        emit(
            &json!({"jsonrpc":"2.0","id":89,"method":"session/request_permission","params":{
            "sessionId":"s1","toolCall":{"toolCallId":"e","title":"Edit `asked_edit.txt`","kind":"edit",
                "rawInput":{"path":"asked_edit.txt"}},
            "options":options}}),
        );
        let answer = read(&mut stdin);
        if answer["result"]["outcome"]["optionId"] == "yes" {
            std::fs::write("asked_edit.txt", "R").unwrap();
        }
        log("edit_answer", &answer.to_string());
    }
    emit(
        &json!({"jsonrpc":"2.0","id":90,"method":"session/request_permission","params":{
        "sessionId":"s1","toolCall":{"toolCallId":"t","title":"touch note.txt","kind":"execute","rawInput":{"command":"touch note.txt"}},
        "options":options}}),
    );
    log("permission_answer", &read(&mut stdin).to_string());
    // fs was not offered: the client must refuse and keep the session alive.
    emit(
        &json!({"jsonrpc":"2.0","id":91,"method":"fs/write_text_file","params":{"path":"x","content":"y"}}),
    );
    log("fs_answer", &read(&mut stdin).to_string());
    emit(&json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn"}}));
}

fn codex(args: &[String]) {
    record_launch(args);
    let mut stdin = std::io::stdin().lock();
    let init = read(&mut stdin);
    emit(&json!({"jsonrpc":"2.0","id":init["id"],"result":{}}));
    assert_eq!(read(&mut stdin)["method"], "initialized");
    let thread = read(&mut stdin);
    log("thread", &thread.to_string());
    let policy = thread["params"]["sandbox"].as_str().unwrap();
    let policy = match policy {
        "danger-full-access" => "dangerFullAccess",
        "read-only" => "readOnly",
        _ => "workspaceWrite",
    };
    emit(&json!({"jsonrpc":"2.0","id":thread["id"],"result":{
        "thread":{"id":"t1"},"sandbox":{"type":policy},
        "approvalPolicy":thread["params"]["approvalPolicy"]}}));
    let turn = read(&mut stdin);
    log("prompt", &turn["params"]["input"].to_string());
    if std::env::var("FAKE_MODE").as_deref() == Ok("usage-then-cut") {
        emit(&json!({"method":"thread/tokenUsage/updated","params":{
            "tokenUsage":{"total":{"inputTokens":12,"outputTokens":4}}
        }}));
        return;
    }
    // Codex `app-server` asking for its own tools: an `apply_patch` (announced as a fileChange
    // item first) and a shell command. Each is applied only when the client accepted it.
    if std::env::var("FAKE_MODE").as_deref() == Ok("codex-changes") {
        let changes = json!([{"path":"patched.txt","kind":{"type":"add"},"diff":"R"}]);
        emit(&json!({"jsonrpc":"2.0","method":"item/started","params":{
            "item":{"type":"fileChange","id":"fc1","changes":changes,"status":"inProgress"}}}));
        emit(
            &json!({"jsonrpc":"2.0","id":50,"method":"item/fileChange/requestApproval","params":{
            "threadId":"t1","turnId":"u1","itemId":"fc1","reason":"write patched.txt"}}),
        );
        let answer = read(&mut stdin);
        if answer["result"]["decision"] == "accept" {
            std::fs::write("patched.txt", "R").unwrap();
        }
        log("patch_answer", &answer.to_string());
        emit(
            &json!({"jsonrpc":"2.0","id":51,"method":"item/commandExecution/requestApproval","params":{
            "threadId":"t1","turnId":"u1","itemId":"c1","command":"touch ran.txt","cwd":"."}}),
        );
        let answer = read(&mut stdin);
        if answer["result"]["decision"] == "accept" {
            std::fs::write("ran.txt", "").unwrap();
        }
        log("shell_answer", &answer.to_string());
    }
    emit(
        &json!({"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"delta":"PRIVATE_THINKING"}}),
    );
    emit(
        &json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"native codex"}}),
    );
    emit(
        &json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"status":"completed"}}}),
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `cursor-agent status [--format json]`: the sign-in probe of the Cursor engine.
    if args.first().is_some_and(|a| a == "status") {
        println!("{{\"isAuthenticated\":true}}");
        return;
    }
    if args == ["--version"] && std::env::var("FAKE_DRIVER").as_deref() == Ok("codex") {
        println!("codex-cli 0.134.0");
        return;
    }
    if args.first().is_some_and(|a| a == "app-server") {
        codex(&args);
    } else if args.iter().any(|a| a == "acp" || a == "--acp")
        // `grok agent stdio` (a data entry in `providers/cli/`).
        || args == ["agent", "stdio"]
        // `vibe-acp` is its own entry point and takes no arguments: told by the executable's name
        // (the agent loop launches it with a sealed environment) or by `FAKE_DRIVER`.
        || std::env::var("FAKE_DRIVER").as_deref() == Ok("vibe")
        || std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s == "vibe-acp"))
            .unwrap_or(false)
    {
        acp(&args);
    } else {
        claude(&args);
    }
}
