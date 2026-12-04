//! GitHub REST + GraphQL client (§5.1 `github`, §8.1, F7).
//!
//! Only `github.com` and `api.github.com` are contacted here (§9.2); avatars
//! come from `avatars.githubusercontent.com`.

use std::time::Duration;

use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const API: &str = "https://api.github.com";
pub const WEB: &str = "https://github.com";
/// Scopes requested by Device Flow (§8.1). Not `user`.
pub const SCOPES: &str = "repo read:org workflow";

/// gh-rustop's own OAuth App client ID, embedded at build time or supplied at
/// runtime via `GH_RUSTOP_OAUTH_CLIENT_ID`. Without it only personal access
/// tokens are offered.
pub fn oauth_client_id() -> Option<String> {
    option_env!("GH_RUSTOP_OAUTH_CLIENT_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| std::env::var("GH_RUSTOP_OAUTH_CLIENT_ID").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    #[error("network error: {0}")]
    Network(String),
    #[error("sign-in expired or the token was revoked")]
    Unauthorized,
    #[error("GitHub's API rate limit was reached; retrying after {reset_at}")]
    RateLimited { reset_at: i64 },
    #[error("authorise gh-rustop for this organisation")]
    SsoRequired { url: String },
    #[error("not found")]
    NotFound,
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("GitHub said: {status} {message}")]
    Other { status: u16, message: String },
}

pub type Result<T> = std::result::Result<T, ApiError>;

#[derive(Clone)]
pub struct GitHub {
    http: reqwest::Client,
    token: Option<String>,
    api: String,
}

impl std::fmt::Debug for GitHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHub").field("signed_in", &self.token.is_some()).finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub login: String,
    pub id: u64,
    pub name: Option<String>,
    pub avatar_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoOwner {
    pub login: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repository {
    pub name: String,
    pub full_name: String,
    pub owner: RepoOwner,
    pub private: bool,
    pub fork: bool,
    pub clone_url: String,
    pub ssh_url: String,
    pub html_url: String,
    pub default_branch: Option<String>,
    #[serde(default)]
    pub parent: Option<Box<Repository>>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub pushed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePoll {
    Pending,
    SlowDown(u64),
    Token(String),
    Expired,
    Denied,
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckState {
    Success,
    Failure,
    Pending,
    Neutral,
    Skipped,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
    pub details_url: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    /// GitHub Actions run, for "Re-run failed checks".
    pub workflow_run_id: Option<u64>,
    pub check_suite_id: Option<u64>,
    pub app: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub is_draft: bool,
    pub author: Option<String>,
    pub author_avatar: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// APPROVED, CHANGES_REQUESTED, REVIEW_REQUIRED or None.
    pub review_decision: Option<String>,
    pub head_ref: String,
    pub base_ref: String,
    /// `owner/name` of the head repo; None if the fork was deleted.
    pub head_repo: Option<String>,
    pub head_repo_clone_url: Option<String>,
    pub head_repo_ssh_url: Option<String>,
    pub head_owner: Option<String>,
    pub is_cross_repository: bool,
    pub maintainer_can_modify: bool,
    pub head_oid: Option<String>,
    /// Overall CI state from `statusCheckRollup`.
    pub checks_state: Option<CheckState>,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub html_url: String,
    pub name: Option<String>,
}

pub enum Conditional<T> {
    NotModified,
    Fresh { value: T, etag: Option<String> },
}

const PR_QUERY: &str = r#"
query($owner: String!, $name: String!, $cursor: String) {
  repository(owner: $owner, name: $name) {
    pullRequests(states: OPEN, first: 100, after: $cursor, orderBy: {field: UPDATED_AT, direction: DESC}) {
      pageInfo { hasNextPage endCursor }
      nodes {
        number title url isDraft createdAt updatedAt reviewDecision
        author { login avatarUrl }
        headRefName baseRefName headRefOid
        headRepository { nameWithOwner url sshUrl }
        headRepositoryOwner { login }
        isCrossRepository maintainerCanModify
        commits(last: 1) { nodes { commit { statusCheckRollup { state contexts(first: 100) { nodes {
          __typename
          ... on CheckRun { name status conclusion detailsUrl startedAt completedAt
            checkSuite { databaseId app { name } workflowRun { databaseId } } }
          ... on StatusContext { context state targetUrl createdAt }
        } } } } } }
      }
    }
  }
}"#;

fn net(e: reqwest::Error) -> ApiError {
    ApiError::Network(e.without_url().to_string())
}

impl GitHub {
    pub fn new(token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("gh-rustop/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("http client");
        Self { http, token, api: API.into() }
    }

    /// For tests against a local server.
    pub fn with_api_base(mut self, base: &str) -> Self {
        self.api = base.trim_end_matches('/').to_string();
        self
    }

    pub fn is_signed_in(&self) -> bool {
        self.token.is_some()
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = if path.starts_with("https://") { path.to_string() } else { format!("{}{}", self.api, path) };
        let mut r = self.http.request(method, url).header(header::ACCEPT, "application/vnd.github+json").header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = &self.token {
            r = r.bearer_auth(t);
        }
        r
    }

    async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            return Ok(resp);
        }
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();
        Err(classify(status, &headers, &body))
    }

    async fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let resp = Self::check(self.req(reqwest::Method::GET, path).send().await.map_err(net)?).await?;
        resp.json().await.map_err(net)
    }

    // ----------------------------------------------------------- sign-in

    pub async fn device_flow_start(&self, client_id: &str) -> Result<DeviceCode> {
        let resp = self
            .http
            .post(format!("{WEB}/login/device/code"))
            .header(header::ACCEPT, "application/json")
            .json(&json!({ "client_id": client_id, "scope": SCOPES }))
            .send()
            .await
            .map_err(net)?;
        let status = resp.status();
        let v: Value = Self::check(resp).await?.json().await.map_err(net)?;
        parse_device_code(&v, status.as_u16())
    }

    pub async fn device_flow_poll(&self, client_id: &str, device_code: &str) -> Result<DevicePoll> {
        let resp = self
            .http
            .post(format!("{WEB}/login/oauth/access_token"))
            .header(header::ACCEPT, "application/json")
            .json(&json!({
                "client_id": client_id,
                "device_code": device_code,
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            }))
            .send()
            .await
            .map_err(net)?;
        let v: Value = Self::check(resp).await?.json().await.map_err(net)?;
        Ok(parse_device_poll(&v))
    }

    /// Checks a token (Device Flow or a pasted PAT) with `GET /user`.
    pub async fn user(&self) -> Result<User> {
        self.get_json("/user").await
    }

    // ------------------------------------------------------------- repos

    /// Your repos and your organisations' repos, for the clone list (F1).
    pub async fn repositories(&self) -> Result<Vec<Repository>> {
        let mut out = Vec::new();
        for page in 1..=30 {
            let v: Vec<Repository> =
                self.get_json(&format!("/user/repos?per_page=100&page={page}&sort=pushed&affiliation=owner,collaborator,organization_member")).await?;
            let n = v.len();
            out.extend(v);
            if n < 100 {
                break;
            }
        }
        Ok(out)
    }

    pub async fn repository(&self, owner: &str, repo: &str) -> Result<Repository> {
        self.get_json(&format!("/repos/{owner}/{repo}")).await
    }

    pub async fn create_repository(&self, name: &str, private: bool, org: Option<&str>, description: &str) -> Result<Repository> {
        let path = match org {
            Some(o) => format!("/orgs/{o}/repos"),
            None => "/user/repos".into(),
        };
        let resp =
            self.req(reqwest::Method::POST, &path).json(&json!({ "name": name, "private": private, "description": description })).send().await.map_err(net)?;
        Self::check(resp).await?.json().await.map_err(net)
    }

    pub async fn organizations(&self) -> Result<Vec<String>> {
        let v: Vec<Value> = self.get_json("/user/orgs?per_page=100").await?;
        Ok(v.iter().filter_map(|o| o["login"].as_str().map(str::to_string)).collect())
    }

    /// Protected by the branch API flag or by a ruleset (F2).
    pub async fn is_branch_protected(&self, owner: &str, repo: &str, branch: &str) -> Result<bool> {
        let b = urlencode_path(branch);
        let protected = match self.get_json::<Value>(&format!("/repos/{owner}/{repo}/branches/{b}")).await {
            Ok(v) => v["protected"].as_bool().unwrap_or(false),
            Err(ApiError::NotFound) => false,
            Err(e) => return Err(e),
        };
        if protected {
            return Ok(true);
        }
        match self.get_json::<Vec<Value>>(&format!("/repos/{owner}/{repo}/rules/branches/{b}")).await {
            Ok(rules) => {
                Ok(rules.iter().any(|r| matches!(r["type"].as_str(), Some("pull_request" | "non_fast_forward" | "update" | "required_status_checks"))))
            }
            Err(ApiError::NotFound) => Ok(false),
            Err(e) => Err(e),
        }
    }

    // --------------------------------------------------------- pull requests

    /// Open PRs with draft, review and check data in one paged GraphQL query.
    pub async fn pull_requests(&self, owner: &str, repo: &str) -> Result<Vec<PullRequest>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let body = json!({ "query": PR_QUERY, "variables": { "owner": owner, "name": repo, "cursor": cursor } });
            let resp = self.req(reqwest::Method::POST, "/graphql").json(&body).send().await.map_err(net)?;
            let v: Value = Self::check(resp).await?.json().await.map_err(net)?;
            if let Some(errs) = v["errors"].as_array() {
                if !errs.is_empty() && v["data"]["repository"].is_null() {
                    let msg = errs[0]["message"].as_str().unwrap_or("GraphQL error").to_string();
                    return Err(if errs[0]["type"] == "RATE_LIMITED" {
                        ApiError::RateLimited { reset_at: 0 }
                    } else {
                        ApiError::Other { status: 200, message: msg }
                    });
                }
            }
            let prs = &v["data"]["repository"]["pullRequests"];
            for n in prs["nodes"].as_array().into_iter().flatten() {
                out.push(parse_pr(n));
            }
            if prs["pageInfo"]["hasNextPage"].as_bool() == Some(true) {
                cursor = prs["pageInfo"]["endCursor"].as_str().map(str::to_string);
            } else {
                break;
            }
        }
        Ok(out)
    }

    /// `POST /repos/{o}/{r}/actions/runs/{id}/rerun-failed-jobs`.
    pub async fn rerun_failed_jobs(&self, owner: &str, repo: &str, run_id: u64) -> Result<()> {
        let resp = self.req(reqwest::Method::POST, &format!("/repos/{owner}/{repo}/actions/runs/{run_id}/rerun-failed-jobs")).send().await.map_err(net)?;
        Self::check(resp).await.map(|_| ())
    }

    /// Other check suites; `403`/`404` means the provider doesn't allow it.
    pub async fn rerequest_check_suite(&self, owner: &str, repo: &str, suite_id: u64) -> Result<()> {
        let resp = self.req(reqwest::Method::POST, &format!("/repos/{owner}/{repo}/check-suites/{suite_id}/rerequest")).send().await.map_err(net)?;
        Self::check(resp).await.map(|_| ())
    }

    // ------------------------------------------------------------ updates

    pub async fn latest_release(&self, owner: &str, repo: &str, etag: Option<&str>) -> Result<Conditional<Release>> {
        let mut r = self.req(reqwest::Method::GET, &format!("/repos/{owner}/{repo}/releases/latest"));
        if let Some(e) = etag {
            r = r.header(header::IF_NONE_MATCH, e);
        }
        let resp = Self::check(r.send().await.map_err(net)?).await?;
        if resp.status() == StatusCode::NOT_MODIFIED {
            return Ok(Conditional::NotModified);
        }
        let etag = resp.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
        let value = resp.json().await.map_err(net)?;
        Ok(Conditional::Fresh { value, etag })
    }

    // ------------------------------------------------------------ avatars

    /// Fetches a 64 px avatar (§5.7).
    pub async fn avatar(&self, url: &str) -> Result<Vec<u8>> {
        if !url.starts_with("https://avatars.githubusercontent.com/") {
            return Err(ApiError::Forbidden("unexpected avatar host".into()));
        }
        let resp = self.http.get(url).send().await.map_err(net)?;
        let resp = Self::check(resp).await?;
        Ok(resp.bytes().await.map_err(net)?.to_vec())
    }
}

/// Avatar URL for an author email (§5.7). `<id>+<login>@users.noreply.github.com`
/// maps straight to the account; other emails use the same lookup Desktop uses.
pub fn avatar_url_for_email(email: &str, size: u32) -> String {
    let e = email.trim().to_lowercase();
    if let Some(local) = e.strip_suffix("@users.noreply.github.com") {
        let login = local.split_once('+').map(|(_, l)| l).unwrap_or(local);
        return format!("https://avatars.githubusercontent.com/{login}?s={size}");
    }
    format!("https://avatars.githubusercontent.com/u/e?email={}&s={size}", urlencode_path(&e))
}

pub fn urlencode_path(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn classify(status: StatusCode, headers: &header::HeaderMap, body: &str) -> ApiError {
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
    let message =
        serde_json::from_str::<Value>(body).ok().and_then(|v| v["message"].as_str().map(str::to_string)).unwrap_or_else(|| body.chars().take(200).collect());
    if let Some(sso) = h("x-github-sso") {
        if let Some(url) = sso.split("url=").nth(1) {
            return ApiError::SsoRequired { url: url.trim().to_string() };
        }
    }
    match status {
        StatusCode::UNAUTHORIZED => ApiError::Unauthorized,
        StatusCode::NOT_FOUND => ApiError::NotFound,
        StatusCode::TOO_MANY_REQUESTS => ApiError::RateLimited { reset_at: h("x-ratelimit-reset").and_then(|s| s.parse().ok()).unwrap_or(0) },
        StatusCode::FORBIDDEN => {
            if h("x-ratelimit-remaining").as_deref() == Some("0") || message.to_lowercase().contains("rate limit") {
                ApiError::RateLimited { reset_at: h("x-ratelimit-reset").and_then(|s| s.parse().ok()).unwrap_or(0) }
            } else {
                ApiError::Forbidden(message)
            }
        }
        s => ApiError::Other { status: s.as_u16(), message },
    }
}

pub fn parse_device_code(v: &Value, status: u16) -> Result<DeviceCode> {
    if let Some(err) = v["error"].as_str() {
        let desc = v["error_description"].as_str().filter(|s| !s.is_empty()).unwrap_or(err);
        return Err(ApiError::Other { status, message: desc.to_string() });
    }
    serde_json::from_value(v.clone()).map_err(|e| ApiError::Network(format!("unexpected device code response: {e}")))
}

pub fn parse_device_poll(v: &Value) -> DevicePoll {
    if let Some(t) = v["access_token"].as_str() {
        return DevicePoll::Token(t.to_string());
    }
    match v["error"].as_str() {
        Some("authorization_pending") => DevicePoll::Pending,
        Some("slow_down") => DevicePoll::SlowDown(v["interval"].as_u64().unwrap_or(10)),
        Some("expired_token") => DevicePoll::Expired,
        Some("access_denied") => DevicePoll::Denied,
        Some(err) => {
            let desc = v["error_description"].as_str().filter(|s| !s.is_empty()).unwrap_or(err);
            DevicePoll::Error(desc.to_string())
        }
        None => DevicePoll::Error("Unexpected response from GitHub while checking sign-in.".into()),
    }
}

fn check_state(s: &str) -> CheckState {
    match s {
        "SUCCESS" => CheckState::Success,
        "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" | "CANCELLED" => CheckState::Failure,
        "ERROR" => CheckState::Error,
        "NEUTRAL" => CheckState::Neutral,
        "SKIPPED" | "STALE" => CheckState::Skipped,
        _ => CheckState::Pending,
    }
}

pub fn parse_pr(n: &Value) -> PullRequest {
    let s = |v: &Value| v.as_str().map(str::to_string);
    let rollup = &n["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
    let mut checks = Vec::new();
    for c in rollup["contexts"]["nodes"].as_array().into_iter().flatten() {
        match c["__typename"].as_str() {
            Some("CheckRun") => {
                let state = match (c["status"].as_str(), c["conclusion"].as_str()) {
                    (Some("COMPLETED"), Some(concl)) => check_state(concl),
                    _ => CheckState::Pending,
                };
                checks.push(Check {
                    name: s(&c["name"]).unwrap_or_default(),
                    state,
                    details_url: s(&c["detailsUrl"]),
                    started_at: s(&c["startedAt"]),
                    completed_at: s(&c["completedAt"]),
                    workflow_run_id: c["checkSuite"]["workflowRun"]["databaseId"].as_u64(),
                    check_suite_id: c["checkSuite"]["databaseId"].as_u64(),
                    app: s(&c["checkSuite"]["app"]["name"]),
                });
            }
            Some("StatusContext") => checks.push(Check {
                name: s(&c["context"]).unwrap_or_default(),
                state: check_state(c["state"].as_str().unwrap_or("PENDING")),
                details_url: s(&c["targetUrl"]),
                started_at: s(&c["createdAt"]),
                completed_at: None,
                workflow_run_id: None,
                check_suite_id: None,
                app: None,
            }),
            _ => {}
        }
    }
    let head_repo = s(&n["headRepository"]["nameWithOwner"]);
    PullRequest {
        number: n["number"].as_u64().unwrap_or(0),
        title: s(&n["title"]).unwrap_or_default(),
        url: s(&n["url"]).unwrap_or_default(),
        is_draft: n["isDraft"].as_bool().unwrap_or(false),
        author: s(&n["author"]["login"]),
        author_avatar: s(&n["author"]["avatarUrl"]),
        created_at: s(&n["createdAt"]).unwrap_or_default(),
        updated_at: s(&n["updatedAt"]).unwrap_or_default(),
        review_decision: s(&n["reviewDecision"]),
        head_ref: s(&n["headRefName"]).unwrap_or_default(),
        base_ref: s(&n["baseRefName"]).unwrap_or_default(),
        head_repo_clone_url: s(&n["headRepository"]["url"]).map(|u| format!("{u}.git")),
        head_repo_ssh_url: s(&n["headRepository"]["sshUrl"]),
        head_repo,
        head_owner: s(&n["headRepositoryOwner"]["login"]),
        is_cross_repository: n["isCrossRepository"].as_bool().unwrap_or(false),
        maintainer_can_modify: n["maintainerCanModify"].as_bool().unwrap_or(false),
        head_oid: s(&n["headRefOid"]),
        checks_state: rollup["state"].as_str().map(check_state),
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pr_nodes() {
        let n = json!({
            "number": 12, "title": "Fix", "url": "https://github.com/o/r/pull/12", "isDraft": true,
            "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-02T00:00:00Z", "reviewDecision": "APPROVED",
            "author": {"login": "me", "avatarUrl": "https://avatars.githubusercontent.com/u/1"},
            "headRefName": "feature", "baseRefName": "main", "headRefOid": "abc",
            "headRepository": {"nameWithOwner": "fork/r", "url": "https://github.com/fork/r", "sshUrl": "git@github.com:fork/r.git"},
            "headRepositoryOwner": {"login": "fork"}, "isCrossRepository": true, "maintainerCanModify": true,
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE", "contexts": {"nodes": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "FAILURE",
                 "detailsUrl": "https://x", "startedAt": "a", "completedAt": "b",
                 "checkSuite": {"databaseId": 5, "app": {"name": "GitHub Actions"}, "workflowRun": {"databaseId": 99}}},
                {"__typename": "StatusContext", "context": "ci/legacy", "state": "SUCCESS", "targetUrl": null, "createdAt": "c"}
            ]}}}}]}
        });
        let pr = parse_pr(&n);
        assert_eq!(pr.number, 12);
        assert!(pr.is_draft && pr.is_cross_repository);
        assert_eq!(pr.head_repo.as_deref(), Some("fork/r"));
        assert_eq!(pr.head_repo_clone_url.as_deref(), Some("https://github.com/fork/r.git"));
        assert_eq!(pr.checks_state, Some(CheckState::Failure));
        assert_eq!(pr.checks.len(), 2);
        assert_eq!(pr.checks[0].workflow_run_id, Some(99));
        assert_eq!(pr.checks[1].state, CheckState::Success);
        // A deleted fork has no head repository.
        let mut n2 = n.clone();
        n2["headRepository"] = Value::Null;
        assert_eq!(parse_pr(&n2).head_repo, None);
    }

    #[test]
    fn classifies_errors() {
        let mut h = header::HeaderMap::new();
        h.insert("x-ratelimit-remaining", "0".parse().unwrap());
        h.insert("x-ratelimit-reset", "1700000000".parse().unwrap());
        assert!(matches!(classify(StatusCode::FORBIDDEN, &h, "{}"), ApiError::RateLimited { reset_at: 1700000000 }));
        let mut h = header::HeaderMap::new();
        h.insert("x-github-sso", "required; url=https://github.com/orgs/x/sso?authorization_request=abc".parse().unwrap());
        assert!(matches!(classify(StatusCode::FORBIDDEN, &h, "{}"), ApiError::SsoRequired { url } if url.ends_with("abc")));
        assert!(matches!(classify(StatusCode::UNAUTHORIZED, &header::HeaderMap::new(), ""), ApiError::Unauthorized));
    }

    #[test]
    fn device_poll() {
        assert_eq!(parse_device_poll(&json!({"error": "authorization_pending"})), DevicePoll::Pending);
        assert_eq!(parse_device_poll(&json!({"error": "slow_down", "interval": 15})), DevicePoll::SlowDown(15));
        assert_eq!(parse_device_poll(&json!({"access_token": "gho_x"})), DevicePoll::Token("gho_x".into()));
        assert_eq!(
            parse_device_poll(&json!({"error": "incorrect_client_credentials", "error_description": "The client_id is invalid."})),
            DevicePoll::Error("The client_id is invalid.".into())
        );
        let err = parse_device_code(&json!({"error": "device_flow_disabled", "error_description": "Device flow is not enabled."}), 200).unwrap_err();
        assert!(matches!(err, ApiError::Other { status: 200, message } if message.contains("Device flow is not enabled")));
    }

    #[test]
    fn avatar_urls() {
        assert_eq!(avatar_url_for_email("123+octo@users.noreply.github.com", 64), "https://avatars.githubusercontent.com/octo?s=64");
        assert!(avatar_url_for_email("a@b.com", 64).contains("email=a%40b.com"));
    }
}
