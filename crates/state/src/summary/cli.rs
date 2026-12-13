//! Let the vendor CLIs manage their own sign-in. Never put a diff on the
//! command line, run inside the repository, or forward raw diagnostics.
use std::process::Stdio;
use std::time::Duration;

use gh_rustop_store::settings::SummaryProvider::{self, *};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::{INVALID, Reply};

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
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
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
    #[cfg(windows)]
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    cmd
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
    // Codex can also be signed in with a stored API key. Don't incur API
    // charges in subscription mode or change the CLI's saved credentials.
    if provider == OpenAi {
        let mut status = Command::new("codex");
        #[cfg(windows)]
        status.creation_flags(0x08000000);
        let auth = status.args(["login", "status"]).current_dir(dir.path()).kill_on_drop(true).output().await.map_err(|_| error)?;
        if !auth.status.success() || ![auth.stdout, auth.stderr].iter().any(|s| String::from_utf8_lossy(s).contains("ChatGPT")) {
            return Err(error);
        }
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
