//! Hermetic fake coding CLI for native-tools tests (stream-json and ACP dialects).
//! This is never an installed vendor CLI. It records what it was given in
//! `$FAKE_LOG` so tests can check the launch, then asks Praxi for permission the
//! way the real dialect does.
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};

/// A `FAKE_*` setting: from the environment (a sealed test PATH passes them), else from
/// `fixture-config.json` next to the executable (the agent loop's allowlisted environment
/// drops them).
fn fake(key: &str) -> Result<String, std::env::VarError> {
    std::env::var(key).or_else(|e| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| std::fs::read(exe.parent()?.join("fixture-config.json")).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|config| config[key].as_str().map(str::to_owned))
            .ok_or(e)
    })
}
fn log(name: &str, value: &str) {
    if let Ok(dir) = fake("FAKE_LOG") {
        std::fs::write(std::path::Path::new(&dir).join(name), value).unwrap();
    }
}
/// The bridge address and capability of this turn, kept so a test can try them after the
/// turn ended or from another turn.
fn log_bridge(url: &str, auth: &str) {
    log("bridge", &json!({"url":url,"auth":auth}).to_string());
}
/// Status line of a bridge request, or `refused` when nothing listens any more.
fn http_status(url: &str, auth: &str, request: &Value) -> String {
    let address = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let Ok(mut stream) = std::net::TcpStream::connect(address) else {
        return "refused".into();
    };
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let body = request.to_string();
    let _ = write!(
        stream,
        "POST /mcp HTTP/1.1\r\nHost: {address}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut out = String::new();
    let _ = stream.read_to_string(&mut out);
    out.lines().next().unwrap_or("closed").to_owned()
}
/// `FAKE_OTHER_BRIDGE`: a file another turn's fixture wrote with [`log_bridge`]. This turn
/// tries that turn's tools with that turn's capability, and its own bridge with the other
/// capability, and logs both answers.
fn try_other_turn(own_url: &str) {
    let Ok(path) = fake("FAKE_OTHER_BRIDGE") else {
        return;
    };
    let other: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let call = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"praxi_probe","arguments":{}}});
    let (url, auth) = (
        other["url"].as_str().unwrap(),
        other["auth"].as_str().unwrap(),
    );
    log("cross_other_url", &http_status(url, auth, &call));
    log("cross_own_url", &http_status(own_url, auth, &call));
}
/// `FAKE_MODE=praxi-hold`: keep the turn open until the test writes `release`.
fn hold() {
    let Ok(dir) = fake("FAKE_LOG") else {
        return;
    };
    let release = std::path::Path::new(&dir).join("release");
    for _ in 0..600 {
        if release.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}
/// The Praxi tool this fixture calls: `praxi_probe` when the bridge lists it, else the first.
fn probe_tool(listing: &Value) -> String {
    let names: Vec<&str> = listing["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    log("praxi_tools", &names.join("\n"));
    names
        .iter()
        .find(|n| **n == "praxi_probe")
        .or_else(|| names.first())
        .map(|n| (*n).to_owned())
        .unwrap_or_default()
}
fn praxi_mode() -> bool {
    matches!(
        fake("FAKE_MODE").as_deref(),
        Ok("praxi-call" | "praxi-hold" | "praxi-cross")
    )
}
const PROBE_ARGS: &str = r#"{"q":"hello"}"#;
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
    match fake("FAKE_MODE").unwrap_or_default().as_str() {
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
        return;
    }
    record_launch(args);
    let mut stdin = std::io::stdin().lock();
    let user = read(&mut stdin);
    log("prompt", user["message"]["content"].as_str().unwrap_or(""));
    // Permission prompt for the CLI's own Bash tool, answered by Praxi.
    let config_at = args.iter().position(|a| a == "--mcp-config").unwrap() + 1;
    let config: Value =
        serde_json::from_str(&std::fs::read_to_string(&args[config_at]).unwrap()).unwrap();
    let server = &config["mcpServers"]["praxi"];
    if praxi_mode() {
        // Claude Code pre-allows `mcp__praxi` (`--allowedTools`): it calls Praxi's tool
        // directly, and Praxi's gate decides inside the call.
        let (url, auth) = (
            server["url"].as_str().unwrap(),
            server["headers"]["Authorization"].as_str().unwrap(),
        );
        log_bridge(url, auth);
        let listing = http(
            url,
            auth,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        );
        let tool = probe_tool(&listing);
        let args: Value = serde_json::from_str(PROBE_ARGS).unwrap();
        let reply = http(
            url,
            auth,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
        );
        log("praxi_tool_reply", &reply["result"].to_string());
        try_other_turn(url);
        if fake("FAKE_MODE").as_deref() == Ok("praxi-hold") {
            hold();
        }
        emit(
            &json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"praxi done"}}}),
        );
        emit(
            &json!({"type":"result","subtype":"success","usage":{"input_tokens":3,"output_tokens":2}}),
        );
        return;
    }
    let reply = http(
        server["url"].as_str().unwrap(),
        server["headers"]["Authorization"].as_str().unwrap(),
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"approve","arguments":{"tool_name":"Bash","input":{"command":"touch note.txt"}}}}),
    );
    log(
        "verdict",
        reply["result"]["content"][0]["text"].as_str().unwrap_or(""),
    );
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
        fake("FAKE_MODE").as_deref(),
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
    let mut praxi_tool = String::new();
    if praxi_mode()
        && let Some(server) = new["params"]["mcpServers"]
            .as_array()
            .and_then(|s| s.first())
    {
        let (url, auth) = (
            server["url"].as_str().unwrap(),
            server["headers"][0]["value"].as_str().unwrap(),
        );
        log_bridge(url, auth);
        praxi_tool = probe_tool(&http(
            url,
            auth,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        ));
    }
    if matches!(
        fake("FAKE_MODE").as_deref(),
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
    match fake("FAKE_MODE").unwrap_or_default().as_str() {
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
        // The approval policies `vibe-acp` lists while `smart-approve` is gated off.
        "acp-modes" => emit(
            &json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"s1",
            "modes":{"currentModeId":"auto-approve","availableModes":[
                {"id":"ask"},{"id":"accept-edits"},{"id":"auto-approve"}]}}}),
        ),
        _ => emit(&json!({"jsonrpc":"2.0","id":new["id"],"result":{"sessionId":"s1"}})),
    }
    let mut prompt = read(&mut stdin);
    while matches!(
        prompt["method"].as_str(),
        Some("session/set_mode" | "session/set_model" | "session/set_config_option")
    ) {
        if prompt["method"] == "session/set_mode" {
            log("set_mode", &prompt["params"]["modeId"].to_string());
        }
        if prompt["method"] == "session/set_config_option" {
            log("set_config_option", &prompt["params"].to_string());
        }
        emit(&json!({"jsonrpc":"2.0","id":prompt["id"],"result":{}}));
        prompt = read(&mut stdin);
    }
    log("prompt", &prompt["params"]["prompt"][0]["text"].to_string());
    if praxi_mode() {
        acp_praxi_call(&mut stdin, &new, &praxi_tool);
        emit(
            &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"praxi done"}}}}),
        );
        emit(&json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn"}}));
        return;
    }
    // What the agent offers with a permission request: by default one allow and one reject.
    let options = match fake("FAKE_MODE").unwrap_or_default().as_str() {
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
    if fake("FAKE_MODE").as_deref() == Ok("acp-kimi-question") {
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

/// One call of a Praxi tool the way `agent acp` (Cursor 2026.11) makes it: the call is announced
/// with its structured MCP input, the agent asks permission under the same tool call id with
/// kind `other`, and only an allowed call reaches the bridge. A second request marked as the
/// agent's own `execute` but carrying the same structure must still be a native card.
fn acp_praxi_call(stdin: &mut impl BufRead, new: &Value, tool: &str) {
    let server = &new["params"]["mcpServers"][0];
    let (url, auth) = (
        server["url"].as_str().unwrap(),
        server["headers"][0]["value"].as_str().unwrap(),
    );
    let args: Value = serde_json::from_str(PROBE_ARGS).unwrap();
    let options = json!([
        {"optionId":"yes","name":"Allow once","kind":"allow_once"},
        {"optionId":"always","name":"Allow always","kind":"allow_always"},
        {"optionId":"no","name":"Reject","kind":"reject_once"}]);
    let raw = json!({"providerIdentifier":"praxi","toolName":tool,"args":args});
    emit(
        &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{
        "sessionUpdate":"tool_call","toolCallId":"p1","title":"MCP: tool","kind":"other","status":"pending","rawInput":{}}}}),
    );
    emit(
        &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{
        "sessionUpdate":"tool_call_update","toolCallId":"p1","title":format!("praxi: {tool}"),"rawInput":raw}}}),
    );
    emit(
        &json!({"jsonrpc":"2.0","id":92,"method":"session/request_permission","params":{"sessionId":"s1",
        "toolCall":{"toolCallId":"p1","title":format!("praxi-{tool}: {tool}"),"kind":"other","status":"pending"},
        "options":options}}),
    );
    let answer = read(stdin);
    log("praxi_permission_answer", &answer.to_string());
    if answer["result"]["outcome"]["optionId"] == "yes" {
        let reply = http(
            url,
            auth,
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
        );
        log("praxi_tool_reply", &reply["result"].to_string());
    }
    emit(
        &json!({"jsonrpc":"2.0","id":93,"method":"session/request_permission","params":{"sessionId":"s1",
        "toolCall":{"toolCallId":"p2","title":format!("praxi-{tool}"),"kind":"execute","rawInput":raw},
        "options":options}}),
    );
    log("spoof_answer", &read(stdin).to_string());
    try_other_turn(url);
    if fake("FAKE_MODE").as_deref() == Ok("praxi-hold") {
        hold();
    }
}

/// The question codex-cli 0.172.0 asks before an MCP tool call.
fn codex_tool_approval(id: i64, server: &str, tool: &str, args: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"mcpServer/elicitation/request","params":{
        "threadId":"t1","turnId":"u1","serverName":server,"environmentId":null,"mode":"form",
        "_meta":{"codex_approval_kind":"mcp_tool_call","persist":["session","always"],
            "tool_name":tool,"tool_description":"probe","tool_params":args},
        "message":format!("Allow the {server} MCP server to run tool \"{tool}\"?"),
        "requestedSchema":{"type":"object","properties":{}}}})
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
    let policy = if policy == "danger-full-access" {
        "dangerFullAccess"
    } else {
        "workspaceWrite"
    };
    emit(&json!({"jsonrpc":"2.0","id":thread["id"],"result":{
        "thread":{"id":"t1"},"sandbox":{"type":policy},
        "approvalPolicy":thread["params"]["approvalPolicy"]}}));
    let turn = read(&mut stdin);
    log("prompt", &turn["params"]["input"].to_string());
    if praxi_mode() {
        // Codex asks before an MCP call (`item/mcpToolCall/requestApproval`), then calls.
        let server = &thread["params"]["config"]["mcp_servers"]["praxi"];
        let (url, auth) = (
            server["url"].as_str().unwrap(),
            server["http_headers"]["Authorization"].as_str().unwrap(),
        );
        log_bridge(url, auth);
        let tool = probe_tool(&http(
            url,
            auth,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        ));
        let args: Value = serde_json::from_str(PROBE_ARGS).unwrap();
        // Codex 0.17x asks with an elicitation marked as an MCP tool call approval (seen from
        // codex-cli 0.172.0); older versions sent `item/mcpToolCall/requestApproval`.
        let legacy_ask = fake("FAKE_CODEX_ASK").as_deref() == Ok("request-approval");
        if legacy_ask {
            emit(
                &json!({"jsonrpc":"2.0","id":50,"method":"item/mcpToolCall/requestApproval","params":{
                "server":"praxi","tool":tool,"arguments":args}}),
            );
        } else {
            emit(&codex_tool_approval(50, "praxi", &tool, &args));
        }
        let answer = read(&mut stdin);
        log("praxi_permission_answer", &answer.to_string());
        if answer["result"]["decision"] == "accept" || answer["result"]["action"] == "accept" {
            let reply = http(
                url,
                auth,
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":tool,"arguments":args}}),
            );
            log("praxi_tool_reply", &reply["result"].to_string());
        }
        if !legacy_ask {
            // A server from the user's own Codex settings: the CLI's action, not Praxi's tool.
            emit(&codex_tool_approval(
                51,
                "user-server",
                "lookup",
                &json!({"q":"x"}),
            ));
            log("other_server_answer", &read(&mut stdin).to_string());
            // A form the `praxi` server itself would ask (it never does): nobody fills it in.
            emit(
                &json!({"jsonrpc":"2.0","id":52,"method":"mcpServer/elicitation/request","params":{
                "threadId":"t1","turnId":"u1","serverName":"praxi","mode":"form",
                "_meta":{"tool_name":tool,"tool_params":args},
                "message":"Your password?","requestedSchema":{"type":"object","properties":{}}}}),
            );
            log("form_answer", &read(&mut stdin).to_string());
        }
        try_other_turn(url);
        if fake("FAKE_MODE").as_deref() == Ok("praxi-hold") {
            hold();
        }
        emit(
            &json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"praxi done"}}),
        );
        emit(
            &json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"status":"completed"}}}),
        );
        return;
    }
    if fake("FAKE_MODE").as_deref() == Ok("usage-then-cut") {
        emit(&json!({"method":"thread/tokenUsage/updated","params":{
            "tokenUsage":{"total":{"inputTokens":12,"outputTokens":4}}
        }}));
        return;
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
    if args == ["--version"] && fake("FAKE_DRIVER").as_deref() == Ok("codex") {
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
        || fake("FAKE_DRIVER").as_deref() == Ok("vibe")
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
