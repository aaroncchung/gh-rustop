//! Let the vendor CLIs manage their own sign-in. Never put a diff on the
//! command line, run inside the repository, or forward raw diagnostics.
use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use gh_rustop_store::settings::SummaryProvider::{self, *};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{ChildStdout, Command};

use super::{INVALID, ModelListReply, Reply, SummaryModel, normalize_models};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeAuth {
    Account,
    ApiKey,
    Cloud,
    OAuthToken,
    Other,
}

const CHECK_AUTH: &str = "Couldn’t verify Claude Code billing. Check claude auth status and try again.";
const SIGN_IN: &str = "Sign in with claude auth login or configure Claude Code credentials.";
const CODEX_LIST_ERR: &str = "Check that Codex is on PATH and signed in with ChatGPT.";
const CLAUDE_LIST_ERR: &str = "Couldn’t load models from Claude Code. Check that claude is on PATH.";
const AGY_SIGN_IN: &str = "Sign in to Antigravity CLI using agy login.";
const AGY_LIST_ERR: &str = "Couldn’t load models from Antigravity CLI. Check that agy is on PATH and signed in.";
const MAX_RPC_LINES: usize = 512;
const MAX_PAGES: usize = 10;

fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    let _ = cmd;
}

fn strip_api_envs(cmd: &mut Command) {
    for var in [
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "ANTHROPIC_BASE_URL",
        "OPENAI_BASE_URL",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        cmd.env_remove(var);
    }
}

fn default_label(name: Option<&str>) -> String {
    match name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(n) => format!("CLI default ({n})"),
        None => "CLI default".into(),
    }
}

fn parse_auth(stdout: &[u8]) -> Result<ClaudeAuth, &'static str> {
    let status: Value = serde_json::from_slice(stdout).map_err(|_| CHECK_AUTH)?;
    match status["loggedIn"].as_bool() {
        Some(true) => {}
        Some(false) => return Err(SIGN_IN),
        None => return Err(CHECK_AUTH),
    }
    Ok(match status["authMethod"].as_str() {
        Some("claude.ai") => ClaudeAuth::Account,
        Some("api_key" | "api_key_helper") => ClaudeAuth::ApiKey,
        Some("third_party") => ClaudeAuth::Cloud,
        Some("oauth_token") => ClaudeAuth::OAuthToken,
        Some("none") => return Err(SIGN_IN),
        _ => ClaudeAuth::Other,
    })
}

/// Only return the credential category. The CLI's status also contains account details.
pub async fn claude_auth() -> Result<ClaudeAuth, &'static str> {
    let dir = tempfile::tempdir().map_err(|_| CHECK_AUTH)?;
    let mut cmd = Command::new("claude");
    no_window(&mut cmd);
    let check = cmd.args(["auth", "status"]).current_dir(dir.path()).kill_on_drop(true).stdin(Stdio::null()).stderr(Stdio::null()).output();
    let output = tokio::time::timeout(Duration::from_secs(10), check)
        .await
        .map_err(|_| CHECK_AUTH)?
        .map_err(|_| "Couldn’t run Claude Code. Check that claude is on PATH.")?;
    let auth = parse_auth(&output.stdout)?;
    if !output.status.success() {
        return Err(CHECK_AUTH);
    }
    Ok(auth)
}

async fn check_codex_chatgpt_login(dir: &Path, err: &'static str) -> Result<(), &'static str> {
    // Codex can also be signed in with a stored API key. Don't incur API
    // charges in subscription mode or change the CLI's saved credentials.
    let mut status = Command::new("codex");
    strip_api_envs(&mut status);
    no_window(&mut status);
    let auth = status.args(["login", "status"]).current_dir(dir).kill_on_drop(true).stdin(Stdio::null()).output().await.map_err(|_| err)?;
    if !auth.status.success() || ![auth.stdout, auth.stderr].iter().any(|s| String::from_utf8_lossy(s).contains("ChatGPT")) {
        return Err(err);
    }
    Ok(())
}

fn command(provider: SummaryProvider, model: &str) -> Command {
    let mut cmd = match provider {
        OpenAi => {
            let mut c = Command::new("codex");
            c.args([
                "exec",
                "--ephemeral",
                "--ignore-user-config",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "--disable",
                "shell_tool",
                "--disable",
                "unified_exec",
                "--disable",
                "multi_agent",
                "--disable",
                "plugins",
                "-c",
                "web_search=\"disabled\"",
                "--color",
                "never",
                "-",
            ]);
            c
        }
        Anthropic => {
            let mut c = Command::new("claude");
            c.args([
                "--print",
                "--tools",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--permission-mode",
                "dontAsk",
                "--settings",
                r#"{"disableAllHooks":true}"#,
                "--disable-slash-commands",
                "--output-format",
                "text",
            ]);
            c
        }
        Google => {
            let mut c = Command::new("agy");
            c.args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
                "--mode",
                "plan",
                "--settings",
                r#"{"permissions":{"deny":["read_file(*)","write_file(*)","command(*)","read_url(*)","execute_url(*)","download_url(*)","mcp(*)"]}}"#,
            ]);
            c
        }
    };
    if !model.is_empty() {
        cmd.args(["--model", model]);
    }
    // Claude Code must retain all of its built-in authentication routes,
    // including environment credentials, gateways and user settings.
    if provider != Anthropic {
        strip_api_envs(&mut cmd);
    }
    no_window(&mut cmd);
    cmd
}

fn list_command(provider: SummaryProvider) -> Command {
    let mut cmd = match provider {
        OpenAi => {
            let mut c = Command::new("codex");
            c.args(["app-server", "--listen", "stdio://"]);
            c
        }
        Anthropic => {
            let mut c = Command::new("claude");
            c.args([
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--tools",
                "",
                "--strict-mcp-config",
                "--no-session-persistence",
                "--permission-mode",
                "dontAsk",
                "--settings",
                r#"{"disableAllHooks":true}"#,
                "--disable-slash-commands",
            ]);
            c
        }
        Google => {
            let mut c = Command::new("agy");
            c.args(["acp", "--stdio", "--disable-telemetry"]);
            c
        }
    };
    if provider != Anthropic {
        strip_api_envs(&mut cmd);
    }
    no_window(&mut cmd);
    cmd
}

async fn read_rpc_response(lines: &mut Lines<BufReader<ChildStdout>>, id: u64, err: &'static str) -> Result<Value, &'static str> {
    for _ in 0..MAX_RPC_LINES {
        let Some(line) = lines.next_line().await.map_err(|_| err)? else {
            return Err(err);
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value["id"].as_u64() == Some(id) {
            return Ok(value);
        }
    }
    Err(err)
}

fn parse_codex_models_page(resp: &Value) -> Result<(Vec<SummaryModel>, Option<String>, Option<String>), &'static str> {
    if resp.get("error").is_some_and(|e| !e.is_null()) {
        return Err(CODEX_LIST_ERR);
    }
    let result = &resp["result"];
    let items = result["data"].as_array().ok_or(CODEX_LIST_ERR)?;
    let mut default_name = None;
    let models = items
        .iter()
        .filter_map(|item| {
            let id = item["model"].as_str().or_else(|| item["id"].as_str())?.trim();
            if id.is_empty() {
                return None;
            }
            let label = item["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(id);
            if item["isDefault"].as_bool() == Some(true) && default_name.is_none() {
                default_name = Some(label.to_owned());
            }
            Some(SummaryModel { id: id.to_owned(), label: label.to_owned() })
        })
        .collect();
    let next = result["nextCursor"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    Ok((models, next, default_name))
}

fn parse_claude_models(stdout: &[u8]) -> ModelListReply {
    let text = std::str::from_utf8(stdout).map_err(|_| CLAUDE_LIST_ERR)?;
    let resp = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["type"] == "control_response" && v["response"]["request_id"] == "init_1")
        .ok_or(CLAUDE_LIST_ERR)?;
    if resp["response"]["subtype"] != "success" {
        return Err(CLAUDE_LIST_ERR);
    }
    let items = resp["response"]["response"]["models"].as_array().ok_or(CLAUDE_LIST_ERR)?;
    let mut default_resolved: Option<String> = None;
    let mut raw: Vec<(String, String, Option<String>)> = Vec::new();
    for item in items {
        let Some(value) = item["value"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let display = item["displayName"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(value);
        let resolved = item["resolvedModel"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        if value == "default" {
            default_resolved = resolved;
        } else {
            raw.push((value.to_owned(), display.to_owned(), resolved));
        }
    }
    let default_name = default_resolved
        .as_deref()
        .and_then(|res| raw.iter().find(|(_, _, r)| r.as_deref() == Some(res)).map(|(_, display, _)| display.as_str()).or(Some(res)));
    let mut out = Vec::with_capacity(raw.len() + 1);
    out.push(SummaryModel { id: String::new(), label: default_label(default_name) });
    for (id, label, _) in raw {
        out.push(SummaryModel { id, label });
    }
    Ok(normalize_models(Anthropic, false, out))
}

fn parse_agy_models(resp: &Value) -> ModelListReply {
    if let Some(error) = resp.get("error").filter(|e| !e.is_null()) {
        let code = error["code"].as_i64();
        let msg = error["message"].as_str().unwrap_or_default().to_ascii_lowercase();
        if code == Some(-32000) || msg.contains("auth") || msg.contains("sign in") {
            return Err(AGY_SIGN_IN);
        }
        return Err(AGY_LIST_ERR);
    }
    let result = &resp["result"];
    let mut current_id = result["models"]["currentModelId"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let mut entries: Vec<(String, String)> = Vec::new();

    if let Some(list) = result["models"]["availableModels"].as_array() {
        for item in list {
            let raw_id = item["modelId"].as_str().or_else(|| item["id"].as_str()).map(str::trim).unwrap_or_default();
            let raw_name = item["name"].as_str().map(str::trim).unwrap_or_default();
            if raw_id.is_empty() && raw_name.is_empty() {
                continue;
            }
            let id = if raw_id.is_empty() || (raw_id.starts_with("MODEL_") && !raw_name.is_empty()) { raw_name } else { raw_id };
            let label = if raw_name.is_empty() { id } else { raw_name };
            entries.push((id.to_owned(), label.to_owned()));
        }
    }

    if entries.is_empty()
        && let Some(options) = result["configOptions"].as_array()
        && let Some(model_opt) = options.iter().find(|o| o["category"] == "model" || o["id"] == "model" || o["configId"] == "model")
    {
        if current_id.is_none() {
            current_id = model_opt["currentValue"].as_str().map(str::trim).filter(|s| !s.is_empty());
        }
        if let Some(opts) = model_opt["options"].as_array() {
            let mut push_opt = |opt: &Value| {
                let raw_id = opt["value"].as_str().map(str::trim).unwrap_or_default();
                let raw_name = opt["name"].as_str().map(str::trim).unwrap_or_default();
                if raw_id.is_empty() && raw_name.is_empty() {
                    return;
                }
                let id = if raw_id.is_empty() || (raw_id.starts_with("MODEL_") && !raw_name.is_empty()) { raw_name } else { raw_id };
                let label = if raw_name.is_empty() { id } else { raw_name };
                entries.push((id.to_owned(), label.to_owned()));
            };
            for opt in opts {
                if let Some(group_opts) = opt["options"].as_array() {
                    for nested in group_opts {
                        push_opt(nested);
                    }
                } else {
                    push_opt(opt);
                }
            }
        }
    }

    if entries.is_empty() {
        return Err(AGY_LIST_ERR);
    }
    let default_name = current_id.and_then(|cur| entries.iter().find(|(id, _)| id == cur).map(|(_, name)| name.as_str()));
    let mut out = Vec::with_capacity(entries.len() + 1);
    out.push(SummaryModel { id: String::new(), label: default_label(default_name) });
    for (id, label) in entries {
        out.push(SummaryModel { id, label });
    }
    Ok(normalize_models(Google, false, out))
}

async fn list_codex_models(dir: &Path) -> ModelListReply {
    check_codex_chatgpt_login(dir, CODEX_LIST_ERR).await?;
    let mut child = list_command(OpenAi)
        .current_dir(dir)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| CODEX_LIST_ERR)?;
    let mut stdin = child.stdin.take().ok_or(CODEX_LIST_ERR)?;
    let stdout = child.stdout.take().ok_or(CODEX_LIST_ERR)?;
    let mut lines = BufReader::new(stdout).lines();

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {"name": "gh-rustop", "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {}
        }
    });
    stdin.write_all(format!("{init}\n").as_bytes()).await.map_err(|_| CODEX_LIST_ERR)?;
    stdin.flush().await.map_err(|_| CODEX_LIST_ERR)?;
    let init_resp = read_rpc_response(&mut lines, 1, CODEX_LIST_ERR).await?;
    if init_resp.get("error").is_some_and(|e| !e.is_null()) {
        return Err(CODEX_LIST_ERR);
    }
    stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"initialized\"}\n").await.map_err(|_| CODEX_LIST_ERR)?;

    let mut cursor: Option<String> = None;
    let mut seen_cursors = HashSet::new();
    let mut collected = Vec::new();
    let mut default_name = None;
    for page in 0..MAX_PAGES {
        let req_id = (page + 2) as u64;
        let params = match &cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let req = json!({"jsonrpc": "2.0", "id": req_id, "method": "model/list", "params": params});
        stdin.write_all(format!("{req}\n").as_bytes()).await.map_err(|_| CODEX_LIST_ERR)?;
        stdin.flush().await.map_err(|_| CODEX_LIST_ERR)?;
        let resp = read_rpc_response(&mut lines, req_id, CODEX_LIST_ERR).await?;
        let (models, next, page_default) = parse_codex_models_page(&resp)?;
        if default_name.is_none() {
            default_name = page_default;
        }
        collected.extend(models);
        match next {
            Some(token) if seen_cursors.insert(token.clone()) => cursor = Some(token),
            _ => break,
        }
    }
    let _ = child.kill().await;

    let mut out = Vec::with_capacity(collected.len() + 1);
    out.push(SummaryModel { id: String::new(), label: default_label(default_name.as_deref()) });
    out.extend(collected);
    Ok(normalize_models(OpenAi, false, out))
}

async fn list_claude_models(dir: &Path) -> ModelListReply {
    let mut child = list_command(Anthropic)
        .current_dir(dir)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| CLAUDE_LIST_ERR)?;
    let mut stdin = child.stdin.take().ok_or(CLAUDE_LIST_ERR)?;
    let req = b"{\"type\":\"control_request\",\"request_id\":\"init_1\",\"request\":{\"subtype\":\"initialize\"}}\n";
    let write = async move {
        stdin.write_all(req).await?;
        stdin.flush().await?;
        drop(stdin);
        Ok::<(), std::io::Error>(())
    };
    let (_, output) = tokio::try_join!(write, child.wait_with_output()).map_err(|_| CLAUDE_LIST_ERR)?;
    if !output.status.success() {
        return Err(CLAUDE_LIST_ERR);
    }
    parse_claude_models(&output.stdout)
}

async fn list_agy_models(dir: &Path) -> ModelListReply {
    let mut child = list_command(Google)
        .current_dir(dir)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| AGY_LIST_ERR)?;
    let mut stdin = child.stdin.take().ok_or(AGY_LIST_ERR)?;
    let stdout = child.stdout.take().ok_or(AGY_LIST_ERR)?;
    let mut lines = BufReader::new(stdout).lines();

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientInfo": {"name": "gh-rustop", "version": env!("CARGO_PKG_VERSION")}
        }
    });
    stdin.write_all(format!("{init}\n").as_bytes()).await.map_err(|_| AGY_LIST_ERR)?;
    stdin.flush().await.map_err(|_| AGY_LIST_ERR)?;
    let init_resp = read_rpc_response(&mut lines, 1, AGY_LIST_ERR).await?;
    if init_resp.get("error").is_some_and(|e| !e.is_null()) {
        return Err(AGY_LIST_ERR);
    }

    let new_session = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": dir.to_string_lossy(),
            "mcpServers": []
        }
    });
    stdin.write_all(format!("{new_session}\n").as_bytes()).await.map_err(|_| AGY_LIST_ERR)?;
    stdin.flush().await.map_err(|_| AGY_LIST_ERR)?;
    let session_resp = read_rpc_response(&mut lines, 2, AGY_LIST_ERR).await?;
    if let Some(session_id) = session_resp["result"]["sessionId"].as_str() {
        let close = json!({"jsonrpc": "2.0", "id": 3, "method": "session/close", "params": {"sessionId": session_id}});
        if stdin.write_all(format!("{close}\n").as_bytes()).await.is_ok() && stdin.flush().await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(1), read_rpc_response(&mut lines, 3, AGY_LIST_ERR)).await;
        }
    }
    let _ = child.kill().await;
    parse_agy_models(&session_resp)
}

pub(super) async fn list_models(provider: SummaryProvider) -> ModelListReply {
    let dir = tempfile::tempdir().map_err(|_| "Couldn't create a temporary directory.")?;
    match provider {
        OpenAi => list_codex_models(dir.path()).await,
        Anthropic => list_claude_models(dir.path()).await,
        Google => list_agy_models(dir.path()).await,
    }
}

fn parse(provider: SummaryProvider, stdout: &[u8]) -> Reply {
    let text = std::str::from_utf8(stdout).map_err(|_| INVALID)?;
    if provider != Google {
        return Ok(text.to_owned());
    }
    let event = text.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v["event"] == "result").ok_or(INVALID)?;
    if event["result"]["status"] != "SUCCESS" {
        return Err("Antigravity failed. Check your agy login and model.");
    }
    event["result"]["response"].as_str().map(str::to_owned).ok_or(INVALID)
}

pub(super) async fn generate(provider: SummaryProvider, model: &str, prompt: &str) -> Reply {
    let dir = tempfile::tempdir().map_err(|_| "Couldn't create a temporary directory.")?;
    let error = match provider {
        OpenAi => "Check that Codex is on PATH and signed in with ChatGPT, and verify the model.",
        Anthropic => "Check Claude Code authentication and the selected model.",
        Google => "Check that agy is on PATH and signed in to Antigravity, and verify the model.",
    };
    if provider == OpenAi {
        check_codex_chatgpt_login(dir.path(), error).await?;
    }
    let mut child = command(provider, model)
        .current_dir(dir.path())
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| error)?;
    let input = if provider == Google { format!("{}\n", json!({"event":"user","message":{"content":prompt}})) } else { prompt.to_owned() };
    let mut stdin = child.stdin.take().ok_or(error)?;
    let write = async move { stdin.write_all(input.as_bytes()).await };
    let (_, output) = tokio::try_join!(write, child.wait_with_output()).map_err(|_| error)?;
    if !output.status.success() {
        return Err(error);
    }
    parse(provider, &output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_model_as_one_argument_and_leaves_default_unset() {
        for provider in [OpenAi, Anthropic, Google] {
            let cmd = command(provider, "model name");
            let args: Vec<_> = cmd.as_std().get_args().collect();
            assert!(args.windows(2).any(|a| a[0] == "--model" && a[1] == "model name"));
            assert!(!command(provider, "").as_std().get_args().any(|a| a == "--model"));
        }
    }

    #[test]
    fn claude_preserves_auth_settings_and_disables_tools() {
        let cmd = command(Anthropic, "");
        let cmd = cmd.as_std();
        assert!(cmd.get_envs().next().is_none());
        let args: Vec<_> = cmd.get_args().collect();
        assert!(!args.iter().any(|a| *a == "--restricted"));
        assert!(args.windows(2).any(|a| a[0] == "--tools" && a[1].is_empty()));
    }

    #[test]
    fn list_commands_keep_claude_auth_and_strip_subscription_api_envs() {
        assert!(list_command(Anthropic).as_std().get_envs().next().is_none());
        for provider in [OpenAi, Google] {
            let cmd = list_command(provider);
            let envs: Vec<_> = cmd.as_std().get_envs().collect();
            assert!(envs.iter().any(|(k, v)| *k == "OPENAI_API_KEY" && v.is_none()));
            assert!(envs.iter().any(|(k, v)| *k == "GEMINI_API_KEY" && v.is_none()));
        }
    }

    #[test]
    fn parses_codex_claude_and_agy_model_lists() {
        let (codex, next, def) = parse_codex_models_page(&json!({
            "id": 2,
            "result": {
                "data": [
                    {"id": "gpt-6.3-astra", "model": "gpt-6.3-astra", "displayName": "GPT-6.3-Astra", "isDefault": false},
                    {"id": "gpt-6.2-sol", "model": "gpt-6.2-sol", "displayName": "GPT-6.2-Sol", "isDefault": true}
                ],
                "nextCursor": "c2"
            }
        }))
        .unwrap();
        assert_eq!(next.as_deref(), Some("c2"));
        assert_eq!(def.as_deref(), Some("GPT-6.2-Sol"));
        assert_eq!(codex.len(), 2);
        assert_eq!(codex[0], SummaryModel { id: "gpt-6.3-astra".into(), label: "GPT-6.3-Astra".into() });

        let claude_line = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "init_1",
                "response": {
                    "models": [
                        {"value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default (recommended)"},
                        {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5"},
                        {"value": "claude-haiku-4-5-20251001", "resolvedModel": "claude-haiku-4-5-20251001", "displayName": "Haiku 4.5"}
                    ]
                }
            }
        });
        let claude = parse_claude_models(format!("{{\"type\":\"system\",\"subtype\":\"init\"}}\n{claude_line}\n").as_bytes()).unwrap();
        assert_eq!(
            claude,
            vec![
                SummaryModel { id: "".into(), label: "CLI default (Opus 5.5)".into() },
                SummaryModel { id: "opus".into(), label: "Opus 5.5".into() },
                SummaryModel { id: "claude-haiku-4-5-20251001".into(), label: "Haiku 4.5".into() },
            ]
        );

        let agy = parse_agy_models(&json!({
            "id": 2,
            "result": {
                "sessionId": "s1",
                "models": {
                    "currentModelId": "gemini-4-neon",
                    "availableModels": [
                        {"modelId": "gemini-4-neon", "name": "Gemini 4 Neon"},
                        {"modelId": "MODEL_PLACEHOLDER_1", "name": "Gemini 4 Hydrogen"}
                    ]
                }
            }
        }))
        .unwrap();
        assert_eq!(
            agy,
            vec![
                SummaryModel { id: "".into(), label: "CLI default (Gemini 4 Neon)".into() },
                SummaryModel { id: "gemini-4-neon".into(), label: "Gemini 4 Neon".into() },
                SummaryModel { id: "Gemini 4 Hydrogen".into(), label: "Gemini 4 Hydrogen".into() },
            ]
        );

        let agy_cfg = parse_agy_models(&json!({
            "id": 2,
            "result": {
                "configOptions": [{
                    "id": "model",
                    "category": "model",
                    "currentValue": "gemini-4-carbon",
                    "options": [{"group": "gemini", "options": [{"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"}]}]
                }]
            }
        }))
        .unwrap();
        assert_eq!(agy_cfg[0].label, "CLI default (Gemini 4 Carbon)");
        assert_eq!(agy_cfg[1], SummaryModel { id: "gemini-4-carbon".into(), label: "Gemini 4 Carbon".into() });

        assert_eq!(parse_agy_models(&json!({"id": 2, "error": {"code": -32000, "message": "Authentication required"}})), Err(AGY_SIGN_IN));
    }

    #[test]
    fn recognizes_claude_credentials_without_returning_account_details() {
        use ClaudeAuth::*;
        for (method, expected) in [
            ("claude.ai", Account),
            ("api_key", ApiKey),
            ("api_key_helper", ApiKey),
            ("third_party", Cloud),
            ("oauth_token", OAuthToken),
            ("new_method", Other),
        ] {
            let status = json!({"loggedIn":true, "authMethod":method, "email":"unused"});
            assert_eq!(parse_auth(status.to_string().as_bytes()), Ok(expected));
        }
        assert_eq!(parse_auth(br#"{"loggedIn":false,"authMethod":"none"}"#), Err(SIGN_IN));
        assert_eq!(parse_auth(b"invalid"), Err(CHECK_AUTH));
    }

    #[test]
    fn antigravity_only_returns_the_final_response() {
        let stream = br#"{"event":"step_update","step_update":{"text_delta":"irrelevant"}}
{"event":"result","result":{"status":"SUCCESS","response":"Title"}}"#;
        assert_eq!(parse(Google, stream).unwrap(), "Title");
        assert!(parse(Google, br#"{"event":"result","result":{"status":"ERROR","response":"failure"}}"#).is_err());
    }
}
