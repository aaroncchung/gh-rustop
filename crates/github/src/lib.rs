//! GitHub REST + GraphQL client (§5.1 `github`, §8.1, F7).
//!
//! GitHub API and OAuth requests use `api.github.com` and `github.com`.
//! Avatar requests use `avatars.githubusercontent.com` (§9.2).

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use reqwest::{StatusCode, Url, header, redirect};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

pub const API: &str = "https://api.github.com";
pub const WEB: &str = "https://github.com";
/// Scopes requested by Device Flow (§8.1). Not `user`.
pub const SCOPES: &str = "repo read:org workflow";

/// gh-rustop's own OAuth App (Device Flow only). A client ID is public; no
/// client secret exists or ships.
const DEFAULT_OAUTH_CLIENT_ID: &str = "Ov23lipFwS3Y1uOo2i6J";

/// The OAuth App client ID: `GH_RUSTOP_OAUTH_CLIENT_ID` at build time, then at
/// runtime, then gh-rustop's own app. Forks can point it at their own app.
pub fn oauth_client_id() -> Option<String> {
    option_env!("GH_RUSTOP_OAUTH_CLIENT_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| std::env::var("GH_RUSTOP_OAUTH_CLIENT_ID").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .or_else(|| Some(DEFAULT_OAUTH_CLIENT_ID.to_string()))
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ApiError {
    #[error("network error: {0}")]
    Network(String),
    #[error("sign-in expired or the token was revoked")]
    Unauthorized,
    #[error("GitHub's API rate limit was reached")]
    /// `reset_at` is the earliest retry time in Unix seconds, or zero if unknown.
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

impl ApiError {
    /// Time remaining before the rate-limited request can be retried, if GitHub supplied a deadline.
    pub fn retry_after(&self) -> Option<Duration> {
        match *self {
            Self::RateLimited { reset_at } if reset_at > 0 => Some(Duration::from_secs(reset_at.saturating_sub(unix_now()).max(0) as u64)),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ApiError>;

#[derive(Clone)]
pub struct GitHub {
    http: reqwest::Client,
    /// Unauthenticated client for public release-asset downloads, allowing
    /// HTTPS redirects strictly to GitHub's release asset CDN hosts.
    download_http: reqwest::Client,
    token: Option<String>,
    api: String,
    web: String,
    /// Loopback test server origin set only via [`Self::with_api_base`].
    test_origin: Option<String>,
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

/// Access token and optional expiry/refresh metadata returned by GitHub OAuth.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthToken {
    pub access_token: String,
    /// Seconds until `access_token` expires, if GitHub issued an expiring token.
    pub expires_in: Option<u64>,
    /// Single-use rotated refresh token (`ghr_...`), if issued.
    pub refresh_token: Option<String>,
    /// Seconds until `refresh_token` expires, if issued.
    pub refresh_token_expires_in: Option<u64>,
}

impl OAuthToken {
    pub fn plain(access_token: impl Into<String>) -> Self {
        Self { access_token: access_token.into(), expires_in: None, refresh_token: None, refresh_token_expires_in: None }
    }
}

impl std::fmt::Debug for OAuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthToken")
            .field("expires_in", &self.expires_in)
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("refresh_token_expires_in", &self.refresh_token_expires_in)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePoll {
    Pending,
    SlowDown(u64),
    Token(OAuthToken),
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
    /// The check rollup could not be read (e.g. the token lacks Checks or
    /// Actions read access). Never treated as passing.
    Unknown,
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
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub html_url: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

/// Outcome of streaming a release asset to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedFile {
    pub bytes: u64,
    pub sha256: String,
}

pub enum Conditional<T> {
    NotModified,
    Fresh { value: T, etag: Option<String> },
}

const MAX_REDIRECTS: usize = 5;
/// 3,000 repositories. Past this the clone list is truncated rather than failed (R-112).
const MAX_REPOSITORY_PAGES: usize = 30;
/// 2,000 open pull requests, most recently updated first. Past this the list is
/// truncated rather than failed so very large repositories still show PRs (R-112).
const MAX_PR_PAGES: usize = 20;
/// 1,000 checks on one pull request. Exceeding this stays an error so a failing
/// check past the cap is never hidden.
const MAX_CHECK_PAGES: usize = 10;
/// Path segments of per-PR check data. GraphQL errors confined under these
/// (e.g. a fine-grained token without Checks/Actions read) leave the PR list
/// usable; the affected PRs' checks are reported as unknown (R-113).
const CHECK_PATH_SEGMENTS: [&str; 4] = ["commits", "statusCheckRollup", "checkSuite", "workflowRun"];
/// Marker set by `graphql_data` on a PR node whose check rollup failed to load.
const CHECKS_UNAVAILABLE: &str = "__ghRustopChecksUnavailable";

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
        commits(last: 1) { nodes { commit { statusCheckRollup {
          id state
          contexts(first: 100) { ...CheckContexts }
        } } } }
      }
    }
  }
}"#;

const CHECKS_QUERY: &str = r#"
query($id: ID!, $cursor: String!) {
  node(id: $id) {
    ... on StatusCheckRollup { contexts(first: 100, after: $cursor) { ...CheckContexts } }
  }
}"#;

const CHECK_CONTEXTS: &str = r#"
fragment CheckContexts on StatusCheckRollupContextConnection {
  pageInfo { hasNextPage endCursor }
  nodes {
    __typename
    ... on CheckRun { name status conclusion detailsUrl startedAt completedAt
      checkSuite { databaseId app { name } workflowRun { databaseId } } }
    ... on StatusContext { context state targetUrl createdAt }
  }
}"#;

fn github_url(url: &Url) -> bool {
    url.scheme() == "https"
        && matches!(url.host_str(), Some("github.com" | "api.github.com" | "uploads.github.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn check_redirect(destination: &Url, previous: &[Url]) -> std::result::Result<(), &'static str> {
    if previous.len() > MAX_REDIRECTS {
        return Err("GitHub redirect limit exceeded");
    }
    if !github_url(destination) {
        return Err("GitHub redirect destination is outside the HTTPS host allowlist");
    }
    // reqwest's redirect policy sees URLs and status codes, but has no request method.
    // Limit every redirect to its original origin so a POST body cannot be replayed off-host.
    if previous.first().is_some_and(|origin| origin.origin() != destination.origin()) {
        return Err("GitHub redirect changed origin");
    }
    Ok(())
}

fn release_download_url(url: &Url) -> bool {
    url.scheme() == "https"
        && matches!(url.host_str(), Some("github.com" | "objects.githubusercontent.com" | "release-assets.githubusercontent.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn check_release_redirect(destination: &Url, previous: &[Url], test_origin: Option<&str>) -> std::result::Result<(), &'static str> {
    if previous.len() > MAX_REDIRECTS {
        return Err("GitHub release download redirect limit exceeded");
    }
    if let Some(origin) = test_origin {
        if destination.origin().ascii_serialization() == origin {
            return Ok(());
        }
    }
    if !release_download_url(destination) {
        return Err("GitHub release download redirect is outside the HTTPS host allowlist");
    }
    Ok(())
}

/// Checks that a release asset URL belongs to `https://github.com/{owner}/{repo}/releases/download/...`
/// (or the loopback test server when [`GitHub::with_api_base`] is active).
pub fn validate_release_asset_url(url_str: &str, owner: &str, repo: &str) -> Result<Url> {
    validate_release_asset_url_with_test(url_str, owner, repo, None)
}

fn validate_release_asset_url_with_test(url_str: &str, owner: &str, repo: &str, test_origin: Option<&str>) -> Result<Url> {
    let url = Url::parse(url_str).map_err(|_| ApiError::Forbidden("invalid release asset URL".into()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ApiError::Forbidden("release asset URL must not contain credentials".into()));
    }
    if let Some(origin) = test_origin {
        if url.origin().ascii_serialization() == origin {
            return Ok(url);
        }
    }
    if url.scheme() != "https" || url.host_str() != Some("github.com") || url.port().is_some() {
        return Err(ApiError::Forbidden("release asset URL must use https://github.com".into()));
    }
    let segments: Vec<&str> = url.path_segments().map(|s| s.collect()).unwrap_or_default();
    if segments.len() < 6
        || !segments[0].eq_ignore_ascii_case(owner)
        || !segments[1].eq_ignore_ascii_case(repo)
        || segments[2] != "releases"
        || segments[3] != "download"
        || segments.iter().any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return Err(ApiError::Forbidden("release asset URL does not match the release repository".into()));
    }
    Ok(url)
}

fn build_download_client(test_origin: Option<String>) -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("gh-rustop/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .redirect(redirect::Policy::custom(move |attempt| match check_release_redirect(attempt.url(), attempt.previous(), test_origin.as_deref()) {
            Ok(()) => attempt.follow(),
            Err(error) => attempt.error(error),
        }))
        .build()
        .expect("download http client")
}

fn loopback_origin(base: &str) -> Option<String> {
    let url = Url::parse(base).ok()?;
    let is_loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    (url.scheme() == "http" && is_loopback).then(|| url.origin().ascii_serialization())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn net(e: reqwest::Error) -> ApiError {
    ApiError::Network(e.without_url().to_string())
}

impl GitHub {
    pub fn new(token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(concat!("gh-rustop/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .redirect(redirect::Policy::custom(|attempt| match check_redirect(attempt.url(), attempt.previous()) {
                Ok(()) => attempt.follow(),
                Err(error) => attempt.error(error),
            }))
            .build()
            .expect("http client");
        Self { http, download_http: build_download_client(None), token, api: API.into(), web: WEB.into(), test_origin: None }
    }

    /// For tests against a local server.
    pub fn with_api_base(mut self, base: &str) -> Self {
        let base = base.trim_end_matches('/').to_string();
        self.api = base.clone();
        self.web = base;
        self.test_origin = loopback_origin(&self.api);
        self.download_http = build_download_client(self.test_origin.clone());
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
            .post(format!("{}/login/device/code", self.web))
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
            .post(format!("{}/login/oauth/access_token", self.web))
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

    /// Exchanges a Device Flow refresh token (`ghr_...`) for a fresh access
    /// token (and rotated refresh token). `client_secret` is omitted for
    /// tokens originally issued via the OAuth Device Flow.
    pub async fn refresh_access_token(&self, client_id: &str, refresh_token: &str) -> Result<OAuthToken> {
        let resp = self
            .http
            .post(format!("{}/login/oauth/access_token", self.web))
            .header(header::ACCEPT, "application/json")
            .json(&json!({
                "client_id": client_id,
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
            }))
            .send()
            .await
            .map_err(net)?;
        let status = resp.status();
        if status.is_success() {
            let v: Value = resp.json().await.map_err(net)?;
            return parse_refresh_token(&v, status.as_u16());
        }
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();
        if status == StatusCode::BAD_REQUEST
            && let Ok(v) = serde_json::from_str::<Value>(&body)
            && v["error"].is_string()
        {
            return parse_refresh_token(&v, status.as_u16());
        }
        Err(classify(status, &headers, &body))
    }

    /// Checks a token (Device Flow or a pasted PAT) with `GET /user`.
    pub async fn user(&self) -> Result<User> {
        self.get_json("/user").await
    }

    // ------------------------------------------------------------- repos

    /// Your repos and your organisations' repos, for the clone list (F1).
    pub async fn repositories(&self) -> Result<Vec<Repository>> {
        repository_pages(|path| async move {
            let resp = Self::check(self.req(reqwest::Method::GET, &path).send().await.map_err(net)?).await?;
            let url = resp.url().clone();
            let next = next_link(resp.headers(), &url)?;
            Ok((url, next, resp.json::<Vec<Repository>>().await.map_err(net)?))
        })
        .await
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

    /// Open PRs with draft, review and check data, including all pages of check contexts.
    pub async fn pull_requests(&self, owner: &str, repo: &str) -> Result<Vec<PullRequest>> {
        pull_request_pages(owner, repo, |query, vars| self.graphql(query, vars)).await
    }

    async fn graphql(&self, query: &str, variables: Value) -> Result<Value> {
        let body = json!({ "query": format!("{query}\n{CHECK_CONTEXTS}"), "variables": variables });
        let resp = Self::check(self.req(reqwest::Method::POST, "/graphql").json(&body).send().await.map_err(net)?).await?;
        let headers = resp.headers().clone();
        graphql_data(resp.json().await.map_err(net)?, &headers)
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

    /// Downloads a small text release asset (such as `SHA256SUMS-*.txt`) over
    /// HTTPS without sending credentials, enforcing a strict size cap.
    pub async fn download_release_text(&self, url: &str, owner: &str, repo: &str, max_bytes: u64) -> Result<String> {
        let url = validate_release_asset_url_with_test(url, owner, repo, self.test_origin.as_deref())?;
        let mut resp = Self::check(self.download_http.get(url).send().await.map_err(net)?).await?;
        if resp.content_length().is_some_and(|n| n > max_bytes) {
            return Err(ApiError::Network(format!("release checksum file exceeds {} byte limit", max_bytes)));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(net)? {
            if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
                return Err(ApiError::Network(format!("release checksum file exceeds {} byte limit", max_bytes)));
            }
            buf.extend_from_slice(&chunk);
        }
        String::from_utf8(buf).map_err(|_| ApiError::Network("release checksum file is not valid UTF-8".into()))
    }

    /// Streams a release package asset to `dest`, hashing it with SHA-256 on
    /// the fly and reporting `(downloaded_bytes, total_bytes)`. Removes `dest`
    /// if the transfer fails or exceeds `max_bytes`.
    pub async fn download_release_file(
        &self,
        url: &str,
        owner: &str,
        repo: &str,
        dest: &Path,
        max_bytes: u64,
        mut on_progress: impl FnMut(u64, Option<u64>),
    ) -> Result<DownloadedFile> {
        let url = validate_release_asset_url_with_test(url, owner, repo, self.test_origin.as_deref())?;
        let mut resp = Self::check(self.download_http.get(url).send().await.map_err(net)?).await?;
        let total = resp.content_length();
        if total.is_some_and(|n| n > max_bytes) {
            return Err(ApiError::Network(format!("release package exceeds {} byte limit", max_bytes)));
        }
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
        }
        let mut file = opts.open(dest).await.map_err(|e| ApiError::Network(format!("couldn't create {}: {e}", dest.display())))?;
        let mut hasher = Sha256::new();
        let mut written: u64 = 0;
        let result: Result<()> = async {
            while let Some(chunk) = resp.chunk().await.map_err(net)? {
                let next = written.saturating_add(chunk.len() as u64);
                if next > max_bytes {
                    return Err(ApiError::Network(format!("release package exceeds {} byte limit", max_bytes)));
                }
                hasher.update(&chunk);
                file.write_all(&chunk).await.map_err(|e| ApiError::Network(format!("couldn't write update file: {e}")))?;
                written = next;
                on_progress(written, total);
            }
            file.flush().await.map_err(|e| ApiError::Network(format!("couldn't flush update file: {e}")))?;
            file.sync_all().await.map_err(|e| ApiError::Network(format!("couldn't sync update file: {e}")))?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(err) = result {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(err);
        }
        Ok(DownloadedFile { bytes: written, sha256: hex_lower(&hasher.finalize()) })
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

fn header_value<'a>(headers: &'a header::HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

fn retry_after_seconds(headers: &header::HeaderMap) -> Option<i64> {
    let seconds: u64 = header_value(headers, "retry-after")?.parse().ok()?;
    i64::try_from(seconds).ok()
}

fn rate_limit_reset_header(headers: &header::HeaderMap) -> Option<i64> {
    header_value(headers, "x-ratelimit-reset")?.parse().ok().filter(|reset| *reset > 0)
}

fn rate_limit_reset_at(status: StatusCode, headers: &header::HeaderMap, now: i64) -> i64 {
    let retry_at = retry_after_seconds(headers).map(|seconds| now.saturating_add(seconds));
    let exhausted = header_value(headers, "x-ratelimit-remaining") == Some("0");
    let rejected = matches!(status, StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS);
    let quota_reset = if exhausted || (rejected && retry_at.is_none()) { rate_limit_reset_header(headers) } else { None };
    retry_at.max(quota_reset).unwrap_or(0)
}

pub fn classify(status: StatusCode, headers: &header::HeaderMap, body: &str) -> ApiError {
    let message =
        serde_json::from_str::<Value>(body).ok().and_then(|v| v["message"].as_str().map(str::to_string)).unwrap_or_else(|| body.chars().take(200).collect());
    if let Some(sso) = header_value(headers, "x-github-sso") {
        if let Some((_, url)) = sso.split_once("url=") {
            return ApiError::SsoRequired { url: url.trim().to_string() };
        }
    }
    let remaining = header_value(headers, "x-ratelimit-remaining");
    let rate_limited = status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && (remaining == Some("0")
                || retry_after_seconds(headers).is_some()
                || (remaining.is_none() && rate_limit_reset_header(headers).is_some())
                || message.to_ascii_lowercase().contains("rate limit")));
    if rate_limited {
        return ApiError::RateLimited { reset_at: rate_limit_reset_at(status, headers, unix_now()) };
    }
    match status {
        StatusCode::UNAUTHORIZED => ApiError::Unauthorized,
        StatusCode::NOT_FOUND => ApiError::NotFound,
        StatusCode::FORBIDDEN => ApiError::Forbidden(message),
        s => ApiError::Other { status: s.as_u16(), message },
    }
}

fn incomplete(resource: &str, reason: &str) -> ApiError {
    ApiError::Other { status: 200, message: format!("Incomplete {resource}: {reason}") }
}

// Link targets can contain commas, and quoted parameters can contain either delimiter.
fn split_link_fields(value: &str, separator: char) -> impl Iterator<Item = &str> {
    let (mut target, mut quoted, mut escaped) = (false, false, false);
    value.split(move |ch| {
        if target {
            target = ch != '>';
        } else if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
        } else {
            match ch {
                '<' => target = true,
                '"' => quoted = true,
                ch if ch == separator => return true,
                _ => {}
            }
        }
        false
    })
}

fn next_link(headers: &header::HeaderMap, base: &Url) -> Result<Option<Url>> {
    let mut next = None;
    for value in headers.get_all(header::LINK) {
        let invalid_link = || incomplete("repositories", "invalid Link header");
        let value = value.to_str().map_err(|_| invalid_link())?;
        for link in split_link_fields(value, ',').map(str::trim).filter(|link| !link.is_empty()) {
            let (target, params) = link.strip_prefix('<').and_then(|link| link.split_once('>')).ok_or_else(invalid_link)?;
            let is_next = split_link_fields(params, ';').filter_map(|param| param.split_once('=')).any(|(name, value)| {
                name.trim().eq_ignore_ascii_case("rel") && value.trim().trim_matches('"').split_ascii_whitespace().any(|rel| rel.eq_ignore_ascii_case("next"))
            });
            if is_next {
                let url = base.join(target).map_err(|_| invalid_link())?;
                if !github_url(&url) || url.origin() != base.origin() {
                    return Err(incomplete("repositories", "pagination link changed origin or was outside the HTTPS host allowlist"));
                }
                if next.replace(url).is_some() {
                    return Err(incomplete("repositories", "GitHub returned multiple next links"));
                }
            }
        }
    }
    Ok(next)
}

fn graphql_data(mut response: Value, headers: &header::HeaderMap) -> Result<Value> {
    let errors = response["errors"].as_array().filter(|errors| !errors.is_empty()).cloned().unwrap_or_default();
    if !errors.is_empty()
        && errors.iter().all(|error| {
            error["type"] == "RATE_LIMITED"
                || (retry_after_seconds(headers).is_some()
                    && error["message"].as_str().is_some_and(|message| message.to_ascii_lowercase().contains("rate limit")))
        })
    {
        return Err(ApiError::RateLimited { reset_at: rate_limit_reset_at(StatusCode::OK, headers, unix_now()) });
    }
    let mut data = match response.get_mut("data") {
        Some(data) if data.is_object() => data.take(),
        _ if !errors.is_empty() => return Err(graphql_error(&errors)),
        _ => return Err(ApiError::Other { status: 200, message: "GraphQL response is missing data".into() }),
    };
    // R-113: only errors confined to nested per-PR check data are tolerated;
    // anything touching the repository, the PR connection, its page info or
    // nodes, or without a path, fails the whole request.
    if errors.iter().any(|error| check_error_path(error).is_none()) {
        return Err(graphql_error(&errors));
    }
    for error in &errors {
        let Some(path) = check_error_path(error) else { continue };
        // A checkSuite/workflowRun error only loses rerun metadata; the
        // check's own state is still present.
        if path.iter().any(|seg| matches!(seg.as_str(), Some("checkSuite" | "workflowRun"))) {
            continue;
        }
        let Some(at) = path.iter().position(|seg| seg.as_str() == Some("commits")) else { continue };
        if let Some(pr) = path[..at].iter().try_fold(&mut data, |v, seg| match seg {
            Value::String(key) => v.get_mut(key.as_str()),
            Value::Number(n) => n.as_u64().and_then(|i| v.get_mut(i as usize)),
            _ => None,
        }) && let Some(pr) = pr.as_object_mut()
        {
            pr.insert(CHECKS_UNAVAILABLE.into(), Value::Bool(true));
        }
    }
    Ok(data)
}

/// The error's path if it lies strictly under per-PR check data.
fn check_error_path(error: &Value) -> Option<&Vec<Value>> {
    error["path"].as_array().filter(|path| path.iter().any(|seg| seg.as_str().is_some_and(|seg| CHECK_PATH_SEGMENTS.contains(&seg))))
}

fn graphql_error(errors: &[Value]) -> ApiError {
    let message = errors.iter().find_map(|error| error["message"].as_str()).unwrap_or("unknown error");
    ApiError::Other { status: 200, message: format!("GraphQL error: {message}") }
}

fn graphql_page<'a>(connection: &'a Value, resource: &str, cursors: &mut HashSet<String>) -> Result<(&'a [Value], Option<String>)> {
    let nodes = connection["nodes"].as_array().ok_or_else(|| incomplete(resource, "GitHub omitted the page nodes"))?;
    let next = match connection["pageInfo"]["hasNextPage"].as_bool() {
        Some(false) => None,
        Some(true) => {
            let cursor = connection["pageInfo"]["endCursor"]
                .as_str()
                .filter(|cursor| !cursor.is_empty())
                .ok_or_else(|| incomplete(resource, "GitHub omitted the next cursor"))?;
            if !cursors.insert(cursor.to_string()) {
                return Err(incomplete(resource, "GitHub repeated a page cursor"));
            }
            Some(cursor.to_string())
        }
        None => return Err(incomplete(resource, "GitHub omitted pagination information")),
    };
    Ok((nodes, next))
}

async fn pull_request_pages<F>(owner: &str, repo: &str, mut graphql: impl FnMut(&'static str, Value) -> F) -> Result<Vec<PullRequest>>
where
    F: Future<Output = Result<Value>>,
{
    let mut out = Vec::new();
    let mut cursors = HashSet::new();
    let mut cursor = None;
    for _ in 0..MAX_PR_PAGES {
        let data = graphql(PR_QUERY, json!({ "owner": owner, "name": repo, "cursor": cursor })).await?;
        let (nodes, next) = graphql_page(&data["repository"]["pullRequests"], "pull requests", &mut cursors)?;
        for node in nodes {
            let mut pr = parse_pr(node);
            if pr.checks_state != Some(CheckState::Unknown) {
                more_checks(pr_rollup(node), &mut pr, &mut graphql).await?;
            }
            out.push(pr);
        }
        let Some(next) = next else { return Ok(out) };
        cursor = Some(next);
    }
    // R-112: very large repositories (e.g. nixpkgs) keep the most recently
    // updated PRs instead of failing the whole list.
    Ok(out)
}

async fn repository_pages<F>(mut fetch: impl FnMut(String) -> F) -> Result<Vec<Repository>>
where
    F: Future<Output = Result<(Url, Option<Url>, Vec<Repository>)>>,
{
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut path = "/user/repos?per_page=100&sort=pushed&affiliation=owner,collaborator,organization_member".to_string();
    for _ in 0..MAX_REPOSITORY_PAGES {
        let (url, next, page) = fetch(path).await?;
        if !seen.insert(url) {
            return Err(incomplete("repositories", "GitHub repeated a page URL"));
        }
        out.extend(page);
        let Some(next) = next else { return Ok(out) };
        if seen.contains(&next) {
            return Err(incomplete("repositories", "GitHub repeated a page URL"));
        }
        path = next.into();
    }
    // R-112: large accounts keep the most recently pushed repositories
    // instead of failing the clone list.
    Ok(out)
}

async fn more_checks<F>(rollup: &Value, pr: &mut PullRequest, graphql: &mut impl FnMut(&'static str, Value) -> F) -> Result<()>
where
    F: Future<Output = Result<Value>>,
{
    if rollup.is_null() {
        return Ok(());
    }
    let label = format!("checks for pull request #{}", pr.number);
    let mut cursors = HashSet::new();
    let (_, mut next) = graphql_page(&rollup["contexts"], &label, &mut cursors)?;
    for _ in 1..MAX_CHECK_PAGES {
        let Some(cursor) = next else { return Ok(()) };
        let id = rollup["id"].as_str().ok_or_else(|| incomplete(&label, "GitHub omitted the check rollup ID"))?;
        let data = graphql(CHECKS_QUERY, json!({ "id": id, "cursor": cursor })).await?;
        let (nodes, cursor) = graphql_page(&data["node"]["contexts"], &label, &mut cursors)?;
        pr.checks.extend(parse_checks(nodes));
        next = cursor;
    }
    if next.is_some() {
        return Err(incomplete(&label, "page limit reached"));
    }
    Ok(())
}

pub fn parse_device_code(v: &Value, status: u16) -> Result<DeviceCode> {
    if let Some(err) = v["error"].as_str() {
        let desc = v["error_description"].as_str().filter(|s| !s.is_empty()).unwrap_or(err);
        return Err(ApiError::Other { status, message: desc.to_string() });
    }
    serde_json::from_value(v.clone()).map_err(|e| ApiError::Network(format!("unexpected device code response: {e}")))
}

pub fn parse_oauth_token(v: &Value) -> Option<OAuthToken> {
    let access_token = v["access_token"].as_str().filter(|s| !s.is_empty())?.to_string();
    Some(OAuthToken {
        access_token,
        expires_in: v["expires_in"].as_u64(),
        refresh_token: v["refresh_token"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
        refresh_token_expires_in: v["refresh_token_expires_in"].as_u64(),
    })
}

pub fn parse_device_poll(v: &Value) -> DevicePoll {
    if let Some(tok) = parse_oauth_token(v) {
        return DevicePoll::Token(tok);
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

pub fn parse_refresh_token(v: &Value, status: u16) -> Result<OAuthToken> {
    if let Some(tok) = parse_oauth_token(v) {
        return Ok(tok);
    }
    match v["error"].as_str() {
        Some("bad_refresh_token" | "invalid_grant" | "expired_token" | "access_denied") => Err(ApiError::Unauthorized),
        Some("slow_down") => {
            let wait = v["interval"].as_u64().unwrap_or(10);
            Err(ApiError::RateLimited { reset_at: unix_now().saturating_add(i64::try_from(wait).unwrap_or(10)) })
        }
        Some(err) => {
            let desc = v["error_description"].as_str().filter(|s| !s.is_empty()).unwrap_or(err);
            Err(ApiError::Other { status, message: desc.to_string() })
        }
        None => Err(ApiError::Other { status, message: "Unexpected response from GitHub while refreshing sign-in.".into() }),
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

fn pr_rollup(pr: &Value) -> &Value {
    &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]
}

fn parse_checks(nodes: &[Value]) -> Vec<Check> {
    let s = |v: &Value| v.as_str().map(str::to_string);
    let mut checks = Vec::new();
    for c in nodes {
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
    checks
}

pub fn parse_pr(n: &Value) -> PullRequest {
    let s = |v: &Value| v.as_str().map(str::to_string);
    let rollup = pr_rollup(n);
    let checks = rollup["contexts"]["nodes"].as_array().map_or_else(Vec::new, |nodes| parse_checks(nodes));
    let head_repo = s(&n["headRepository"]["nameWithOwner"]);
    let checks_state = if n[CHECKS_UNAVAILABLE] == true { Some(CheckState::Unknown) } else { rollup["state"].as_str().map(check_state) };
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
        checks_state,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_allow_https_on_the_original_github_origin() {
        for host in ["github.com", "api.github.com", "uploads.github.com"] {
            let previous = Url::parse(&format!("https://{host}/old")).unwrap();
            let next = previous.join("/new").unwrap();
            assert_eq!(check_redirect(&next, &[previous]), Ok(()));
        }
    }

    #[test]
    fn redirects_reject_downgrades_and_unlisted_destinations() {
        let previous = [Url::parse(API).unwrap()];
        for url in [
            "http://api.github.com/next",
            "https://evil.com/next",
            "https://github.com.evil.com/next",
            "https://avatars.githubusercontent.com/next",
            "https://api.github.com:8443/next",
            "https://user@api.github.com/next",
        ] {
            assert!(check_redirect(&Url::parse(url).unwrap(), &previous).is_err(), "accepted {url}");
        }
    }

    #[test]
    fn redirects_prevent_cross_host_post_replay() {
        let origin = Url::parse("https://github.com/login/oauth/access_token").unwrap();
        let destination = Url::parse("https://api.github.com/next").unwrap();
        assert!(github_url(&destination));
        assert_eq!(check_redirect(&destination, &[origin]), Err("GitHub redirect changed origin"));
    }

    #[test]
    fn redirects_allow_five_hops() {
        let previous = vec![Url::parse(API).unwrap(); MAX_REDIRECTS + 1];
        let next = Url::parse("https://api.github.com/next").unwrap();
        assert_eq!(check_redirect(&next, &previous[..MAX_REDIRECTS]), Ok(()));
        assert_eq!(check_redirect(&next, &previous), Err("GitHub redirect limit exceeded"));
    }

    #[test]
    fn reads_next_link_from_rest_pagination_headers() {
        let base = Url::parse("https://api.github.com/user/repos?page=1").unwrap();
        let mut headers = header::HeaderMap::new();
        assert_eq!(next_link(&headers, &base).unwrap(), None);

        headers.append(header::LINK, header::HeaderValue::from_static(r#"<https://api.github.com/user/repos?page=1>; rel="prev""#));
        headers.append(
            header::LINK,
            header::HeaderValue::from_static(
                r#"<?page=2&affiliation=owner,collaborator>; title="contains , ; and \""; rel="alternate next", <?page=3>; rel="last""#,
            ),
        );
        assert_eq!(next_link(&headers, &base).unwrap(), Some(base.join("?page=2&affiliation=owner,collaborator").unwrap()));
    }

    #[test]
    fn rejects_unsafe_or_ambiguous_rest_next_links() {
        let base = Url::parse(API).unwrap();
        for link in [
            r#"<http://api.github.com/user/repos?page=2>; rel="next""#,
            r#"<https://evil.com/user/repos?page=2>; rel="next""#,
            r#"<https://github.com.evil.com/user/repos?page=2>; rel="next""#,
            r#"<https://github.com/user/repos?page=2>; rel="next""#,
            r#"<?page=2>; rel="next", <?page=3>; rel="next""#,
            r#"<?page=2; rel="next""#,
        ] {
            let mut headers = header::HeaderMap::new();
            headers.insert(header::LINK, header::HeaderValue::from_static(link));
            assert!(next_link(&headers, &base).is_err(), "accepted {link}");
        }
    }

    #[test]
    fn calculates_retry_after_from_rate_limit_headers() {
        let now = 1_700_000_000;
        let mut headers = header::HeaderMap::new();
        headers.insert(header::RETRY_AFTER, header::HeaderValue::from_static("120"));
        assert_eq!(rate_limit_reset_at(StatusCode::TOO_MANY_REQUESTS, &headers, now), now + 120);

        let err = classify(StatusCode::FORBIDDEN, &headers, r#"{"message":"Try again later"}"#);
        assert!(matches!(err, ApiError::RateLimited { .. }));
        assert!(err.retry_after().is_some_and(|delay| delay > Duration::ZERO && delay <= Duration::from_secs(120)));

        headers.insert("x-ratelimit-remaining", header::HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-reset", header::HeaderValue::from_static("1700000240"));
        assert_eq!(rate_limit_reset_at(StatusCode::FORBIDDEN, &headers, now), now + 240);
        headers.remove(header::RETRY_AFTER);
        assert_eq!(rate_limit_reset_at(StatusCode::FORBIDDEN, &headers, now), now + 240);
        headers.remove("x-ratelimit-remaining");
        assert_eq!(rate_limit_reset_at(StatusCode::TOO_MANY_REQUESTS, &headers, now), now + 240);
        assert!(matches!(classify(StatusCode::FORBIDDEN, &headers, "{}"), ApiError::RateLimited { reset_at: 1700000240 }));
    }

    #[test]
    fn ordinary_forbidden_errors_have_no_retry_delay() {
        let mut headers = header::HeaderMap::new();
        let err = classify(StatusCode::FORBIDDEN, &headers, r#"{"message":"Permission denied"}"#);
        assert_eq!(err.retry_after(), None);
        assert!(matches!(err, ApiError::Forbidden(message) if message == "Permission denied"));

        headers.insert("x-ratelimit-remaining", header::HeaderValue::from_static("42"));
        headers.insert("x-ratelimit-reset", header::HeaderValue::from_static("1700000240"));
        assert!(matches!(classify(StatusCode::FORBIDDEN, &headers, "Permission denied"), ApiError::Forbidden(_)));
    }

    #[test]
    fn surfaces_graphql_errors_with_null_or_partial_data() {
        let pr = json!({"number": 42, "commits": {"nodes": [{"commit": {"statusCheckRollup": null}}]}});
        for data in [Value::Null, pull_requests_response(vec![pr], None)["data"].clone(), json!({"node": {"contexts": null}})] {
            let response = json!({"data": data, "errors": [{"message": "Failed to load checks"}]});
            assert!(matches!(
                graphql_data(response, &header::HeaderMap::new()),
                Err(ApiError::Other { status: 200, message }) if message == "GraphQL error: Failed to load checks"
            ));
        }
    }

    #[test]
    fn graphql_rate_limit_errors_keep_the_retry_deadline() {
        let mut headers = header::HeaderMap::new();
        headers.insert("x-ratelimit-remaining", header::HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-reset", header::HeaderValue::from_static("1700000240"));
        let response = json!({"data": {"repository": null}, "errors": [{"type": "RATE_LIMITED", "message": "Limit exceeded"}]});
        assert!(matches!(graphql_data(response, &headers), Err(ApiError::RateLimited { reset_at: 1700000240 })));

        let mut headers = header::HeaderMap::new();
        headers.insert(header::RETRY_AFTER, header::HeaderValue::from_static("120"));
        let response = json!({"data": null, "errors": [{"message": "You have exceeded a secondary rate limit."}]});
        assert!(graphql_data(response, &headers).unwrap_err().retry_after().is_some());
    }

    #[test]
    fn graphql_pages_reject_missing_and_repeated_continuations() {
        let mut cursors = HashSet::new();
        let no_cursor = json!({"nodes": [], "pageInfo": {"hasNextPage": true, "endCursor": null}});
        assert!(graphql_page(&no_cursor, "checks", &mut cursors).is_err());

        let page = connection(vec![], Some("next"));
        assert_eq!(graphql_page(&page, "checks", &mut cursors).unwrap().1.as_deref(), Some("next"));
        assert!(graphql_page(&page, "checks", &mut cursors).is_err());
        assert!(graphql_page(&json!({"nodes": []}), "checks", &mut cursors).is_err());
    }

    fn connection(nodes: Vec<Value>, next: Option<&str>) -> Value {
        json!({"nodes": nodes, "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next}})
    }

    fn pull_requests_response(nodes: Vec<Value>, next: Option<&str>) -> Value {
        json!({"data": {"repository": {"pullRequests": connection(nodes, next)}}})
    }

    fn graphql_fixture(mut replies: impl Iterator<Item = (Value, Value)>) -> impl FnMut(&'static str, Value) -> std::future::Ready<Result<Value>> {
        move |query, vars| {
            let (expected_vars, response) = replies.next().expect("unexpected GraphQL request");
            let expected_query = if expected_vars.get("id").is_some() { CHECKS_QUERY } else { PR_QUERY };
            assert_eq!(query, expected_query);
            assert_eq!(vars, expected_vars);
            std::future::ready(graphql_data(response, &header::HeaderMap::new()))
        }
    }

    #[test]
    fn pull_requests_can_run_on_the_controller_executor() {
        fn assert_send(_: impl Send) {}
        assert_send(GitHub::new(None).pull_requests("o", "r"));
    }

    fn pr_with_checks(contexts: Value) -> Value {
        json!({"number": 42, "commits": {"nodes": [{"commit": {"statusCheckRollup": {
            "id": "rollup-42", "state": "FAILURE", "contexts": contexts
        }}}]}})
    }

    #[tokio::test]
    async fn merges_graphql_pr_and_check_pages_in_order() {
        let first_checks = (1..=100).map(|n| json!({"__typename": "StatusContext", "context": format!("check-{n}"), "state": "SUCCESS"})).collect();
        let pr = pr_with_checks(connection(first_checks, Some("check-page-2")));
        let failed_check = json!({"__typename": "CheckRun", "name": "check-101", "status": "COMPLETED", "conclusion": "FAILURE"});
        let mut replies = [
            (json!({"owner": "o", "name": "r", "cursor": null}), pull_requests_response(vec![pr], Some("pr-page-2"))),
            (json!({"id": "rollup-42", "cursor": "check-page-2"}), json!({"data": {"node": {"contexts": connection(vec![failed_check], None)}}})),
            (json!({"owner": "o", "name": "r", "cursor": "pr-page-2"}), pull_requests_response(vec![json!({"number": 43})], None)),
        ]
        .into_iter();

        let prs = pull_request_pages("o", "r", graphql_fixture(&mut replies)).await.unwrap();
        assert!(replies.next().is_none());
        assert_eq!(prs.iter().map(|pr| pr.number).collect::<Vec<_>>(), [42, 43]);
        assert_eq!(prs[0].checks.len(), 101);
        assert_eq!(prs[0].checks[0].name, "check-1");
        assert_eq!(prs[0].checks[100].name, "check-101");
        assert_eq!(prs[0].checks[100].state, CheckState::Failure);
        assert!(prs[1].checks.is_empty());
    }

    #[tokio::test]
    async fn reports_checks_that_exceed_the_graphql_page_cap() {
        let pr = pr_with_checks(connection(vec![], Some("1")));
        let mut replies = vec![(json!({"owner": "o", "name": "r", "cursor": null}), pull_requests_response(vec![pr], None))];
        replies.extend((1..MAX_CHECK_PAGES).map(|cursor| {
            (
                json!({"id": "rollup-42", "cursor": cursor.to_string()}),
                json!({"data": {"node": {"contexts": connection(vec![], Some(&(cursor + 1).to_string()))}}}),
            )
        }));
        let mut replies = replies.into_iter();
        let err = pull_request_pages("o", "r", graphql_fixture(&mut replies)).await.unwrap_err();
        assert!(replies.next().is_none());
        assert!(matches!(err, ApiError::Other { status: 200, message } if message == "Incomplete checks for pull request #42: page limit reached"));
    }

    #[tokio::test]
    async fn truncates_pull_requests_at_the_page_cap() {
        let mut replies = (0..MAX_PR_PAGES).map(|page| {
            let cursor = (page > 0).then(|| page.to_string());
            let pr = json!({"number": page as u64 + 1});
            (json!({"owner": "o", "name": "r", "cursor": cursor}), pull_requests_response(vec![pr], Some(&(page + 1).to_string())))
        });
        let prs = pull_request_pages("o", "r", graphql_fixture(&mut replies)).await.unwrap();
        assert!(replies.next().is_none());
        assert_eq!(prs.len(), MAX_PR_PAGES);
        assert_eq!(prs.last().unwrap().number, MAX_PR_PAGES as u64);
    }

    #[tokio::test]
    async fn truncates_repositories_at_the_page_cap() {
        let repo = |n: usize| Repository {
            name: format!("r{n}"),
            full_name: format!("o/r{n}"),
            owner: RepoOwner { login: "o".into() },
            private: false,
            fork: false,
            clone_url: String::new(),
            ssh_url: String::new(),
            html_url: String::new(),
            default_branch: None,
            parent: None,
            description: None,
            pushed_at: None,
        };
        let mut calls = 0;
        let repos = repository_pages(|_path| {
            calls += 1;
            let url = Url::parse(&format!("https://api.github.com/user/repos?page={calls}")).unwrap();
            let next = url.join(&format!("?page={}", calls + 1)).unwrap();
            std::future::ready(Ok((url, Some(next), vec![repo(calls)])))
        })
        .await
        .unwrap();
        assert_eq!(calls, MAX_REPOSITORY_PAGES);
        assert_eq!(repos.len(), MAX_REPOSITORY_PAGES);
    }

    #[tokio::test]
    async fn fine_grained_token_without_checks_keeps_prs_with_unknown_checks() {
        let denied = pr_with_checks(connection(vec![], Some("more-checks")));
        let mut denied = denied;
        denied["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = Value::Null;
        let readable = json!({"number": 43, "commits": {"nodes": [{"commit": {"statusCheckRollup": {
            "id": "rollup-43", "state": "SUCCESS", "contexts": connection(vec![
                json!({"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS", "checkSuite": null})
            ], None)
        }}}]}});
        let mut response = pull_requests_response(vec![denied, readable], None);
        response["errors"] = json!([
            {"type": "FORBIDDEN", "message": "Resource not accessible by personal access token",
             "path": ["repository", "pullRequests", "nodes", 0, "commits", "nodes", 0, "commit", "statusCheckRollup"]},
            {"type": "FORBIDDEN", "message": "Resource not accessible by personal access token",
             "path": ["repository", "pullRequests", "nodes", 1, "commits", "nodes", 0, "commit", "statusCheckRollup", "contexts", "nodes", 0, "checkSuite"]}
        ]);
        let mut replies = [(json!({"owner": "o", "name": "r", "cursor": null}), response)].into_iter();
        let prs = pull_request_pages("o", "r", graphql_fixture(&mut replies)).await.unwrap();
        assert!(replies.next().is_none());
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].checks_state, Some(CheckState::Unknown), "unreadable checks must never look passing");
        assert!(prs[0].checks.is_empty());
        // A checkSuite-only error loses rerun metadata but keeps the check state.
        assert_eq!(prs[1].checks_state, Some(CheckState::Success));
        assert_eq!(prs[1].checks[0].workflow_run_id, None);
    }

    #[test]
    fn graphql_errors_on_essential_paths_still_fail() {
        let data = pull_requests_response(vec![json!({"number": 1})], None)["data"].clone();
        for path in [
            json!(["repository"]),
            json!(["repository", "pullRequests"]),
            json!(["repository", "pullRequests", "pageInfo"]),
            json!(["repository", "pullRequests", "nodes", 0]),
            json!(["repository", "pullRequests", "nodes", 0, "title"]),
            json!([]),
        ] {
            let response = json!({"data": data, "errors": [{"message": "boom", "path": path}]});
            assert!(graphql_data(response, &header::HeaderMap::new()).is_err(), "tolerated {path}");
        }
        let response = json!({"data": null, "errors": [{"message": "boom", "path": ["repository", "pullRequests", "nodes", 0, "commits"]}]});
        assert!(graphql_data(response, &header::HeaderMap::new()).is_err());
    }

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
        assert_eq!(parse_device_poll(&json!({"access_token": "gho_x"})), DevicePoll::Token(OAuthToken::plain("gho_x")));
        assert_eq!(
            parse_device_poll(&json!({
                "access_token": "gho_new",
                "expires_in": 28800,
                "refresh_token": "ghr_rot",
                "refresh_token_expires_in": 15897600
            })),
            DevicePoll::Token(OAuthToken {
                access_token: "gho_new".into(),
                expires_in: Some(28800),
                refresh_token: Some("ghr_rot".into()),
                refresh_token_expires_in: Some(15897600),
            })
        );
        assert_eq!(
            parse_device_poll(&json!({"error": "incorrect_client_credentials", "error_description": "The client_id is invalid."})),
            DevicePoll::Error("The client_id is invalid.".into())
        );
        let err = parse_device_code(&json!({"error": "device_flow_disabled", "error_description": "Device flow is not enabled."}), 200).unwrap_err();
        assert!(matches!(err, ApiError::Other { status: 200, message } if message.contains("Device flow is not enabled")));
    }

    #[test]
    fn refresh_token_parsing_and_redacted_debug() {
        let tok = parse_refresh_token(
            &json!({
                "access_token": "gho_secret_access_1234",
                "expires_in": 28800,
                "refresh_token": "ghr_secret_refresh_5678",
                "refresh_token_expires_in": 15897600
            }),
            200,
        )
        .unwrap();
        assert_eq!(tok.access_token, "gho_secret_access_1234");
        assert_eq!(tok.refresh_token.as_deref(), Some("ghr_secret_refresh_5678"));
        let dbg = format!("{tok:?}");
        assert!(!dbg.contains("gho_secret_access_1234") && !dbg.contains("ghr_secret_refresh_5678"), "{dbg}");

        for err in ["bad_refresh_token", "invalid_grant", "expired_token", "access_denied"] {
            assert!(matches!(parse_refresh_token(&json!({"error": err}), 200), Err(ApiError::Unauthorized)), "{err}");
        }
        assert!(matches!(parse_refresh_token(&json!({"error": "slow_down", "interval": 30}), 200), Err(ApiError::RateLimited { .. })));
        assert!(matches!(
            parse_refresh_token(&json!({"error": "server_error", "error_description": "try later"}), 200),
            Err(ApiError::Other { status: 200, message }) if message == "try later"
        ));
    }

    #[tokio::test]
    async fn refresh_access_token_sends_device_flow_grant_without_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // 1. Success response with rotated refresh token.
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 4096];
            let n = sock.read(&mut req).await.unwrap();
            let text = String::from_utf8_lossy(&req[..n]);
            assert!(text.starts_with("POST /login/oauth/access_token "), "{text}");
            let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
            let sent: Value = serde_json::from_str(body).unwrap();
            assert_eq!(sent["client_id"], "Ov23test");
            assert_eq!(sent["grant_type"], "refresh_token");
            assert_eq!(sent["refresh_token"], "ghr_old");
            assert!(sent.get("client_secret").is_none());
            let payload = r#"{"access_token":"gho_fresh","expires_in":28800,"refresh_token":"ghr_new","refresh_token_expires_in":15897600}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
            sock.write_all(resp.as_bytes()).await.unwrap();

            // 2. HTTP 400 with bad_refresh_token maps to Unauthorized.
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut req).await.unwrap();
            let payload = r#"{"error":"bad_refresh_token","error_description":"The refresh token passed is incorrect or expired."}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let gh = GitHub::new(None).with_api_base(&format!("http://{addr}"));
        let tok = gh.refresh_access_token("Ov23test", "ghr_old").await.unwrap();
        assert_eq!(tok.access_token, "gho_fresh");
        assert_eq!(tok.expires_in, Some(28800));
        assert_eq!(tok.refresh_token.as_deref(), Some("ghr_new"));
        assert_eq!(tok.refresh_token_expires_in, Some(15897600));

        let err = gh.refresh_access_token("Ov23test", "ghr_bad").await.unwrap_err();
        assert!(matches!(err, ApiError::Unauthorized));

        server.await.unwrap();
    }

    #[test]
    fn avatar_urls() {
        assert_eq!(avatar_url_for_email("123+octo@users.noreply.github.com", 64), "https://avatars.githubusercontent.com/octo?s=64");
        assert!(avatar_url_for_email("a@b.com", 64).contains("email=a%40b.com"));
    }

    #[test]
    fn release_asset_url_allowlist() {
        assert!(
            validate_release_asset_url("https://github.com/aaroncchung/gh-rustop/releases/download/v0.2.1/gh-rustop.exe", "aaroncchung", "gh-rustop").is_ok()
        );
        assert!(
            validate_release_asset_url("https://github.com/AaronCChung/gh-rustop/releases/download/v0.2.1/SHA256SUMS-windows.txt", "aaroncchung", "gh-rustop")
                .is_ok()
        );
        // Reject HTTP, wrong repo, wrong host, port, credentials, traversal.
        for bad in [
            "http://github.com/aaroncchung/gh-rustop/releases/download/v0.2.1/a.exe",
            "https://evil.example/aaroncchung/gh-rustop/releases/download/v0.2.1/a.exe",
            "https://github.com/other/gh-rustop/releases/download/v0.2.1/a.exe",
            "https://github.com:444/aaroncchung/gh-rustop/releases/download/v0.2.1/a.exe",
            "https://user:pass@github.com/aaroncchung/gh-rustop/releases/download/v0.2.1/a.exe",
            "https://github.com/aaroncchung/gh-rustop/releases/download/v0.2.1/../evil.exe",
            "https://objects.githubusercontent.com/github-production-release-asset/foo",
        ] {
            assert!(validate_release_asset_url(bad, "aaroncchung", "gh-rustop").is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn release_redirect_allowlist() {
        let origin = vec![Url::parse("https://github.com/aaroncchung/gh-rustop/releases/download/v0.2.1/a.exe").unwrap()];
        for ok in [
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123",
            "https://release-assets.githubusercontent.com/github-production-release-asset/123",
            "https://github.com/aaroncchung/gh-rustop/releases/download/v0.2.1/b.exe",
        ] {
            let dest = Url::parse(ok).unwrap();
            assert!(check_release_redirect(&dest, &origin, None).is_ok(), "rejected {ok}");
        }
        for bad in [
            "http://objects.githubusercontent.com/123",
            "https://evil.example/a.exe",
            "https://objects.githubusercontent.com:8443/123",
            "https://user@objects.githubusercontent.com/123",
        ] {
            let dest = Url::parse(bad).unwrap();
            assert!(check_release_redirect(&dest, &origin, None).is_err(), "accepted {bad}");
        }
        let too_many: Vec<Url> = (0..=MAX_REDIRECTS).map(|_| origin[0].clone()).collect();
        let dest = Url::parse("https://objects.githubusercontent.com/123").unwrap();
        assert!(check_release_redirect(&dest, &too_many, None).is_err());
    }

    #[test]
    fn release_deserializes_legacy_and_full_payloads() {
        let legacy: Release = serde_json::from_value(json!({
            "tag_name": "v0.2.0",
            "html_url": "https://github.com/o/r/releases/tag/v0.2.0",
            "name": "v0.2.0"
        }))
        .unwrap();
        assert!(legacy.assets.is_empty());
        assert_eq!(legacy.body, None);

        let full: Release = serde_json::from_value(json!({
            "tag_name": "v0.2.1",
            "html_url": "https://github.com/o/r/releases/tag/v0.2.1",
            "name": "v0.2.1",
            "body": "## Changes\n- Added updater",
            "published_at": "2026-12-06T00:00:00Z",
            "assets": [{
                "name": "gh-rustop.exe",
                "browser_download_url": "https://github.com/o/r/releases/download/v0.2.1/gh-rustop.exe",
                "size": 12345,
                "content_type": "application/octet-stream"
            }]
        }))
        .unwrap();
        assert_eq!(full.assets.len(), 1);
        assert_eq!(full.assets[0].size, 12345);
        assert_eq!(full.body.as_deref(), Some("## Changes\n- Added updater"));
    }

    #[tokio::test]
    async fn download_release_file_streams_and_hashes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = b"hello gh-rustop updater payload".to_vec();
        let expected_sha = hex_lower(&Sha256::digest(&payload));
        let server_payload = payload.clone();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 1024];
                let n = sock.read(&mut req).await.unwrap();
                let text = String::from_utf8_lossy(&req[..n]);
                assert!(!text.to_ascii_lowercase().contains("authorization:"), "download must not send auth header");
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", server_payload.len());
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.write_all(&server_payload).await.unwrap();
            }
        });
        let base = format!("http://{addr}");
        let gh = GitHub::new(Some("gho_secret_token".into())).with_api_base(&base);
        let dir = std::env::temp_dir().join(format!("gh-rustop-dl-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join("payload.bin");
        let mut progress = Vec::new();
        let dl = gh.download_release_file(&format!("{base}/asset"), "o", "r", &dest, 1024, |got, total| progress.push((got, total))).await.unwrap();
        assert_eq!(dl.bytes, payload.len() as u64);
        assert_eq!(dl.sha256, expected_sha);
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
        assert!(!progress.is_empty());

        // Exceeding max_bytes fails and removes the partial file.
        let capped = dir.join("capped.bin");
        let err = gh.download_release_file(&format!("{base}/asset"), "o", "r", &capped, 8, |_, _| {}).await.unwrap_err();
        assert!(err.to_string().contains("limit"));
        assert!(!capped.exists());

        // Refuses to overwrite an already-existing file (`create_new`).
        let existing = dir.join("existing.bin");
        std::fs::write(&existing, b"keep-me").unwrap();
        let err = gh.download_release_file(&format!("{base}/asset"), "o", "r", &existing, 1024, |_, _| {}).await.unwrap_err();
        assert!(err.to_string().contains("couldn't create"));
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep-me");

        let _ = std::fs::remove_dir_all(&dir);
        server.await.unwrap();
    }
}
