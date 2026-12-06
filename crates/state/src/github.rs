//! GitHub: account, clone, publish, pull requests and checks (F1, F7, §8).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::{commit, ops, refs};
use gh_rustop_github::{ApiError, CheckState, DevicePoll, GitHub, OAuthToken, PullRequest};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_platform::{keychain, launch, url};
use gh_rustop_store::RepoId;

use crate::controller::Engine;
use crate::model::*;
use crate::{Action, PublishOptions};

const ENDPOINT: &str = "github.com";

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedAccount {
    endpoint: String,
    login: String,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    avatar_url: String,
}

impl SavedAccount {
    fn from_user(u: &gh_rustop_github::User) -> Self {
        Self { endpoint: ENDPOINT.into(), login: u.login.clone(), id: u.id, name: u.name.clone(), avatar_url: u.avatar_url.clone() }
    }

    fn to_user(&self) -> gh_rustop_github::User {
        gh_rustop_github::User { login: self.login.clone(), id: self.id, name: self.name.clone(), avatar_url: self.avatar_url.clone() }
    }
}

/// Credentials kept in memory and persisted into the single OS keyring entry.
/// Plain tokens (PATs or non-expiring OAuth tokens) serialize as raw strings
/// for backwards compatibility; expiring OAuth tokens with refresh metadata
/// serialize as compact JSON so access and rotated refresh tokens update
/// atomically in one keychain write.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredAuth {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix timestamp (seconds) when `access_token` expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Unix timestamp (seconds) when `refresh_token` expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token_expires_at: Option<i64>,
    /// OAuth App client ID that issued this token (used when refreshing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

impl std::fmt::Debug for StoredAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredAuth")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("expires_at", &self.expires_at)
            .field("refresh_token_expires_at", &self.refresh_token_expires_at)
            .field("has_client_id", &self.client_id.is_some())
            .finish()
    }
}

impl From<String> for StoredAuth {
    fn from(access_token: String) -> Self {
        Self::plain(access_token)
    }
}

impl StoredAuth {
    pub(crate) fn plain(access_token: String) -> Self {
        Self { access_token, refresh_token: None, expires_at: None, refresh_token_expires_at: None, client_id: None }
    }

    pub(crate) fn from_oauth(tok: OAuthToken, client_id: String, now_secs: i64) -> Self {
        let expires_at = tok.expires_in.and_then(|s| i64::try_from(s).ok()).map(|s| now_secs.saturating_add(s));
        let refresh_token_expires_at = tok.refresh_token_expires_in.and_then(|s| i64::try_from(s).ok()).map(|s| now_secs.saturating_add(s));
        let client_id = tok.refresh_token.as_ref().map(|_| client_id);
        Self { access_token: tok.access_token, refresh_token: tok.refresh_token, expires_at, refresh_token_expires_at, client_id }
    }

    pub(crate) fn to_keychain_secret(&self) -> String {
        if self.refresh_token.is_none() && self.expires_at.is_none() && self.refresh_token_expires_at.is_none() && self.client_id.is_none() {
            return self.access_token.clone();
        }
        serde_json::to_string(self).unwrap_or_else(|_| self.access_token.clone())
    }

    pub(crate) fn from_keychain_secret(raw: String) -> Self {
        if raw.starts_with('{')
            && let Ok(auth) = serde_json::from_str::<Self>(&raw)
            && !auth.access_token.is_empty()
        {
            return auth;
        }
        Self::plain(raw)
    }

    pub(crate) fn refresh_client_id(&self) -> Option<String> {
        self.client_id.clone().or_else(gh_rustop_github::oauth_client_id)
    }

    pub(crate) fn can_refresh(&self) -> bool {
        self.refresh_token.is_some() && self.refresh_client_id().is_some()
    }

    pub(crate) fn needs_refresh(&self, now_secs: i64, lead_secs: i64) -> bool {
        self.can_refresh() && self.expires_at.is_some_and(|exp| now_secs.saturating_add(lead_secs) >= exp)
    }
}

/// Result of a single-flight OAuth token refresh attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshOutcome {
    /// A fresh access token is now active on `Engine`.
    Refreshed,
    /// The refresh token was rejected/expired/revoked; the session has expired.
    Expired,
    /// Network/rate-limit/server error; existing credentials were kept.
    TransientError,
}

/// Proactively refresh an expiring access token this many seconds before expiry
/// during startup, window focus, or periodic ticks.
const PROACTIVE_REFRESH_LEAD_SECS: i64 = 15 * 60;

/// Refresh on demand before Git credential requests or API calls when within
/// this many seconds of expiry.
const CREDENTIAL_REFRESH_LEAD_SECS: i64 = 5 * 60;

/// Back-off before background proactive refresh retries after a transient error.
const REFRESH_RETRY_BACKOFF: Duration = Duration::from_secs(15);

fn account_key(login: &str) -> String {
    format!("{ENDPOINT}|{login}")
}

/// Cached answer to "is `origin` a fork, and of what?" (R-42).
#[derive(serde::Serialize, serde::Deserialize)]
struct ForkParent {
    parent: Option<String>,
}

fn fork_cache_key(origin: &str) -> String {
    format!("github_fork_parent|{origin}")
}

/// How long a rate limit with no reset time holds background polls back.
const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);

/// Per-repo answer key for F7's base remote override (R-42).
pub(crate) const PR_BASE_KEY: &str = "pr_base_remote";

/// How long a fork-parent lookup is remembered across restarts (R-42).
const FORK_PARENT_TTL_SECS: i64 = 7 * 86400;

/// How long after a failed fork-parent lookup it's tried again.
const FORK_CHECK_RETRY: Duration = Duration::from_secs(600);

/// Wraps a sign-in result so it's dropped if anything signed in, out or
/// restarted the sign-in after `auth_gen` was taken (R-40).
pub(crate) fn unless_superseded(auth_gen: u64, f: impl FnOnce(&mut Engine) + Send + 'static) -> crate::controller::Apply {
    Box::new(move |e: &mut Engine| {
        if e.auth_gen == auth_gen {
            f(e);
        }
    })
}

/// Runs a keyring write while holding `lock`, only if no sign-in, sign-out
/// or cancel happened since `auth_gen` was taken (R-109). Writes are
/// serialized, so an older one can never land after a newer one.
pub(crate) fn keychain_write_if_current<T>(lock: &parking_lot::Mutex<()>, live: &AtomicU64, auth_gen: u64, write: impl FnOnce() -> T) -> Option<T> {
    let _guard = lock.lock();
    (live.load(Ordering::SeqCst) == auth_gen).then(write)
}

/// How a Device Flow poll loop ended.
#[derive(Debug, PartialEq)]
pub(crate) enum DeviceOutcome {
    Token(OAuthToken),
    Denied,
    Error(String),
    Expired,
}

/// Polls until GitHub answers or `deadline` (measured from when the code
/// was received, R-135) passes. Never polls at or after the deadline.
pub(crate) async fn poll_device_flow<F, Fut>(deadline: tokio::time::Instant, interval: u64, mut poll: F) -> DeviceOutcome
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<DevicePoll, ApiError>>,
{
    let mut interval = interval.max(5);
    loop {
        let wake = tokio::time::Instant::now() + Duration::from_secs(interval);
        if wake >= deadline {
            return DeviceOutcome::Expired;
        }
        tokio::time::sleep_until(wake).await;
        match poll().await {
            Ok(DevicePoll::Pending) | Err(ApiError::Network(_)) => {}
            Ok(DevicePoll::SlowDown(n)) => interval = n.max(interval + 5),
            Ok(DevicePoll::Token(t)) => return DeviceOutcome::Token(t),
            Ok(DevicePoll::Denied) => return DeviceOutcome::Denied,
            Ok(DevicePoll::Error(msg)) => return DeviceOutcome::Error(msg),
            Ok(DevicePoll::Expired) => return DeviceOutcome::Expired,
            Err(err) => return DeviceOutcome::Error(err.to_string()),
        }
    }
}

fn rate_limit_message(wait: Duration) -> String {
    let mins = wait.as_secs().div_ceil(60).max(1);
    format!("GitHub's API rate limit was reached. Try again in {mins} minute{}.", if mins == 1 { "" } else { "s" })
}

/// Which remote's GitHub repo PRs belong to (F7, R-42).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrBase {
    /// (owner, repo, remote name).
    Use(String, String, String),
    /// `origin` and `upstream` are both on GitHub, and whether `upstream` is
    /// `origin`'s fork parent isn't known yet. `Use` is the fallback
    /// (`origin`) until it is.
    VerifyFork { origin: String, fallback: Box<PrBase> },
}

impl PrBase {
    fn resolved(self) -> (String, String, String) {
        match self {
            PrBase::Use(o, n, r) => (o, n, r),
            PrBase::VerifyFork { fallback, .. } => fallback.resolved(),
        }
    }
}

/// F7's base repo: the per-repo override if it names a GitHub remote;
/// else `upstream` only when GitHub says `origin` is its fork
/// (`origin_parent`: `None` unknown, `Some(None)` not a fork); else
/// `origin`; else `upstream` or the first GitHub remote.
pub(crate) fn choose_pr_base(remotes: &[gh_rustop_git::refs::Remote], override_remote: Option<&str>, origin_parent: Option<Option<&str>>) -> Option<PrBase> {
    let gh = |x: &gh_rustop_git::refs::Remote| x.fetch_url.as_deref().and_then(url::owner_repo_of).map(|(o, n)| PrBase::Use(o, n, x.name.clone()));
    let named = |name: &str| remotes.iter().find(|x| x.name == name).and_then(gh);
    if let Some(b) = override_remote.and_then(named) {
        return Some(b);
    }
    match (named("origin"), named("upstream")) {
        (Some(PrBase::Use(oo, on, or)), Some(PrBase::Use(uo, un, ur))) if (&oo, &on) != (&uo, &un) => {
            let origin = format!("{oo}/{on}");
            let parent_is_upstream = |p: &str| p.eq_ignore_ascii_case(&format!("{uo}/{un}"));
            match origin_parent {
                None => Some(PrBase::VerifyFork { origin, fallback: Box::new(PrBase::Use(oo, on, or)) }),
                Some(Some(p)) if parent_is_upstream(p) => Some(PrBase::Use(uo, un, ur)),
                Some(_) => Some(PrBase::Use(oo, on, or)),
            }
        }
        (Some(o), _) => Some(o),
        (None, Some(u)) => Some(u),
        (None, None) => remotes.iter().find_map(gh),
    }
}

/// Failed checks to re-run (R-108): Actions runs, and other providers'
/// check suites (each once).
pub(crate) fn rerun_targets(pr: &PullRequest) -> (Vec<u64>, Vec<u64>) {
    let mut runs = Vec::new();
    let mut suites = Vec::new();
    for c in pr.checks.iter().filter(|c| matches!(c.state, CheckState::Failure | CheckState::Error)) {
        match (c.workflow_run_id, c.check_suite_id) {
            (Some(run), _) if !runs.contains(&run) => runs.push(run),
            (None, Some(s)) if !suites.contains(&s) => suites.push(s),
            _ => {}
        }
    }
    (runs, suites)
}

/// What a re-run of one PR's failed checks did (R-108).
#[derive(Debug, Default)]
pub(crate) struct RerunOutcome {
    /// Runs and suites GitHub accepted.
    pub started: usize,
    /// Runs and suites GitHub refused (no permission).
    pub denied: usize,
    pub err: Option<ApiError>,
}

impl Engine {
    /// A GitHub client for `token`, against the test server when set.
    pub(crate) fn gh_client(&self, token: Option<String>) -> GitHub {
        let gh = GitHub::new(token);
        match &self.api_base {
            Some(base) => gh.with_api_base(base),
            None => gh,
        }
    }

    pub fn api_error(&mut self, title: &str, e: &ApiError) {
        match e {
            ApiError::Unauthorized => self.error_text(title, "Your GitHub sign-in has expired or was revoked.", Some(ErrorFix::SignInAgain)),
            ApiError::SsoRequired { url } => self.error_text(
                title,
                "This organisation uses SAML single sign-on. Authorise gh-rustop for it, then try again.",
                Some(ErrorFix::OpenUrl(url.clone())),
            ),
            ApiError::RateLimited { .. } => {
                let wait = self.note_rate_limit(e).unwrap_or(DEFAULT_RATE_LIMIT_BACKOFF);
                self.toast(rate_limit_message(wait));
            }
            other => self.error_text(title, &other.to_string(), None),
        }
    }

    /// Records GitHub's back-off for a rate-limit error (R-107) and returns
    /// how long it is; `None` for any other error.
    pub(crate) fn note_rate_limit(&mut self, e: &ApiError) -> Option<Duration> {
        if !matches!(e, ApiError::RateLimited { .. }) {
            return None;
        }
        let wait = e.retry_after().filter(|d| !d.is_zero()).unwrap_or(DEFAULT_RATE_LIMIT_BACKOFF);
        let until = Instant::now() + wait;
        // Never shorten a longer back-off another request reported.
        self.rate_limited_until = Some(self.rate_limited_until.map_or(until, |u| u.max(until)));
        Some(wait)
    }

    /// Time left on the rate-limit back-off (R-107).
    pub(crate) fn rate_limit_wait(&self) -> Option<Duration> {
        self.rate_limited_until.and_then(|u| u.checked_duration_since(Instant::now())).filter(|d| !d.is_zero())
    }

    // ----------------------------------------------------------- account

    pub fn restore_account(&mut self) {
        let Some(saved) = self.store.ui::<SavedAccount>("account").ok().flatten() else { return };
        let auth_gen = self.auth_gen;
        // Keyring I/O never runs on the controller task (R-109).
        self.spawn_blocking(
            move || {
                let key = account_key(&saved.login);
                match keychain::try_load_token(&key) {
                    Ok(Some(raw)) => Some((saved, StoredAuth::from_keychain_secret(raw))),
                    Ok(None) => {
                        tracing::info!("saved GitHub account had no credentials in the system keychain");
                        None
                    }
                    Err(err) => {
                        tracing::warn!(error = %gh_rustop_platform::redact::redact(&err), "couldn't read GitHub credentials from the system keychain");
                        None
                    }
                }
            },
            move |e, found| {
                // Signed in or out meanwhile: that wins.
                if e.auth_gen != auth_gen {
                    return;
                }
                let Some((saved, auth)) = found else { return };
                e.apply_restored_account(saved.to_user(), auth);
            },
        );
    }

    pub(crate) fn apply_restored_account(&mut self, cached_user: gh_rustop_github::User, auth: StoredAuth) {
        let auth_gen = self.auth_gen;
        let needs_refresh = auth.needs_refresh(crate::controller::now(), PROACTIVE_REFRESH_LEAD_SECS);
        self.state.account.user = Some(cached_user);
        self.user_profile_verified = false;
        self.set_auth(Some(auth));
        if needs_refresh {
            self.refresh_auth(Some(Box::new(move |e, outcome| {
                if e.auth_gen == auth_gen && outcome == RefreshOutcome::Refreshed {
                    e.verify_account_user(true);
                }
            })));
        } else {
            self.verify_account_user(false);
        }
    }

    pub(crate) fn verify_account_user(&mut self, after_refresh: bool) {
        if self.token.is_none() || self.verify_in_flight {
            return;
        }
        let auth_gen = self.auth_gen;
        self.verify_in_flight = true;
        let gh = self.github.clone();
        self.spawn(async move { gh.user().await }, move |e, r| {
            if e.auth_gen != auth_gen {
                return;
            }
            e.verify_in_flight = false;
            match r {
                Ok(u) => {
                    e.user_profile_verified = true;
                    if !e.state.account.memory_only {
                        let _ = e.store.set_ui("account", &SavedAccount::from_user(&u));
                    }
                    e.state.account.user = Some(u);
                    e.refresh_pull_requests(false);
                    e.check_protected_branch();
                }
                Err(ApiError::Unauthorized) => {
                    if !after_refresh && e.auth.as_ref().is_some_and(StoredAuth::can_refresh) {
                        e.refresh_auth(Some(Box::new(move |e, outcome| {
                            if e.auth_gen == auth_gen && outcome == RefreshOutcome::Refreshed {
                                e.verify_account_user(true);
                            }
                        })));
                    } else {
                        e.expire_session();
                    }
                }
                Err(err) => {
                    e.note_rate_limit(&err);
                    tracing::info!(error = %err, "couldn't refresh the GitHub user");
                }
            }
        });
    }

    /// Background check run on window focus and periodic ticks: proactively
    /// refreshes an expiring OAuth token before it lapses, or retries startup
    /// user verification if it previously failed while offline.
    pub(crate) fn maybe_refresh_token(&mut self) {
        if self.token.is_none() || self.refresh_in_flight || self.rate_limit_wait().is_some() {
            return;
        }
        if self.refresh_retry_after.is_some_and(|t| t > Instant::now()) {
            return;
        }
        if self.auth.as_ref().is_some_and(|a| a.needs_refresh(crate::controller::now(), PROACTIVE_REFRESH_LEAD_SECS)) {
            let auth_gen = self.auth_gen;
            let need_verify = !self.user_profile_verified;
            self.refresh_auth(if need_verify {
                Some(Box::new(move |e, outcome| {
                    if e.auth_gen == auth_gen && outcome == RefreshOutcome::Refreshed {
                        e.verify_account_user(true);
                    }
                }))
            } else {
                None
            });
        } else if !self.user_profile_verified {
            self.verify_account_user(false);
        }
    }

    /// Whether a `git credential` request for `https://github.com` should wait
    /// for a single-flight OAuth token refresh before answering.
    pub(crate) fn should_refresh_before_credential(&self, action: &str, input: &str) -> bool {
        if action != "get" || self.token.is_none() {
            return false;
        }
        let mut host = "";
        let mut protocol = "";
        for line in input.lines() {
            if let Some(v) = line.strip_prefix("host=") {
                host = v;
            } else if let Some(v) = line.strip_prefix("protocol=") {
                protocol = v;
            }
        }
        if protocol != "https" || host != "github.com" {
            return false;
        }
        self.refresh_in_flight || self.auth.as_ref().is_some_and(|a| a.needs_refresh(crate::controller::now(), CREDENTIAL_REFRESH_LEAD_SECS))
    }

    /// Single-flight OAuth token refresh. Because GitHub rotates single-use
    /// refresh tokens on every exchange, at most one refresh request runs at a
    /// time; concurrent callers attach to `refresh_waiters` and receive the
    /// same outcome once the rotated credentials have been stored.
    pub(crate) fn refresh_auth(&mut self, on_done: Option<Box<dyn FnOnce(&mut Engine, RefreshOutcome) + Send>>) {
        if let Some(cb) = on_done {
            self.refresh_waiters.push(cb);
        }
        if self.refresh_in_flight {
            return;
        }
        let Some((refresh_token, client_id)) = self.auth.as_ref().and_then(|a| a.refresh_token.clone().zip(a.refresh_client_id())) else {
            self.drain_refresh_waiters(RefreshOutcome::Expired);
            return;
        };
        let auth_gen = self.auth_gen;
        self.refresh_in_flight = true;
        let gh = self.gh_client(None);
        let login = self.state.account.user.as_ref().map(|u| u.login.clone());
        let save_to_keychain = !self.state.account.memory_only && self.os_integration;
        let (lock, live) = (self.keychain_lock.clone(), self.auth_gen_live.clone());
        self.spawn(
            async move {
                let refreshed = gh.refresh_access_token(&client_id, &refresh_token).await?;
                let mut next = StoredAuth::from_oauth(refreshed, client_id, crate::controller::now());
                if next.refresh_token.is_none() {
                    next.refresh_token = Some(refresh_token);
                }
                if save_to_keychain && let Some(login) = login {
                    let key = account_key(&login);
                    let payload = next.to_keychain_secret();
                    let _ = tokio::task::spawn_blocking(move || {
                        if keychain::store_kind() == keychain::StoreKind::Keychain {
                            keychain_write_if_current(&lock, &live, auth_gen, || {
                                if let Err(err) = keychain::save_token(&key, &payload) {
                                    tracing::warn!(
                                        error = %gh_rustop_platform::redact::redact(&err),
                                        "couldn't save refreshed GitHub credentials to the system keychain"
                                    );
                                }
                            });
                        }
                    })
                    .await;
                }
                Ok::<_, ApiError>(next)
            },
            move |e, r| {
                if e.auth_gen != auth_gen {
                    return;
                }
                e.refresh_in_flight = false;
                match r {
                    Ok(next) => {
                        e.refresh_retry_after = None;
                        e.set_auth(Some(next));
                        e.state.errors.retain(|err| err.fix != Some(ErrorFix::SignInAgain));
                        e.drain_refresh_waiters(RefreshOutcome::Refreshed);
                    }
                    Err(ApiError::Unauthorized) => {
                        e.expire_session();
                    }
                    Err(err) => {
                        let backoff = e.note_rate_limit(&err).unwrap_or(REFRESH_RETRY_BACKOFF);
                        e.refresh_retry_after = Some(Instant::now() + backoff);
                        tracing::info!(error = %err, "couldn't refresh the GitHub access token");
                        e.drain_refresh_waiters(RefreshOutcome::TransientError);
                    }
                }
            },
        );
    }

    pub(crate) fn drain_refresh_waiters(&mut self, outcome: RefreshOutcome) {
        let waiters = std::mem::take(&mut self.refresh_waiters);
        for cb in waiters {
            cb(self, outcome);
        }
    }

    /// Ends the current session after GitHub permanently rejected the token or
    /// refresh token. Clears cached user state and shows a single notice.
    pub(crate) fn expire_session(&mut self) {
        let dead_refresh =
            self.auth.as_ref().filter(|a| a.can_refresh()).and_then(|a| self.state.account.user.as_ref().map(|u| (u.login.clone(), a.to_keychain_secret())));
        self.set_auth(None);
        self.state.account.user = None;
        self.user_profile_verified = false;
        self.refresh_retry_after = None;
        self.auth_gen += 1;
        self.auth_gen_live.store(self.auth_gen, Ordering::SeqCst);
        self.refresh_in_flight = false;
        self.verify_in_flight = false;
        self.drain_refresh_waiters(RefreshOutcome::Expired);
        if let Some((login, dead_secret)) = dead_refresh {
            if !self.state.account.memory_only && self.os_integration {
                self.delete_token_if_current(account_key(&login), Some(dead_secret));
            }
            let _ = self.store.set_ui::<Option<SavedAccount>>("account", &None);
        }
        if let Some(r) = self.repo_mut() {
            r.protected_branch = None;
        }
        const MSG: &str = "Your GitHub sign-in has expired. Sign in again to use GitHub features.";
        if !self.state.notices.iter().any(|n| n.text == MSG) {
            self.notice(MSG, vec![]);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_token_for_test(&mut self, token: &str) {
        self.set_auth(Some(StoredAuth::plain(token.into())));
    }

    #[cfg(test)]
    pub(crate) fn set_auth_for_test(&mut self, auth: StoredAuth) {
        self.set_auth(Some(auth));
    }

    #[cfg(test)]
    pub(crate) fn pr_base_choice_for_test(&self, id: RepoId) -> Option<PrBase> {
        self.pr_base_choice(id)
    }

    fn set_auth(&mut self, auth: Option<StoredAuth>) {
        let token = auth.as_ref().map(|a| a.access_token.clone());
        self.github = self.gh_client(token.clone());
        self.token = token;
        self.auth = auth;
        // A new client (or account) starts without the old one's back-off.
        self.rate_limited_until = None;
    }

    pub fn sign_in_with_token(&mut self, token: String) {
        let token = token.trim().to_string();
        if token.is_empty() {
            return;
        }
        // R-40: a browser sign-in still waiting must not replace this one.
        self.cancel_device_flow();
        self.bump_auth_gen();
        let auth_gen = self.auth_gen;
        self.state.account.sign_in_busy = true;
        self.state.account.sign_in_error = None;
        self.state.account.error = None;
        let gh = self.gh_client(Some(token.clone()));
        self.spawn(async move { gh.user().await.map(|u| (u, StoredAuth::plain(token))) }, move |e, r| {
            if e.auth_gen != auth_gen {
                return;
            }
            match r {
                Ok((user, auth)) => e.finish_sign_in(user, auth, auth_gen),
                Err(err) => {
                    e.state.account.sign_in_busy = false;
                    e.note_rate_limit(&err);
                    e.state.account.sign_in_error = Some(match err {
                        ApiError::Unauthorized => "GitHub didn't accept that token.".into(),
                        err => err.to_string(),
                    });
                }
            }
        });
    }

    /// Saves the credentials in the keyring off the controller task (R-109),
    /// then signs in — unless something superseded this sign-in meanwhile.
    fn finish_sign_in(&mut self, user: gh_rustop_github::User, auth: StoredAuth, auth_gen: u64) {
        let key = account_key(&user.login);
        let payload = auth.to_keychain_secret();
        let payload_save = payload.clone();
        let (lock, live) = (self.keychain_lock.clone(), self.auth_gen_live.clone());
        self.spawn_blocking(
            // R-109: a superseded sign-in never overwrites a newer token.
            move || {
                keychain::store_kind() == keychain::StoreKind::Keychain
                    && keychain_write_if_current(&lock, &live, auth_gen, || match keychain::save_token(&key, &payload_save) {
                        Ok(()) => true,
                        Err(err) => {
                            tracing::warn!(
                                error = %gh_rustop_platform::redact::redact(&err),
                                "couldn't save GitHub credentials to the system keychain"
                            );
                            false
                        }
                    })
                    .unwrap_or(false)
            },
            move |e, saved| {
                if e.auth_gen != auth_gen {
                    // Signed out or replaced while saving: don't leave this
                    // token behind unless it's the account signed in now.
                    if saved && e.state.account.user.as_ref().map(|u| &u.login) != Some(&user.login) {
                        e.delete_token_if_current(account_key(&user.login), Some(payload));
                    }
                    return;
                }
                e.apply_sign_in(user, auth, saved);
            },
        );
    }

    /// The account is signed in; `saved` says whether its credentials are in
    /// the keyring.
    pub(crate) fn apply_sign_in(&mut self, user: gh_rustop_github::User, auth: StoredAuth, saved: bool) {
        if saved {
            let _ = self.store.set_ui("account", &SavedAccount::from_user(&user));
        } else {
            // R-110: nothing is kept for this account, so a restart must not
            // bring back the one signed in before it.
            let _ = self.store.set_ui::<Option<SavedAccount>>("account", &None);
            let backend = if cfg!(windows) { "Windows Credential Manager" } else { "Secret Service" };
            self.notice(
                format!("No keyring ({backend}) is available, so your GitHub sign-in is kept in memory for this session only. It's never written to disk."),
                vec![],
            );
        }
        let acc = &mut self.state.account;
        acc.memory_only = !saved;
        acc.user = Some(user);
        acc.device_code = None;
        acc.signing_in = false;
        acc.sign_in_busy = false;
        acc.sign_in_error = None;
        acc.error = None;
        acc.signed_in_gen += 1;
        self.user_profile_verified = true;
        self.refresh_retry_after = None;
        self.state.errors.retain(|e| e.fix != Some(ErrorFix::SignInAgain));
        self.set_auth(Some(auth));
        if let Some(r) = self.repo_mut() {
            // Another account may see other PRs.
            r.prs = PrState { base_override: r.prs.base_override.take(), ..PrState::default() };
        }
        self.refresh_pull_requests(false);
        self.check_protected_branch();
    }

    /// Every change of account (or of the sign-in in progress) goes through
    /// here, so keyring writes can tell they were superseded (R-109).
    pub(crate) fn bump_auth_gen(&mut self) {
        self.auth_gen += 1;
        self.auth_gen_live.store(self.auth_gen, Ordering::SeqCst);
        self.refresh_in_flight = false;
        self.verify_in_flight = false;
        self.drain_refresh_waiters(RefreshOutcome::TransientError);
    }

    /// Deletes `key`'s token off the controller task, unless another sign-in
    /// started meanwhile (it may be saving a token for the same login).
    /// With `only`, only while the keyring still holds that token, so a
    /// newer sign-in's token saved before this runs is kept (R-109).
    fn delete_token_if_current(&self, key: String, only: Option<String>) {
        let (lock, live, auth_gen) = (self.keychain_lock.clone(), self.auth_gen_live.clone(), self.auth_gen);
        tokio::task::spawn_blocking(move || {
            keychain_write_if_current(&lock, &live, auth_gen, || {
                if only.is_none() || keychain::load_token(&key) == only {
                    let _ = keychain::delete_token(&key);
                }
            });
        });
    }

    /// Cancels whatever sign-in is in progress (browser or token) from the
    /// sign-in dialog, so a late answer can't replace the account (R-111).
    pub fn cancel_sign_in(&mut self) {
        self.cancel_device_flow();
        self.state.account.sign_in_error = None;
    }

    pub fn start_device_flow(&mut self) {
        let Some(client_id) = gh_rustop_github::oauth_client_id() else {
            self.state.account.error = Some(
                "This build has no GitHub OAuth app configured (GH_RUSTOP_OAUTH_CLIENT_ID is unset). Sign in with a personal access token instead, or set GH_RUSTOP_OAUTH_CLIENT_ID."
                    .into(),
            );
            return;
        };
        self.cancel_device_flow();
        let auth_gen = self.auth_gen;
        self.state.account.signing_in = true;
        self.state.account.error = None;
        let gh = self.gh_client(None);
        let api_base = self.api_base.clone();
        let tx = self.tx.clone();
        let task = tokio::spawn(async move {
            // Every result is dropped once this flow was cancelled or
            // superseded (R-40).
            let send = |f: Box<dyn FnOnce(&mut Engine) + Send>| {
                let _ = tx.send(crate::controller::Msg::Apply(unless_superseded(auth_gen, f)));
            };
            let code = match gh.device_flow_start(&client_id).await {
                Ok(c) => c,
                Err(err) => {
                    let msg = err.to_string();
                    send(Box::new(move |e| {
                        e.state.account.signing_in = false;
                        e.state.account.error = Some(msg);
                    }));
                    return;
                }
            };
            // R-135: the code's lifetime starts now, not after the browser
            // opens or the first wait.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(code.expires_in);
            let uri = code.verification_uri.clone();
            let c2 = code.clone();
            send(Box::new(move |e| {
                e.state.account.device_code = Some(c2);
            }));
            let open_uri = uri.clone();
            if let Ok(Err(err)) = tokio::task::spawn_blocking(move || launch::open_url(&open_uri)).await {
                tracing::warn!(error = %err, "couldn't open browser for GitHub device sign-in");
                let msg = format!("Couldn't open your browser automatically ({err}). Open {uri} manually and enter the code below.");
                send(Box::new(move |e| {
                    e.state.account.error = Some(msg);
                }));
            }
            let outcome = poll_device_flow(deadline, code.interval, || gh.device_flow_poll(&client_id, &code.device_code)).await;
            let fail = |msg: String| -> Box<dyn FnOnce(&mut Engine) + Send> {
                Box::new(move |e| {
                    e.state.account.signing_in = false;
                    e.state.account.device_code = None;
                    e.state.account.error = Some(msg);
                })
            };
            match outcome {
                DeviceOutcome::Token(tok) => {
                    let auth = StoredAuth::from_oauth(tok, client_id.clone(), crate::controller::now());
                    let signed_in = GitHub::new(Some(auth.access_token.clone()));
                    let signed_in = match &api_base {
                        Some(b) => signed_in.with_api_base(b),
                        None => signed_in,
                    };
                    let user = signed_in.user().await;
                    send(Box::new(move |e| match user {
                        Ok(u) => e.finish_sign_in(u, auth, auth_gen),
                        Err(err) => fail(err.to_string())(e),
                    }));
                }
                DeviceOutcome::Denied => send(fail("Sign-in was cancelled on GitHub.".into())),
                DeviceOutcome::Error(msg) => send(fail(msg)),
                DeviceOutcome::Expired => send(fail("The code expired. Start again.".into())),
            }
        });
        self.device_task = Some(task.abort_handle());
    }

    /// Stops any sign-in in progress (browser or token); whatever it was
    /// about to report is dropped (R-40).
    pub fn cancel_device_flow(&mut self) {
        if let Some(t) = self.device_task.take() {
            t.abort();
        }
        self.bump_auth_gen();
        self.state.account.device_code = None;
        self.state.account.signing_in = false;
        // A token check still running is superseded too; its result is
        // dropped, so it mustn't leave the dialog busy (R-111).
        self.state.account.sign_in_busy = false;
    }

    pub fn sign_out(&mut self) {
        // R-40: a browser sign-in finishing later must not sign back in.
        self.cancel_device_flow();
        if let Some(u) = self.state.account.user.take() {
            self.delete_token_if_current(account_key(&u.login), None);
        }
        let _ = self.store.set_ui::<Option<SavedAccount>>("account", &None);
        self.set_auth(None);
        self.user_profile_verified = false;
        self.refresh_retry_after = None;
        let signed_in_gen = self.state.account.signed_in_gen;
        self.state.account = Account { signed_in_gen, ..Account::default() };
        if let Some(r) = self.repo_mut() {
            r.prs = PrState { base_override: r.prs.base_override.take(), ..PrState::default() };
            r.protected_branch = None;
        }
    }

    pub fn load_github_repos(&mut self) {
        self.load_github_repos_inner(false);
    }

    fn load_github_repos_inner(&mut self, retried: bool) {
        if self.token.is_none() {
            return;
        }
        if !retried && (self.refresh_in_flight || self.auth.as_ref().is_some_and(|a| a.needs_refresh(crate::controller::now(), CREDENTIAL_REFRESH_LEAD_SECS))) {
            let auth_gen = self.auth_gen;
            self.state.account.repos_loading = true;
            self.refresh_auth(Some(Box::new(move |e, outcome| {
                if e.auth_gen != auth_gen {
                    return;
                }
                match outcome {
                    RefreshOutcome::Refreshed => e.load_github_repos_inner(true),
                    RefreshOutcome::Expired => e.state.account.repos_loading = false,
                    RefreshOutcome::TransientError => e.load_github_repos_inner(true),
                }
            })));
            return;
        }
        self.state.account.repos_loading = true;
        let gh = self.github.clone();
        let auth_gen = self.auth_gen;
        self.spawn(async move { gh.repositories().await }, move |e, r| {
            if e.auth_gen != auth_gen {
                return;
            }
            if !retried && matches!(r, Err(ApiError::Unauthorized)) && e.auth.as_ref().is_some_and(StoredAuth::can_refresh) {
                e.refresh_auth(Some(Box::new(move |e, outcome| {
                    if e.auth_gen != auth_gen {
                        return;
                    }
                    match outcome {
                        RefreshOutcome::Refreshed => e.load_github_repos_inner(true),
                        RefreshOutcome::Expired => e.state.account.repos_loading = false,
                        RefreshOutcome::TransientError => {
                            e.state.account.repos_loading = false;
                            e.error_text("Couldn't load your repositories", "Couldn't refresh your GitHub sign-in. Check your connection and try again.", None);
                        }
                    }
                })));
                return;
            }
            e.state.account.repos_loading = false;
            match r {
                Ok(v) => e.state.account.repos = Arc::new(v),
                Err(err) => e.api_error("Couldn't load your repositories", &err),
            }
        });
    }

    // -------------------------------------------------------------- clone

    /// Opens the Clone dialog. Never clones without the user confirming (§9.1).
    pub fn open_clone_dialog(&mut self, url: String, followup: Option<url::OpenRepoRequest>) {
        let dest = self.default_clone_dest(&url);
        self.state.clone = Some(CloneState { url, dest, running: false, progress: None, error: None, followup });
    }

    pub fn default_clone_dest(&self, u: &str) -> PathBuf {
        let base = self.state.settings.git.clone_folder.clone().unwrap_or_else(default_clone_folder);
        let name = url::owner_repo_of(u)
            .map(|(_, r)| r)
            .or_else(|| u.trim_end_matches('/').rsplit(['/', ':']).next().map(|s| s.trim_end_matches(".git").to_string()))
            .filter(|n| !n.is_empty() && n != "." && n != "..")
            .unwrap_or_else(|| "repository".into());
        base.join(name)
    }

    pub fn start_clone(&mut self, u: String, dest: PathBuf) {
        if self.is_installing_update() {
            self.toast("An update is being installed; wait for it to finish");
            return;
        }
        let u = u.trim().to_string();
        let followup = self.state.clone.as_ref().and_then(|c| c.followup.clone());
        // Accept owner/repo shorthand and github.com web URLs.
        let clone_url = if let Ok(req) = url::parse_github_web_url(&u) {
            req.clone_url()
        } else if !u.contains(':') && u.split('/').count() == 2 {
            format!("https://github.com/{u}.git")
        } else {
            u.clone()
        };
        if dest.exists() && std::fs::read_dir(&dest).map(|mut d| d.next().is_some()).unwrap_or(true) {
            if let Some(c) = self.state.clone.as_mut() {
                c.error = Some(format!("{} already exists and isn't empty.", dest.display()));
            }
            return;
        }
        let st = self.state.clone.get_or_insert_with(|| CloneState {
            url: u.clone(),
            dest: dest.clone(),
            running: false,
            progress: None,
            error: None,
            followup: followup.clone(),
        });
        st.running = true;
        st.error = None;
        st.dest = dest.clone();
        let (runner, guard) = self.helper_runner(HelperPermissions { credential: true, askpass: true, editor: false });
        let net = self.network_config();
        let tx = self.tx.clone();
        let progress: gh_rustop_git::runner::ProgressFn = Arc::new(move |p| {
            let _ = tx.send(crate::controller::Msg::Apply(Box::new(move |e: &mut Engine| {
                if let Some(c) = e.state.clone.as_mut() {
                    c.progress = Some(p);
                }
            })));
        });
        let gh = self.github.clone();
        let signed_in = self.token.is_some();
        let d2 = dest.clone();
        let cu = clone_url.clone();
        self.spawn(
            async move {
                let cfg: Vec<(&str, &str)> = net.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let r = ops::clone(&runner, &cu, &d2, Some(progress), &cfg).await;
                drop(guard);
                r?;
                let _ = ops::write_commit_graph(&runner, &d2).await;
                // Is it a fork? Offer to add the parent as `upstream` (F1).
                let mut parent = None;
                if signed_in {
                    if let Some((o, n)) = url::owner_repo_of(&cu) {
                        if let Ok(repo) = gh.repository(&o, &n).await {
                            parent = repo
                                .parent
                                .map(|p| if cu.starts_with("git@") || cu.starts_with("ssh://") { p.ssh_url } else { p.clone_url })
                                .filter(|u| url::valid_github_clone_url(u));
                        }
                    }
                }
                Ok::<_, GitError>(parent)
            },
            move |e, r| match r {
                Ok(parent) => {
                    e.state.clone = None;
                    e.add_local_repo_then(dest, true, move |e, id| {
                        if let Some(p) = parent {
                            e.set_prompt(Prompt::AddUpstream { repo_id: id, url: p }, Some(id));
                        }
                        if let Some(f) = followup {
                            e.run_followup(id, f);
                        }
                    });
                }
                Err(err) => {
                    if let Some(c) = e.state.clone.as_mut() {
                        c.running = false;
                        c.progress = None;
                        c.error = Some(gh_rustop_platform::redact::redact(&err.message));
                    }
                }
            },
        );
    }

    pub fn add_upstream_remote(&mut self, repo_id: RepoId, u: String) {
        if !self.is_current(repo_id) {
            return;
        }
        self.clear_prompt_if(|p| matches!(p, Prompt::AddUpstream { repo_id: id, .. } if *id == repo_id));
        if !url::valid_github_clone_url(&u) {
            self.error_text("Couldn't add the upstream remote", "GitHub returned an invalid upstream clone URL.", None);
            return;
        }
        let net = self.network_config();
        self.run_op(
            "Adding upstream",
            HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                ops::add_remote(&ctx.runner, ctx.wd(), "upstream", &u).await?;
                ops::fetch(&ctx.runner, ctx.wd(), Some("upstream"), None, &net).await
            },
            |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.refresh_pull_requests(true);
                    }
                }
                Err(err) => e.network_error(repo_id, "Couldn't add the upstream remote", &err),
            },
        );
    }

    // ------------------------------------------------------------ publish

    pub fn publish_repo(&mut self, o: PublishOptions) {
        self.publish_repo_inner(o, false);
    }

    fn publish_repo_inner(&mut self, o: PublishOptions, after_refresh: bool) {
        let Some(r) = self.repo() else { return };
        if self.token.is_none() {
            self.error_text("Couldn't publish", "Sign in to GitHub first.", Some(ErrorFix::SignInAgain));
            return;
        }
        if r.remotes.iter().any(|x| x.name == "origin") {
            self.error_text("Couldn't publish", "This repository already has an origin remote.", None);
            return;
        }
        if !after_refresh
            && (self.refresh_in_flight || self.auth.as_ref().is_some_and(|a| a.needs_refresh(crate::controller::now(), CREDENTIAL_REFRESH_LEAD_SECS)))
        {
            let repo_id = r.id;
            let auth_gen = self.auth_gen;
            self.refresh_auth(Some(Box::new(move |e, outcome| {
                if e.auth_gen == auth_gen && e.is_current(repo_id) && outcome != RefreshOutcome::Expired {
                    e.publish_repo_inner(o, true);
                }
            })));
            return;
        }
        let gh = self.github.clone();
        let net = self.network_config();
        self.run_op(
            "Publishing repository",
            HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                // A newly opened repository may still be loading its first refs snapshot.
                if refs::remotes(&ctx.paths)?.iter().any(|r| r.name == "origin") {
                    return Err(GitError::new(GitErrorKind::InvalidArgument, "This repository already has an origin remote."));
                }
                let head = refs::head(&ctx.paths)?;
                let repo = match gh.create_repository(&o.name, o.private, o.org.as_deref(), &o.description).await {
                    Ok(r) => r,
                    Err(e) => return Err(GitError::new(GitErrorKind::Other, e.to_string())),
                };
                if !url::valid_github_clone_url(&repo.clone_url) {
                    return Err(GitError::new(GitErrorKind::InvalidArgument, "GitHub returned an invalid clone URL for the new repository."));
                }
                ops::add_remote(&ctx.runner, ctx.wd(), "origin", &repo.clone_url).await?;
                // If the push fails the repo and remote stay; Push retries (F1).
                if let Some(b) = head.branch().filter(|_| !head.is_unborn()) {
                    let opts = ops::PushOptions { set_upstream: true, ..Default::default() };
                    ops::push(&ctx.runner, ctx.wd(), "origin", b, b, &opts, None, &net).await?;
                }
                Ok(repo.html_url)
            },
            |e, repo_id, r| match r {
                Ok(u) => e.toast(format!("Published to {u}")),
                Err(err) => e.network_error(repo_id, "Couldn't publish the repository", &err),
            },
        );
    }

    // ------------------------------------------------------- pull requests

    /// F7's base for the selected repo (R-42). While whether `upstream` is
    /// `origin`'s fork parent isn't known, that's `origin`.
    fn pr_base(&self) -> Option<(String, String, String)> {
        self.pr_base_choice(self.repo()?.id).map(PrBase::resolved)
    }

    fn pr_base_choice(&self, id: RepoId) -> Option<PrBase> {
        let override_remote = self.store.answer(id, PR_BASE_KEY).ok().flatten();
        let r = self.repo_if(id)?;
        let parent = r.remote_owner_repo("origin").and_then(|o| self.fork_parent(&o));
        choose_pr_base(&r.remotes, override_remote.as_deref(), parent.as_ref().map(|p| p.as_deref()))
    }

    /// What GitHub said about `origin`'s fork parent: in memory, else from
    /// the cache while it's fresh (R-42).
    fn fork_parent(&self, origin: &str) -> Option<Option<String>> {
        if let Some(p) = self.fork_parents.get(origin) {
            return Some(p.clone());
        }
        let (json, _, at) = self.store.cache_get(&fork_cache_key(origin)).ok().flatten()?;
        if crate::controller::now() - at > FORK_PARENT_TTL_SECS {
            return None;
        }
        serde_json::from_str::<ForkParent>(&json).ok().map(|p| p.parent)
    }

    /// Asks GitHub whether `origin` (owner/repo) is a fork, then refreshes
    /// the PR list again. `false` when a recent lookup failed, so the
    /// fallback base is used for now.
    fn start_fork_check(&mut self, origin: String, user: bool) -> bool {
        self.start_fork_check_inner(origin, user, false)
    }

    fn start_fork_check_inner(&mut self, origin: String, user: bool, retried: bool) -> bool {
        if self.fork_checks_running.contains(&origin) {
            return true;
        }
        if self.fork_check_failed.get(&origin).is_some_and(|t| t.elapsed() < FORK_CHECK_RETRY) {
            return false;
        }
        let Some((o, n)) = origin.split_once('/').map(|(o, n)| (o.to_string(), n.to_string())) else { return false };
        self.fork_checks_running.insert(origin.clone());
        let gh = self.github.clone();
        let auth_gen = self.auth_gen;
        self.spawn(async move { gh.repository(&o, &n).await }, move |e, r| {
            e.fork_checks_running.remove(&origin);
            // R-40: signed in or out meanwhile. What the old account could
            // see isn't cached, and the new sign-in refreshes on its own.
            if e.auth_gen != auth_gen {
                return;
            }
            if !retried && matches!(r, Err(ApiError::Unauthorized)) && e.auth.as_ref().is_some_and(StoredAuth::can_refresh) {
                e.refresh_auth(Some(Box::new(move |e, outcome| {
                    if e.auth_gen == auth_gen && outcome == RefreshOutcome::Refreshed {
                        e.start_fork_check_inner(origin, user, true);
                    }
                })));
                return;
            }
            match r {
                Ok(repo) => {
                    let parent = repo.parent.map(|p| p.full_name.to_ascii_lowercase());
                    if let Ok(json) = serde_json::to_string(&ForkParent { parent: parent.clone() }) {
                        let _ = e.store.cache_put(&fork_cache_key(&origin), &json, None);
                    }
                    e.fork_check_failed.remove(&origin);
                    e.fork_parents.insert(origin, parent);
                }
                Err(err) => {
                    e.note_rate_limit(&err);
                    tracing::info!(error = %err, "couldn't tell whether origin is a fork");
                    e.fork_check_failed.insert(origin, Instant::now());
                }
            }
            e.refresh_pull_requests(user);
        });
        true
    }

    /// F7's per-repo base override (R-42); `None` is automatic.
    pub fn set_pr_base_remote(&mut self, repo_id: RepoId, remote: Option<String>) {
        let Some(r) = self.repo_if(repo_id) else { return };
        if let Some(name) = &remote {
            if r.remote_owner_repo(name).is_none() {
                self.error_text("Couldn't change where pull requests come from", &format!("{name} isn't a GitHub remote."), None);
                return;
            }
        }
        if let Err(err) = self.store.set_answer(repo_id, PR_BASE_KEY, remote.as_deref()) {
            self.error_text("Couldn't change where pull requests come from", &err.to_string(), None);
            return;
        }
        if let Some(r) = self.repo_mut() {
            r.prs = PrState { base_override: remote, ..PrState::default() };
        }
        self.refresh_pull_requests(true);
    }

    pub fn refresh_pull_requests(&mut self, user: bool) {
        self.refresh_pull_requests_inner(user, false);
    }

    fn refresh_pull_requests_inner(&mut self, user: bool, retried: bool) {
        if self.token.is_none() || !self.state.focused && !user {
            return;
        }
        // R-107: GitHub said to wait; background polls just skip.
        if let Some(wait) = self.rate_limit_wait() {
            if user {
                self.toast(rate_limit_message(wait));
            }
            return;
        }
        let Some(id) = self.repo().map(|r| r.id) else { return };
        if !retried && (self.refresh_in_flight || self.auth.as_ref().is_some_and(|a| a.needs_refresh(crate::controller::now(), CREDENTIAL_REFRESH_LEAD_SECS))) {
            let auth_gen = self.auth_gen;
            self.refresh_auth(Some(Box::new(move |e, outcome| {
                if e.auth_gen == auth_gen && e.is_current(id) {
                    match outcome {
                        RefreshOutcome::Refreshed => e.refresh_pull_requests_inner(user, true),
                        RefreshOutcome::TransientError if user => {
                            if let Some(r) = e.repo_mut_if(id) {
                                r.prs.error = Some("Couldn't refresh your GitHub sign-in. Check your connection and try again.".into());
                            }
                        }
                        RefreshOutcome::TransientError | RefreshOutcome::Expired => {}
                    }
                }
            })));
            return;
        }
        let override_remote = self.store.answer(id, PR_BASE_KEY).ok().flatten();
        if let Some(r) = self.repo_mut() {
            r.prs.base_override = override_remote;
        }
        if self.repo().is_some_and(|r| r.prs.loading) {
            return;
        }
        let (owner, name, remote) = match self.pr_base_choice(id) {
            None => return,
            Some(PrBase::VerifyFork { origin, fallback }) => {
                if self.start_fork_check(origin, user) {
                    return;
                }
                fallback.resolved()
            }
            Some(b) => b.resolved(),
        };
        let Some(r) = self.repo_mut() else { return };
        let owner_repo = format!("{owner}/{name}");
        if r.prs.owner_repo.as_deref().is_some_and(|x| x != owner_repo) {
            // A list from another repo means nothing here (R-39, R-42).
            r.prs = PrState { base_override: r.prs.base_override.take(), ..PrState::default() };
        }
        r.prs.loading = true;
        r.prs.base_repo = Some((owner.clone(), name.clone()));
        r.prs.base_remote = Some(remote);
        self.last_pr_refresh = Some(Instant::now());
        let gh = self.github.clone();
        let (o2, n2) = (owner.clone(), name.clone());
        let auth_gen = self.auth_gen;
        self.spawn(async move { gh.pull_requests(&o2, &n2).await }, move |e, res| e.finish_pr_refresh_inner(id, auth_gen, (owner, name), user, retried, res));
    }

    /// Applies a PR list fetched for `id`'s `base` while `auth_gen` was
    /// current.
    #[cfg(test)]
    pub(crate) fn finish_pr_refresh(&mut self, id: RepoId, auth_gen: u64, base: (String, String), res: Result<Vec<PullRequest>, ApiError>) {
        self.finish_pr_refresh_inner(id, auth_gen, base, false, false, res);
    }

    fn finish_pr_refresh_inner(
        &mut self,
        id: RepoId,
        auth_gen: u64,
        base: (String, String),
        user: bool,
        retried: bool,
        res: Result<Vec<PullRequest>, ApiError>,
    ) {
        let owner_repo = format!("{}/{}", base.0, base.1);
        // R-40: a list fetched with a previous account's token must never
        // show for the new one. Only stop the spinner for it.
        if self.auth_gen != auth_gen {
            if let Some(r) = self.repo_mut().filter(|r| r.id == id && r.prs.base_repo.as_ref() == Some(&base)) {
                r.prs.loading = false;
            }
            return;
        }
        if let Err(err) = &res {
            self.note_rate_limit(err);
        }
        let wait = self.rate_limit_wait().unwrap_or(DEFAULT_RATE_LIMIT_BACKOFF);
        let can_refresh = self.auth.as_ref().is_some_and(StoredAuth::can_refresh);
        {
            let Some(r) = self.repo_mut().filter(|r| r.id == id) else { return };
            // The base changed while this loaded: it isn't this list (R-42).
            if r.prs.base_repo.as_ref() != Some(&base) {
                return;
            }
            r.prs.loading = false;
        }
        if !retried && matches!(res, Err(ApiError::Unauthorized)) && can_refresh {
            self.refresh_auth(Some(Box::new(move |e, outcome| {
                if e.auth_gen == auth_gen && e.is_current(id) {
                    match outcome {
                        RefreshOutcome::Refreshed => e.refresh_pull_requests_inner(user, true),
                        RefreshOutcome::TransientError => {
                            if let Some(r) = e.repo_mut_if(id) {
                                r.prs.error = Some("Couldn't refresh your GitHub sign-in. Check your connection and try again.".into());
                            }
                        }
                        RefreshOutcome::Expired => {}
                    }
                }
            })));
            return;
        }
        let Some(r) = self.repo_mut().filter(|r| r.id == id) else { return };
        match res {
            Ok(list) => {
                // R-108: a new push gets new check runs, which may be
                // re-runnable even if the old ones weren't.
                let old = Arc::clone(&r.prs.list);
                r.prs.rerun_denied.retain(|n| {
                    let head = |l: &[PullRequest]| l.iter().find(|p| p.number == *n).map(|p| p.head_oid.clone());
                    head(&old) == head(&list)
                });
                r.prs.list = Arc::new(list);
                r.prs.owner_repo = Some(owner_repo);
                r.prs.fetched_at = Some(Instant::now());
                r.prs.error = None;
            }
            Err(ApiError::RateLimited { .. }) => {
                r.prs.error = Some(rate_limit_message(wait));
            }
            Err(err) => {
                r.prs.error = Some(err.to_string());
                if matches!(err, ApiError::Unauthorized | ApiError::SsoRequired { .. }) {
                    self.api_error("Couldn't load pull requests", &err);
                }
            }
        }
    }

    /// Check out a PR (F7): same-repo PRs track `<base remote>/<head>`;
    /// fork PRs get a `gh-rustop-fork-<owner>` remote and `pr/<n>`;
    /// deleted forks fetch `refs/pull/<n>/head`.
    pub fn checkout_pr(&mut self, number: u64, name_override: Option<String>) -> CheckoutStart {
        let title = "Couldn't check out the pull request";
        let Some(r) = self.repo() else { return CheckoutStart::Refused };
        let Some(pr) = r.prs.list.iter().find(|p| p.number == number).cloned() else {
            self.error_text(title, &format!("Pull request #{number} wasn't found. Refresh the list and try again."), None);
            return CheckoutStart::Refused;
        };
        if !url::valid_branch_name(&pr.head_ref) {
            self.error_text(title, "GitHub returned an invalid branch name for the pull request.", None);
            return CheckoutStart::Refused;
        }
        let Some(base_remote) = r.prs.base_remote.clone() else { return CheckoutStart::Refused };
        let base_url = r.remotes.iter().find(|x| x.name == base_remote).and_then(|x| x.fetch_url.clone()).unwrap_or_default();
        let ssh = base_url.starts_with("git@") || base_url.starts_with("ssh://");
        let fork = if pr.is_cross_repository && pr.head_repo.is_some() {
            let Some(owner) = pr.head_owner.as_deref().filter(|o| url::valid_name_component(o)) else {
                self.error_text(title, "GitHub returned an invalid repository owner for the fork.", None);
                return CheckoutStart::Refused;
            };
            let fork_url = if ssh { &pr.head_repo_ssh_url } else { &pr.head_repo_clone_url };
            let Some(fork_url) = fork_url else {
                self.error_text(title, "The fork's URL is unknown.", None);
                return CheckoutStart::Refused;
            };
            if !url::valid_github_clone_url(fork_url) {
                self.error_text(title, "GitHub returned an invalid clone URL for the fork.", None);
                return CheckoutStart::Refused;
            }
            let fork_url = if !ssh && !fork_url.ends_with(".git") { format!("{fork_url}.git") } else { fork_url.clone() };
            Some((format!("gh-rustop-fork-{owner}"), fork_url))
        } else {
            None
        };
        let local = name_override.clone().unwrap_or_else(|| if pr.is_cross_repository { format!("pr/{number}") } else { pr.head_ref.clone() });
        // Name clash: exists and tracks something else → ask (F7).
        let expected_upstream = if pr.is_cross_repository {
            fork.as_ref().map(|(remote, _)| format!("refs/remotes/{remote}/{}", pr.head_ref))
        } else {
            Some(format!("refs/remotes/{base_remote}/{}", pr.head_ref))
        };
        let link = self.current_link(r.id);
        if let Some(existing) = r.branches.iter().find(|b| !b.is_remote && b.name == local) {
            // R-39/R-41/R-42: reuse it only if it's this PR's branch. One
            // with no upstream (e.g. an earlier `pr/<n>` from another base
            // repo's pull ref) counts only when it's at the PR's head, or
            // for a deleted fork when there's only one GitHub repo it could
            // have come from.
            let is_this_pr = match &existing.upstream {
                Some(_) => existing.upstream == expected_upstream,
                None => pr.head_oid.as_deref() == Some(existing.oid.as_str()) || (expected_upstream.is_none() && r.github_remotes().len() <= 1),
            };
            if !is_this_pr && name_override.is_none() {
                self.set_prompt(Prompt::PrBranchName { number, suggestion: format!("{local}-2"), link }, Some(r.id));
                return CheckoutStart::Queued;
            }
            return self.switch_to(SwitchTarget::Branch(local), None);
        }
        let net = self.network_config();
        let store = self.store.clone();
        let local2 = local.clone();
        self.run_op(
            &format!("Fetching pull request #{number}"),
            HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                let wd = ctx.wd().to_path_buf();
                let target = match (pr.is_cross_repository, fork) {
                    (false, _) => {
                        ops::fetch_refspec(&ctx.runner, &wd, &base_remote, &format!("+refs/heads/{0}:refs/remotes/{base_remote}/{0}", pr.head_ref), &net)
                            .await?;
                        SwitchTarget::Track(local2, format!("refs/remotes/{base_remote}/{}", pr.head_ref))
                    }
                    (true, Some((remote, fork_url))) => {
                        let remotes = refs::remotes(&ctx.paths).unwrap_or_default();
                        if !remotes.iter().any(|r| r.name == remote) {
                            ops::add_remote(&ctx.runner, &wd, &remote, &fork_url).await?;
                        }
                        let _ = store.touch_fork_remote(ctx.repo_id, &remote);
                        ops::fetch_refspec(&ctx.runner, &wd, &remote, &format!("+refs/heads/{0}:refs/remotes/{remote}/{0}", pr.head_ref), &net).await?;
                        SwitchTarget::Track(local2, format!("refs/remotes/{remote}/{}", pr.head_ref))
                    }
                    (true, None) => {
                        // Deleted fork: read-only from refs/pull/<n>/head, no upstream.
                        // Never force over an existing local branch (R-13).
                        crate::links::fetch_pull_head_into(&ctx, &base_remote, number, &local2, &net).await?;
                        SwitchTarget::Branch(local2)
                    }
                };
                // What was fetched, so a background checkout can check the
                // ref still points there (R-157).
                let fetched_ref = match &target {
                    SwitchTarget::Track(_, remote_ref) => remote_ref.clone(),
                    SwitchTarget::Branch(b) => format!("refs/heads/{b}"),
                    _ => String::new(),
                };
                let fetched = commit::rev_parse_opt(&ctx.runner, &wd, &format!("{fetched_ref}^{{commit}}")).await?;
                Ok((target, fetched, ctx.paths.clone()))
            },
            move |e, repo_id, r| match r {
                Ok((target, fetched, paths)) => {
                    if e.is_current(repo_id) {
                        let start = e.with_link(link, |e| e.switch_to(target, None));
                        e.after_link_switch_started(repo_id, link, start);
                    } else if e.state.repo_entry(repo_id).is_none() {
                        // R-157: removed from the list while fetching.
                        tracing::info!(repo_id, "dropped a pull request checkout for a removed repo");
                    } else {
                        // R-157: the user switched repos meanwhile. Finish on
                        // this repo, never the one selected now.
                        e.take_link_file(repo_id, link);
                        e.switch_unselected_repo(repo_id, paths, target, fetched, number);
                    }
                }
                Err(err) => {
                    e.take_link_file(repo_id, link);
                    e.network_error(repo_id, title, &err)
                }
            },
        );
        CheckoutStart::Queued
    }

    /// Checks out a fetched pull request's branch in `repo_id`, a repo that
    /// isn't selected any more (R-157). Only when its working tree has no
    /// uncommitted changes and nothing is in progress, since nobody is there
    /// to answer the usual questions; otherwise it says where the branch is.
    ///
    /// Only while the fetched ref still points at `fetched`, and never over
    /// an ignored file in the way (`--no-overwrite-ignore`).
    pub(crate) fn switch_unselected_repo(
        &mut self,
        repo_id: RepoId,
        paths: gh_rustop_git::RepoPaths,
        target: SwitchTarget,
        fetched: Option<String>,
        number: u64,
    ) {
        let (SwitchTarget::Branch(local) | SwitchTarget::Track(local, _)) = &target else { return };
        let local = local.clone();
        let name = self.state.repo_entry(repo_id).map(|r| r.record.name.clone()).unwrap_or_else(|| "the other repository".into());
        let ctx = crate::controller::OpCtx { runner: self.runner.clone(), paths, store: self.store.clone(), repo_id, exe: self.exe.clone() };
        let key = crate::controller::QueueKey::Repo(ctx.paths.common_dir.clone());
        self.repo_common_dirs.insert(repo_id, ctx.paths.common_dir.clone());
        self.enqueue_write(
            key,
            Some(repo_id),
            Some(&format!("Checking out pull request #{number}")),
            async move {
                let wd = ctx.wd();
                let unmerged = !ctx.runner.cmd(wd).args(["ls-files", "-u", "-z"]).run().await?.stdout.is_empty();
                let saved: Option<gh_rustop_git::conflict::OperationKind> = ctx.store.operation(repo_id).ok().flatten();
                if gh_rustop_git::conflict::detect_operation(&ctx.paths, unmerged, saved.as_ref()).is_some() {
                    return Ok(false);
                }
                let dirty = !ctx.runner.cmd(wd).args(["status", "--porcelain", "-z", "--untracked-files=no", "--ignore-submodules=none"]).run().await?.stdout.is_empty();
                if dirty {
                    return Ok(false);
                }
                let (refname, track) = match &target {
                    SwitchTarget::Track(local, remote_ref) => (remote_ref.clone(), Some((local.as_str(), remote_ref.as_str()))),
                    SwitchTarget::Branch(b) => (format!("refs/heads/{b}"), None),
                    _ => return Ok(false),
                };
                let now = commit::rev_parse_opt(&ctx.runner, wd, &format!("{refname}^{{commit}}")).await?;
                if fetched.is_none() || now != fetched {
                    return Err(GitError::new(
                        GitErrorKind::HeadMoved,
                        format!("{} changed after it was fetched, so it wasn't checked out.", refname.trim_start_matches("refs/heads/").trim_start_matches("refs/remotes/")),
                    ));
                }
                match track {
                    Some((local, remote_ref)) => ops::checkout_keep_ignored(&ctx.runner, wd, local, Some(remote_ref)).await?,
                    None => ops::checkout_keep_ignored(&ctx.runner, wd, refname.trim_start_matches("refs/heads/"), None).await?,
                }
                Ok::<_, GitError>(true)
            },
            move |e, r| match r {
                Ok(true) => e.toast(format!("Checked out pull request #{number} in {name}")),
                Ok(false) => e.notice(
                    format!("Pull request #{number} was fetched into {local} in {name}, but not checked out because that repository has uncommitted changes or an operation in progress."),
                    vec![],
                ),
                Err(err) => e.repo_error(repo_id, "Couldn't check out the pull request", &err),
            },
        );
    }

    pub fn rerun_failed_checks(&mut self, number: u64) {
        self.rerun_failed_checks_inner(number, false);
    }

    fn rerun_failed_checks_inner(&mut self, number: u64, retried: bool) {
        let Some(r) = self.repo() else { return };
        let Some(pr) = r.prs.list.iter().find(|p| p.number == number).cloned() else { return };
        let Some((owner, name)) = r.prs.base_repo.clone() else { return };
        let id = r.id;
        if let Some(wait) = self.rate_limit_wait() {
            self.toast(rate_limit_message(wait));
            return;
        }
        let (runs, suites) = rerun_targets(&pr);
        if runs.is_empty() && suites.is_empty() {
            self.toast("None of the failed checks can be re-run from gh-rustop");
            return;
        }
        if !retried && (self.refresh_in_flight || self.auth.as_ref().is_some_and(|a| a.needs_refresh(crate::controller::now(), CREDENTIAL_REFRESH_LEAD_SECS))) {
            let auth_gen = self.auth_gen;
            self.refresh_auth(Some(Box::new(move |e, outcome| {
                if e.auth_gen == auth_gen && e.is_current(id) && outcome != RefreshOutcome::Expired {
                    e.rerun_failed_checks_inner(number, true);
                }
            })));
            return;
        }
        let gh = self.github.clone();
        let auth_gen = self.auth_gen;
        self.spawn(
            async move {
                let mut out = RerunOutcome::default();
                let record = |r: Result<(), ApiError>, out: &mut RerunOutcome| match r {
                    Ok(()) => out.started += 1,
                    // No permission to re-run it (or it can't be seen).
                    Err(ApiError::Forbidden(_) | ApiError::NotFound) => out.denied += 1,
                    Err(e) => out.err = Some(e),
                };
                for run in runs {
                    let r = gh.rerun_failed_jobs(&owner, &name, run).await;
                    record(r, &mut out);
                }
                for s in suites {
                    let r = gh.rerequest_check_suite(&owner, &name, s).await;
                    record(r, &mut out);
                }
                out
            },
            move |e, out| {
                if e.auth_gen != auth_gen {
                    return;
                }
                if !retried && out.started == 0 && matches!(out.err, Some(ApiError::Unauthorized)) && e.auth.as_ref().is_some_and(StoredAuth::can_refresh) {
                    e.refresh_auth(Some(Box::new(move |e, outcome| {
                        if e.auth_gen == auth_gen && e.is_current(id) {
                            match outcome {
                                RefreshOutcome::Refreshed => e.rerun_failed_checks_inner(number, true),
                                RefreshOutcome::TransientError => {
                                    e.error_text(
                                        "Couldn't re-run the checks",
                                        "Couldn't refresh your GitHub sign-in. Check your connection and try again.",
                                        None,
                                    );
                                }
                                RefreshOutcome::Expired => {}
                            }
                        }
                    })));
                    return;
                }
                e.finish_rerun(id, number, out);
            },
        );
    }

    /// Records a re-run's refusals by PR number, which is what the Checks
    /// dialog looks up, and says what happened (R-108).
    pub(crate) fn finish_rerun(&mut self, id: RepoId, number: u64, out: RerunOutcome) {
        if let Some(r) = self.repo_mut().filter(|r| r.id == id) {
            // R-108: only a PR none of whose checks could be re-run is
            // marked; a partial success keeps re-runs available.
            if out.started > 0 {
                r.prs.rerun_denied.remove(&number);
            } else if out.denied > 0 {
                r.prs.rerun_denied.insert(number);
            }
        }
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        match (&out.err, out.started, out.denied) {
            (Some(err), 0, _) => self.api_error("Couldn't re-run the checks", err),
            (Some(err), started, _) => {
                self.note_rate_limit(err);
                self.toast(format!("Re-running {started} failed check{} of #{number}; others couldn't be re-run: {err}", plural(started)));
            }
            (None, 0, _) => self.toast(format!("GitHub didn't allow re-running the failed checks of #{number}")),
            (None, started, 0) => self.toast(format!("Re-running {started} failed check{} of #{number}", plural(started))),
            (None, started, denied) => {
                self.toast(format!("Re-running {started} failed check{} of #{number}; GitHub didn't allow re-running {denied}", plural(started)))
            }
        }
        if self.is_current(id) && self.rate_limit_wait().is_none() {
            self.refresh_pull_requests(true);
        }
    }

    /// Opens GitHub's compare page, publishing the branch first (F7).
    pub fn create_pull_request(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(info) = r.current_branch_info().cloned() else { return };
        if info.upstream.is_none() {
            self.publish_branch(Some(Action::CreatePullRequest));
            return;
        }
        let Some((owner, name, base_remote)) = self.pr_base() else {
            self.error_text("Couldn't create a pull request", "This repository isn't on GitHub.", None);
            return;
        };
        let up_remote = info.upstream_remote.clone().unwrap_or_default();
        let head_owner = if up_remote != base_remote {
            r.remotes.iter().find(|x| x.name == up_remote).and_then(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of)).map(|(o, _)| o)
        } else {
            None
        };
        // Base: the base remote's default branch.
        let head_file = r.paths.common_dir.join("refs/remotes").join(&base_remote).join("HEAD");
        let base = std::fs::read_to_string(head_file)
            .ok()
            .and_then(|s| s.trim().strip_prefix(&format!("ref: refs/remotes/{base_remote}/")).map(String::from))
            .unwrap_or_else(|| "main".into());
        let head = info.upstream_branch.clone().unwrap_or(info.name.clone());
        let u = url::compare_url(&owner, &name, &base, head_owner.as_deref(), &head);
        if let Err(err) = launch::open_url(&u) {
            self.error_text("Couldn't open the browser", &err.to_string(), None);
        }
    }

    /// F2: warn before committing to a protected branch.
    pub fn check_protected_branch(&mut self) {
        self.check_protected_branch_inner(false);
    }

    fn check_protected_branch_inner(&mut self, retried: bool) {
        // A background check: skipped while rate limited (R-107).
        if self.token.is_none() || self.rate_limit_wait().is_some() {
            return;
        }
        let Some(r) = self.repo() else { return };
        let Some(info) = r.current_branch_info().cloned() else { return };
        let Some(remote) = info.upstream_remote.clone() else { return };
        let Some((o, n)) = r.remotes.iter().find(|x| x.name == remote).and_then(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of)) else { return };
        let branch = info.upstream_branch.clone().unwrap_or(info.name.clone());
        let id = r.id;
        let local = info.name.clone();
        if !retried && (self.refresh_in_flight || self.auth.as_ref().is_some_and(|a| a.needs_refresh(crate::controller::now(), CREDENTIAL_REFRESH_LEAD_SECS))) {
            let auth_gen = self.auth_gen;
            self.refresh_auth(Some(Box::new(move |e, outcome| {
                if e.auth_gen == auth_gen && e.is_current(id) && outcome == RefreshOutcome::Refreshed {
                    e.check_protected_branch_inner(true);
                }
            })));
            return;
        }
        let gh = self.github.clone();
        let auth_gen = self.auth_gen;
        self.spawn(async move { gh.is_branch_protected(&o, &n, &branch).await }, move |e, res| {
            // R-40: another account's answer means nothing now.
            if e.auth_gen != auth_gen {
                return;
            }
            if !retried && matches!(res, Err(ApiError::Unauthorized)) && e.auth.as_ref().is_some_and(StoredAuth::can_refresh) {
                e.refresh_auth(Some(Box::new(move |e, outcome| {
                    if e.auth_gen == auth_gen && e.is_current(id) && outcome == RefreshOutcome::Refreshed {
                        e.check_protected_branch_inner(true);
                    }
                })));
                return;
            }
            if let Err(err) = &res {
                e.note_rate_limit(err);
            }
            if let Some(r) = e.repo_mut().filter(|r| r.id == id && r.current_branch() == Some(local.as_str())) {
                r.protected_branch = res.ok();
            }
        });
    }
}

fn default_clone_folder() -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    let docs = home.join("Documents");
    if docs.is_dir() { docs.join("GitHub") } else { home.join("GitHub") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gh_rustop_git::refs::Remote;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn remote(name: &str, u: &str) -> Remote {
        Remote { name: name.into(), fetch_url: Some(u.into()), push_url: None }
    }

    fn base(o: &str, n: &str, r: &str) -> PrBase {
        PrBase::Use(o.into(), n.into(), r.into())
    }

    // R-42: `upstream` is the PR base only when GitHub says `origin` is its
    // fork; a per-repo override wins.
    #[test]
    fn pr_base_uses_upstream_only_for_a_confirmed_fork_parent() {
        let remotes = vec![remote("origin", "https://github.com/Me/Tool.git"), remote("upstream", "git@github.com:Parent/Tool.git")];
        // Unknown yet: verify, with origin meanwhile.
        assert_eq!(
            choose_pr_base(&remotes, None, None),
            Some(PrBase::VerifyFork { origin: "me/tool".into(), fallback: Box::new(base("me", "tool", "origin")) })
        );
        // Not a fork: an unrelated `upstream` is ignored.
        assert_eq!(choose_pr_base(&remotes, None, Some(None)), Some(base("me", "tool", "origin")));
        // A fork of something else.
        assert_eq!(choose_pr_base(&remotes, None, Some(Some("someone/else"))), Some(base("me", "tool", "origin")));
        // Confirmed fork of `upstream` (case-insensitively).
        assert_eq!(choose_pr_base(&remotes, None, Some(Some("parent/tool"))), Some(base("parent", "tool", "upstream")));
        // The user's choice wins either way.
        assert_eq!(choose_pr_base(&remotes, Some("origin"), Some(Some("parent/tool"))), Some(base("me", "tool", "origin")));
        assert_eq!(choose_pr_base(&remotes, Some("upstream"), Some(None)), Some(base("parent", "tool", "upstream")));
        // An override naming a missing or non-GitHub remote is ignored.
        let mut more = remotes.clone();
        more.push(remote("mirror", "https://gitlab.com/me/tool.git"));
        assert_eq!(choose_pr_base(&more, Some("mirror"), Some(None)), Some(base("me", "tool", "origin")));
        assert_eq!(choose_pr_base(&more, Some("gone"), Some(None)), Some(base("me", "tool", "origin")));
        // Only one GitHub remote: no question to ask.
        assert_eq!(choose_pr_base(&[remote("upstream", "https://github.com/p/t")], None, None), Some(base("p", "t", "upstream")));
        assert_eq!(choose_pr_base(&[remote("fork", "https://github.com/p/t")], None, None), Some(base("p", "t", "fork")));
        assert_eq!(choose_pr_base(&[remote("origin", "https://gitlab.com/p/t")], None, None), None);
    }

    // R-135: the deadline counts from when the code arrived, and nothing is
    // polled at or after it.
    #[tokio::test(start_paused = true)]
    async fn device_flow_stops_polling_at_the_deadline() {
        let polls = Arc::new(AtomicUsize::new(0));
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_secs(12);
        let p = polls.clone();
        let out = poll_device_flow(deadline, 5, move || {
            p.fetch_add(1, Ordering::SeqCst);
            async { Ok(DevicePoll::Pending) }
        })
        .await;
        assert_eq!(out, DeviceOutcome::Expired);
        assert_eq!(polls.load(Ordering::SeqCst), 2, "polls at 5 s and 10 s only");
        assert!(tokio::time::Instant::now() < deadline);

        // Already too late for one interval (e.g. the browser took long to
        // open): no poll at all.
        let p = polls.clone();
        let out = poll_device_flow(tokio::time::Instant::now() + Duration::from_secs(3), 5, move || {
            p.fetch_add(1, Ordering::SeqCst);
            async { Ok(DevicePoll::Pending) }
        })
        .await;
        assert_eq!(out, DeviceOutcome::Expired);
        assert_eq!(polls.load(Ordering::SeqCst), 2);

        // slow_down stretches the interval; a token ends it.
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let t0 = tokio::time::Instant::now();
        let out = poll_device_flow(t0 + Duration::from_secs(900), 5, move || {
            let i = n2.fetch_add(1, Ordering::SeqCst);
            async move { Ok(if i == 0 { DevicePoll::SlowDown(10) } else { DevicePoll::Token(OAuthToken::plain("t")) }) }
        })
        .await;
        assert_eq!(out, DeviceOutcome::Token(OAuthToken::plain("t")));
        assert_eq!(tokio::time::Instant::now() - t0, Duration::from_secs(15));
    }

    #[test]
    fn stored_auth_round_trips_plain_and_refreshable_secrets() {
        let plain = StoredAuth::plain("ghp_plain12345678".into());
        assert_eq!(plain.to_keychain_secret(), "ghp_plain12345678");
        assert_eq!(StoredAuth::from_keychain_secret("ghp_plain12345678".into()), plain);
        assert!(!plain.can_refresh());
        assert!(!plain.needs_refresh(1_700_000_000, PROACTIVE_REFRESH_LEAD_SECS));

        let oauth = StoredAuth::from_oauth(
            OAuthToken {
                access_token: "gho_secret_access_9999".into(),
                expires_in: Some(28_800),
                refresh_token: Some("ghr_secret_refresh_8888".into()),
                refresh_token_expires_in: Some(15_897_600),
            },
            "Ov23test".into(),
            1_700_000_000,
        );
        assert!(oauth.can_refresh());
        assert!(!oauth.needs_refresh(1_700_000_000, PROACTIVE_REFRESH_LEAD_SECS));
        assert!(oauth.needs_refresh(1_700_028_000, PROACTIVE_REFRESH_LEAD_SECS));
        let encoded = oauth.to_keychain_secret();
        assert!(encoded.starts_with('{'));
        assert_eq!(StoredAuth::from_keychain_secret(encoded), oauth);

        let dbg = format!("{oauth:?}");
        assert!(!dbg.contains("gho_secret_access_9999") && !dbg.contains("ghr_secret_refresh_8888"), "{dbg}");
    }

    #[test]
    fn rerun_targets_dedupe_runs_and_suites() {
        let check = |state, run, suite| gh_rustop_github::Check {
            name: "c".into(),
            state,
            details_url: None,
            started_at: None,
            completed_at: None,
            workflow_run_id: run,
            check_suite_id: suite,
            app: None,
        };
        let pr = PullRequest {
            number: 7,
            title: String::new(),
            url: String::new(),
            is_draft: false,
            author: None,
            author_avatar: None,
            created_at: String::new(),
            updated_at: String::new(),
            review_decision: None,
            head_ref: "b".into(),
            base_ref: "main".into(),
            head_repo: None,
            head_repo_clone_url: None,
            head_repo_ssh_url: None,
            head_owner: None,
            is_cross_repository: false,
            maintainer_can_modify: false,
            head_oid: None,
            checks_state: None,
            checks: vec![
                check(CheckState::Failure, Some(1), Some(10)),
                check(CheckState::Failure, Some(1), Some(10)),
                check(CheckState::Error, None, Some(20)),
                check(CheckState::Failure, None, Some(20)),
                check(CheckState::Success, Some(2), Some(30)),
                check(CheckState::Failure, None, None),
            ],
        };
        assert_eq!(rerun_targets(&pr), (vec![1], vec![20]));
    }

    #[test]
    fn rate_limit_messages_round_up() {
        assert!(rate_limit_message(Duration::from_secs(1)).ends_with("in 1 minute."));
        assert!(rate_limit_message(Duration::from_secs(61)).ends_with("in 2 minutes."));
    }
}
