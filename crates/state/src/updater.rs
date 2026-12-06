//! In-app update checks, verified background/manual downloads, and installation
//! handoff (§11.3).

use std::cmp::Ordering;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use gh_rustop_github::{Conditional, GitHub, Release};
use gh_rustop_platform::updater::{self, ApplyError, InstallKind};

use crate::controller::{Engine, Msg};
use crate::model::{StagedUpdate, UpdateRelease, UpdateStatus};

const RELEASE_REPO: &str = match option_env!("GH_RUSTOP_RELEASE_REPO") {
    Some(r) => r,
    None => "aaroncchung/gh-rustop",
};

/// SQLite cache key for the latest GitHub Release payload (v2 includes assets
/// and release notes).
const RELEASE_CACHE_KEY: &str = "latest_release_v2";

/// Minimum interval between progress snapshots published to the UI.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

fn release_owner_repo() -> (String, String) {
    let (owner, repo) = RELEASE_REPO.split_once('/').unwrap_or(("", ""));
    (owner.to_string(), repo.to_string())
}

fn unique_part_path(staged: &Path) -> PathBuf {
    let mut os: OsString = staged.as_os_str().to_os_string();
    os.push(format!(".part.{}.{}", std::process::id(), rand::random::<u32>()));
    PathBuf::from(os)
}

impl Engine {
    fn updater_github(&self) -> GitHub {
        let gh = GitHub::new(None);
        match &self.api_base {
            Some(base) => gh.with_api_base(base),
            None => gh,
        }
    }

    /// §11.3: checks GitHub Releases at most once a day with an ETag (skipped
    /// on apt-managed Ubuntu installs unless triggered manually, which shows
    /// apt instructions instead).
    pub fn check_updates(&mut self, user: bool) {
        self.last_update_check = Some(Instant::now());
        if !self.state.settings.advanced.check_for_updates && !user {
            return;
        }
        if self.state.update.install_kind == InstallKind::LinuxAptRepo {
            self.state.update.status = UpdateStatus::ManagedByApt;
            if user {
                self.toast("Updates are managed by apt (sudo apt update && sudo apt upgrade gh-rustop)");
            }
            return;
        }
        if matches!(
            self.state.update.status,
            UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Verifying | UpdateStatus::Installing | UpdateStatus::Restarting
        ) {
            return;
        }

        let store = self.store.clone();
        let cached = store.cache_get(RELEASE_CACHE_KEY).ok().flatten();
        if !user {
            if let Some((json, _, at)) = &cached {
                if crate::controller::now() - at < 86_400 {
                    if let Ok(rel) = serde_json::from_str::<Release>(json) {
                        self.apply_release(&rel, false);
                        return;
                    }
                }
            }
        }

        let etag = cached.as_ref().and_then(|c| c.1.clone());
        let cached_json = cached.map(|c| c.0);
        let gh = self.updater_github();
        let (owner, repo) = release_owner_repo();

        self.update_gen += 1;
        let generation = self.update_gen;
        if user {
            self.state.update.status = UpdateStatus::Checking;
        }

        let handle = self.spawn(
            async move {
                match gh.latest_release(&owner, &repo, etag.as_deref()).await {
                    Ok(Conditional::Fresh { value, etag }) => {
                        if let Ok(json) = serde_json::to_string(&value) {
                            let _ = store.cache_put(RELEASE_CACHE_KEY, &json, etag.as_deref());
                        }
                        Ok(Some(value))
                    }
                    Ok(Conditional::NotModified) => {
                        if let Some(j) = &cached_json {
                            let _ = store.cache_put(RELEASE_CACHE_KEY, j, etag.as_deref());
                            let rel = serde_json::from_str::<Release>(j).ok();
                            Ok(rel)
                        } else {
                            Ok(None)
                        }
                    }
                    Err(e) => Err(e.to_string()),
                }
            },
            move |e, res: Result<Option<Release>, String>| {
                if e.update_gen != generation {
                    return;
                }
                e.update_task = None;
                match res {
                    Ok(Some(rel)) => e.apply_release(&rel, user),
                    Ok(None) => {
                        e.state.update.last_checked = Some(crate::controller::now());
                        if user {
                            e.state.update.status = UpdateStatus::UpToDate;
                            e.toast("gh-rustop is up to date");
                        }
                    }
                    Err(err) => {
                        if user {
                            e.state.update.status = UpdateStatus::Error(err);
                        } else {
                            tracing::warn!(error = %err, "background update check failed");
                        }
                    }
                }
            },
        );
        self.update_task = Some(handle);
    }

    fn apply_release(&mut self, rel: &Release, user: bool) {
        self.state.update.last_checked = Some(crate::controller::now());
        let latest = rel.tag_name.trim_start_matches('v');
        if version_newer(latest, env!("CARGO_PKG_VERSION")) {
            let release = build_update_release(rel, self.state.update.install_kind);
            let can_dl = release.can_self_install();
            let already_staged = matches!(
                &self.state.update.status,
                UpdateStatus::ReadyToInstall(s) if s.version == release.version
            );
            let will_auto_download = !already_staged && self.state.settings.advanced.auto_download_updates && can_dl;
            self.cleanup_updates_async(Some(release.version.clone()), !will_auto_download);
            self.state.update.release = Some(release);
            if !already_staged {
                self.state.update.status = UpdateStatus::Available;
                if will_auto_download {
                    self.download_update(false);
                }
            }
        } else {
            self.state.update.release = None;
            self.state.update.status = UpdateStatus::UpToDate;
            self.cleanup_updates_async(None, true);
            if user {
                self.toast("gh-rustop is up to date");
            }
        }
    }

    fn cleanup_updates_async(&self, keep_version: Option<String>, prune_kept_parts: bool) {
        let exe = self.exe.clone();
        let updates_dir = self.dirs.updates();
        if !updates_dir.exists() {
            return;
        }
        let stage_lock = self.update_stage_lock.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = stage_lock.lock();
            updater::cleanup_old_updates(&exe, &updates_dir, keep_version.as_deref(), prune_kept_parts);
        });
    }

    /// Downloads the release's `SHA256SUMS` manifest and package asset, verifies
    /// the SHA-256 digest, and moves the verified package to the staging path.
    pub fn download_update(&mut self, user: bool) {
        if !self.state.update.install_kind.can_self_install() {
            if user {
                self.toast("In-app updates aren't available for this install; open the release page to download");
            }
            return;
        }
        if matches!(self.state.update.status, UpdateStatus::Downloading { .. } | UpdateStatus::Verifying | UpdateStatus::Installing | UpdateStatus::Restarting)
        {
            return;
        }
        let Some(rel) = self.state.update.release.clone() else {
            return;
        };
        let (Some(asset_name), Some(asset_url), Some(checksums_url)) = (rel.asset_name.clone(), rel.asset_url.clone(), rel.checksums_url.clone()) else {
            if user {
                self.state.update.status = UpdateStatus::Error("This release does not include a matching package or checksums for your platform.".into());
            }
            return;
        };
        if matches!(&self.state.update.status, UpdateStatus::ReadyToInstall(s) if s.version == rel.version && s.path.is_file()) {
            return;
        }

        let staged_path = match updater::staging_path(&self.dirs.updates(), &rel.version, &asset_name) {
            Ok(p) => p,
            Err(e) => {
                if user {
                    self.state.update.status = UpdateStatus::Error(e.to_string());
                }
                return;
            }
        };
        let part_path = unique_part_path(&staged_path);
        let cancelled = Arc::new(AtomicBool::new(false));

        self.update_gen += 1;
        let generation = self.update_gen;
        self.update_part_path = Some(part_path.clone());
        self.update_cancel = Some(cancelled.clone());
        self.state.update.status = UpdateStatus::Downloading { downloaded: 0, total: rel.asset_size };

        let gh = self.updater_github();
        let (owner, repo) = release_owner_repo();
        let tx = self.tx.clone();
        let version = rel.version.clone();
        let stage_lock = self.update_stage_lock.clone();

        let handle = self.spawn(
            async move {
                if let Some(parent) = staged_path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|e| format!("couldn't create update staging folder: {e}"))?;
                }

                // 1. Fetch and parse the release's SHA256SUMS manifest.
                let sums_text = gh
                    .download_release_text(&checksums_url, &owner, &repo, updater::MAX_CHECKSUMS_BYTES)
                    .await
                    .map_err(|e| format!("couldn't download release checksums: {e}"))?;
                let sums = updater::parse_sha256sums(&sums_text).map_err(|e| format!("invalid release checksums: {e}"))?;
                let expected_sha256 =
                    lookup_checksum(&sums, &asset_name).ok_or_else(|| format!("release checksum manifest does not contain an entry for {asset_name}"))?;

                // 2. Reuse an already-staged file if it verifies cleanly against fresh checksums.
                let staged_check = staged_path.clone();
                let sha_check = expected_sha256.clone();
                let already_ok = tokio::task::spawn_blocking(move || updater::verify_file_sha256(&staged_check, &sha_check).is_ok()).await.unwrap_or(false);
                if already_ok {
                    return Ok(StagedUpdate { version, path: staged_path, sha256: expected_sha256, asset_name });
                }

                // 3. Stream-download to a unique `.part.<pid>.<nonce>` file (`create_new`),
                //    throttling UI progress snapshots.
                let mut last_sent = Instant::now() - PROGRESS_INTERVAL;
                let tx_prog = tx.clone();
                let dl = gh
                    .download_release_file(&asset_url, &owner, &repo, &part_path, updater::MAX_PACKAGE_BYTES, |downloaded, total| {
                        let done = total.is_some_and(|t| downloaded >= t);
                        if done || last_sent.elapsed() >= PROGRESS_INTERVAL {
                            last_sent = Instant::now();
                            let _ = tx_prog.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                                if e.update_gen == generation {
                                    e.state.update.status = UpdateStatus::Downloading { downloaded, total };
                                }
                            })));
                        }
                    })
                    .await
                    .map_err(|e| format!("couldn't download {asset_name}: {e}"))?;

                // 4. Verify SHA-256 of the streamed payload and finalize atomically.
                let _ = tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                    if e.update_gen == generation {
                        e.state.update.status = UpdateStatus::Verifying;
                    }
                })));
                if dl.sha256 != expected_sha256 {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Err(format!("SHA-256 mismatch for {asset_name}: expected {expected_sha256}, got {}", dl.sha256));
                }

                let part_move = part_path.clone();
                let staged_move = staged_path.clone();
                let sha_verify = expected_sha256.clone();
                let cancel_flag = cancelled.clone();
                tokio::task::spawn_blocking(move || -> Result<(), String> {
                    // Verify on disk before acquiring the staging lock so a failed
                    // verification only removes this attempt's unique `.part` file.
                    if let Err(e) = updater::verify_file_sha256(&part_move, &sha_verify) {
                        let _ = std::fs::remove_file(&part_move);
                        return Err(format!("downloaded update failed verification: {e}"));
                    }
                    let _guard = stage_lock.lock();
                    if cancel_flag.load(AtomicOrdering::Acquire) {
                        let _ = std::fs::remove_file(&part_move);
                        return Err("download cancelled".into());
                    }
                    if staged_move.exists() {
                        let _ = std::fs::remove_file(&staged_move);
                    }
                    std::fs::rename(&part_move, &staged_move).map_err(|e| {
                        let _ = std::fs::remove_file(&part_move);
                        format!("couldn't finalize staged update: {e}")
                    })
                })
                .await
                .map_err(|e| format!("verification task failed: {e}"))??;

                Ok(StagedUpdate { version, path: staged_path, sha256: expected_sha256, asset_name })
            },
            move |e, res: Result<StagedUpdate, String>| {
                if e.update_gen != generation {
                    return;
                }
                e.update_task = None;
                e.update_part_path = None;
                e.update_cancel = None;
                match res {
                    Ok(staged) => {
                        let v = staged.version.clone();
                        e.state.update.status = UpdateStatus::ReadyToInstall(staged);
                        if user {
                            e.toast(format!("Update v{v} verified and ready to install"));
                        }
                    }
                    Err(msg) => {
                        if user {
                            e.state.update.status = UpdateStatus::Error(msg);
                        } else {
                            tracing::warn!(error = %msg, "background update download failed");
                            e.state.update.status = UpdateStatus::Available;
                        }
                    }
                }
            },
        );
        self.update_task = Some(handle);
    }

    /// Aborts an in-flight update download and removes its partial file.
    pub fn cancel_update_download(&mut self) {
        if !matches!(self.state.update.status, UpdateStatus::Downloading { .. } | UpdateStatus::Verifying) {
            return;
        }
        {
            let _guard = self.update_stage_lock.lock();
            if let Some(flag) = self.update_cancel.take() {
                flag.store(true, AtomicOrdering::Release);
            }
        }
        if let Some(handle) = self.update_task.take() {
            handle.abort();
        }
        self.update_gen += 1;
        if let Some(part) = self.update_part_path.take() {
            tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_file(part);
            });
        }
        self.state.update.status = if self.state.update.release.is_some() { UpdateStatus::Available } else { UpdateStatus::Idle };
    }

    /// Re-verifies and applies a staged update, then signals the UI to quit so
    /// the relaunched instance takes over cleanly.
    pub fn install_update(&mut self) {
        let UpdateStatus::ReadyToInstall(staged) = self.state.update.status.clone() else {
            return;
        };
        if self.has_active_git_work() {
            self.toast("Wait for the running Git operation to finish before installing the update");
            return;
        }
        self.update_gen += 1;
        let generation = self.update_gen;
        self.state.update.status = UpdateStatus::Installing;

        let kind = self.state.update.install_kind;
        let exe = self.exe.clone();
        let staged_work = staged.clone();

        self.spawn_blocking(
            move || updater::apply_update(kind, &exe, &staged_work.path, &staged_work.sha256),
            move |e, res| {
                if e.update_gen != generation {
                    return;
                }
                match res {
                    Ok(()) => {
                        e.state.update.status = UpdateStatus::Restarting;
                    }
                    Err(ApplyError::Cancelled) => {
                        e.state.update.status = UpdateStatus::ReadyToInstall(staged);
                        e.toast("Update installation cancelled");
                    }
                    Err(ApplyError::ChecksumMismatch(msg)) => {
                        let bad_path = staged.path.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = std::fs::remove_file(bad_path);
                        });
                        e.state.update.status = UpdateStatus::Error(format!("Update verification failed: {msg}"));
                    }
                    Err(ApplyError::Failed(msg)) => {
                        e.state.update.status = UpdateStatus::Error(msg);
                    }
                }
            },
        );
    }
}

fn lookup_checksum(sums: &std::collections::HashMap<String, String>, asset_name: &str) -> Option<String> {
    if let Some(h) = sums.get(asset_name) {
        return Some(h.clone());
    }
    #[cfg(windows)]
    {
        if let Some((_, h)) = sums.iter().find(|(k, _)| k.eq_ignore_ascii_case(asset_name)) {
            return Some(h.clone());
        }
    }
    None
}

pub(crate) fn build_update_release(rel: &Release, kind: InstallKind) -> UpdateRelease {
    let version = rel.tag_name.trim_start_matches('v').to_string();
    let selected_name = updater::select_asset_name(kind, &version, rel.assets.iter().map(|a| a.name.as_str()));
    let selected_asset = selected_name.and_then(|name| rel.assets.iter().find(|a| a.name == name));
    let checksums_url =
        kind.checksums_asset_name().and_then(|cname| rel.assets.iter().find(|a| a.name.eq_ignore_ascii_case(cname))).map(|a| a.browser_download_url.clone());

    UpdateRelease {
        version,
        tag: rel.tag_name.clone(),
        name: rel.name.clone(),
        release_notes: rel.body.clone().unwrap_or_default().trim().to_string(),
        html_url: rel.html_url.clone(),
        published_at: rel.published_at.clone(),
        asset_name: selected_asset.map(|a| a.name.clone()),
        asset_url: selected_asset.map(|a| a.browser_download_url.clone()),
        asset_size: selected_asset.map(|a| a.size),
        checksums_url,
    }
}

/// Semver comparison: returns `true` when `a` is strictly newer than `b`.
/// Handles optional leading `v`, pre-release identifiers (`0.2.1-rc.1 < 0.2.1`),
/// and ignores build metadata (`+...`). Unparseable versions return `false`.
pub fn version_newer(a: &str, b: &str) -> bool {
    let (Some(va), Some(vb)) = (parse_semver(a), parse_semver(b)) else {
        return false;
    };
    va.cmp(&vb) == Ordering::Greater
}

#[derive(Debug, PartialEq, Eq)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreIdent>,
}

#[derive(Debug, PartialEq, Eq)]
enum PreIdent {
    Num(u64),
    Str(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Str(a), Self::Str(b)) => a.cmp(b),
            // SemVer 2.0.0 §11.4.3: numeric identifiers have lower precedence than non-numeric.
            (Self::Num(_), Self::Str(_)) => Ordering::Less,
            (Self::Str(_), Self::Num(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A normal release has higher precedence than a pre-release.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_semver(raw: &str) -> Option<Semver> {
    let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let without_build = s.split_once('+').map(|(a, _)| a).unwrap_or(s);
    let (core, pre_str) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse().ok()?;
    let minor = nums.next()?.parse().ok()?;
    let patch = nums.next()?.parse().ok()?;
    if nums.next().is_some() {
        return None;
    }
    let pre = match pre_str {
        None => Vec::new(),
        Some("") => return None,
        Some(p) => p
            .split('.')
            .map(|part| {
                if part.is_empty() {
                    None
                } else if part.bytes().all(|b| b.is_ascii_digit()) {
                    part.parse::<u64>().ok().map(PreIdent::Num)
                } else {
                    Some(PreIdent::Str(part.to_string()))
                }
            })
            .collect::<Option<Vec<_>>>()?,
    };
    Some(Semver { major, minor, patch, pre })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gh_rustop_github::ReleaseAsset;
    use gh_rustop_platform::dirs::AppDirs;
    use gh_rustop_store::Settings;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn semver_ordering() {
        assert!(version_newer("0.2.0", "0.1.9"));
        assert!(!version_newer("0.1.0", "0.1.0"));
        assert!(version_newer("1.0.0", "0.9.12"));
        assert!(version_newer("0.2.1", "0.2.1-rc.1"));
        assert!(!version_newer("0.2.1-rc.1", "0.2.1"));
        assert!(version_newer("0.2.1-rc.2", "0.2.1-rc.1"));
        assert!(version_newer("0.2.1-rc.10", "0.2.1-rc.2"));
        assert!(version_newer("v0.3.0+build.1", "0.2.9"));
        assert!(!version_newer("not-a-version", "0.2.0"));
    }

    #[test]
    fn builds_update_release_for_install_kind() {
        let rel = Release {
            tag_name: "v9.9.9".into(),
            html_url: "https://github.com/aaroncchung/gh-rustop/releases/tag/v9.9.9".into(),
            name: Some("gh-rustop v9.9.9".into()),
            body: Some("  ## Highlights\n- Faster diffs  ".into()),
            published_at: Some("2026-12-06T00:00:00Z".into()),
            assets: vec![
                ReleaseAsset {
                    name: "gh-rustop-9.9.9-setup.exe".into(),
                    browser_download_url: "https://github.com/aaroncchung/gh-rustop/releases/download/v9.9.9/gh-rustop-9.9.9-setup.exe".into(),
                    size: 10_000,
                    content_type: None,
                },
                ReleaseAsset {
                    name: "gh-rustop.exe".into(),
                    browser_download_url: "https://github.com/aaroncchung/gh-rustop/releases/download/v9.9.9/gh-rustop.exe".into(),
                    size: 9_000,
                    content_type: None,
                },
                ReleaseAsset {
                    name: "SHA256SUMS-windows.txt".into(),
                    browser_download_url: "https://github.com/aaroncchung/gh-rustop/releases/download/v9.9.9/SHA256SUMS-windows.txt".into(),
                    size: 200,
                    content_type: None,
                },
            ],
        };
        let inno = build_update_release(&rel, InstallKind::WindowsInnoSetup);
        assert!(inno.can_self_install());
        assert_eq!(inno.asset_name.as_deref(), Some("gh-rustop-9.9.9-setup.exe"));
        assert_eq!(inno.release_notes, "## Highlights\n- Faster diffs");

        let manual = build_update_release(&rel, InstallKind::ManualOnly);
        assert!(!manual.can_self_install());
        assert_eq!(manual.asset_name, None);
    }

    #[tokio::test]
    async fn end_to_end_check_download_and_verify_against_local_server() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join(if cfg!(windows) { "gh-rustop.exe" } else { "gh-rustop" });
        std::fs::write(&exe_path, b"current-binary").unwrap();
        let asset_name = if cfg!(windows) { "gh-rustop.exe" } else { "gh-rustop-linux-x86_64" };
        let checksums_name = if cfg!(windows) { "SHA256SUMS-windows.txt" } else { "SHA256SUMS-linux.txt" };
        let payload = b"verified-new-gh-rustop-binary-bytes".to_vec();
        let tmp_payload = dir.path().join("tmp-payload");
        std::fs::write(&tmp_payload, &payload).unwrap();
        let sha = updater::sha256_file(&tmp_payload).unwrap();
        let sums = format!("{sha}  {asset_name}\n");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let release_json = serde_json::json!({
            "tag_name": "v99.0.0",
            "html_url": "https://github.com/aaroncchung/gh-rustop/releases/tag/v99.0.0",
            "name": "v99.0.0",
            "body": "Release notes for 99.0.0",
            "assets": [
                { "name": asset_name, "browser_download_url": format!("{base}/dl/{asset_name}"), "size": payload.len() },
                { "name": checksums_name, "browser_download_url": format!("{base}/dl/{checksums_name}"), "size": sums.len() }
            ]
        })
        .to_string();

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 2048];
                let n = sock.read(&mut req).await.unwrap();
                let line = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or("").to_string();
                let (ct, body): (&str, Vec<u8>) = if line.contains("/releases/latest") {
                    ("application/json", release_json.as_bytes().to_vec())
                } else if line.contains(checksums_name) {
                    ("text/plain", sums.as_bytes().to_vec())
                } else {
                    ("application/octet-stream", payload.clone())
                };
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
            }
        });

        let dirs = AppDirs { config: dir.path().join("cfg"), data: dir.path().join("data"), cache: dir.path().join("cache") };
        let cfg = crate::ControllerConfig {
            dirs: dirs.clone(),
            exe: exe_path,
            settings: Settings::default(),
            settings_error: None,
            in_memory_db: true,
            git_env: Vec::new(),
            helpers: false,
            os_integration: false,
        };
        let ctrl = crate::Controller::start_on(tokio::runtime::Handle::current(), cfg, Arc::new(|| {}));
        ctrl.set_api_base_for_test(base);

        // Wait briefly for init to detect install kind.
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctrl.send(crate::Action::CheckForUpdates);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let s = ctrl.snapshot();
            if s.update.status == UpdateStatus::Available {
                assert_eq!(s.update.release.as_ref().map(|r| r.version.as_str()), Some("99.0.0"));
                assert!(s.update.release.as_ref().unwrap().can_self_install());
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for Available, got {:?}", s.update.status);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        ctrl.send(crate::Action::DownloadUpdate);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let s = ctrl.snapshot();
            if let UpdateStatus::ReadyToInstall(staged) = &s.update.status {
                assert_eq!(staged.version, "99.0.0");
                assert_eq!(staged.sha256, sha);
                assert!(staged.path.is_file());
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for ReadyToInstall, got {:?}", s.update.status);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        server.await.unwrap();
    }

    #[tokio::test]
    async fn download_rejects_checksum_mismatch_and_cleans_part_file() {
        let dir = tempfile::tempdir().unwrap();
        let exe_path = dir.path().join(if cfg!(windows) { "gh-rustop.exe" } else { "gh-rustop" });
        std::fs::write(&exe_path, b"current-binary").unwrap();
        let asset_name = if cfg!(windows) { "gh-rustop.exe" } else { "gh-rustop-linux-x86_64" };
        let checksums_name = if cfg!(windows) { "SHA256SUMS-windows.txt" } else { "SHA256SUMS-linux.txt" };
        let payload = b"tampered-payload".to_vec();
        let wrong_sha = "f".repeat(64);
        let sums = format!("{wrong_sha}  {asset_name}\n");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let release_json = serde_json::json!({
            "tag_name": "v99.1.0",
            "html_url": "https://github.com/aaroncchung/gh-rustop/releases/tag/v99.1.0",
            "assets": [
                { "name": asset_name, "browser_download_url": format!("{base}/dl/{asset_name}"), "size": payload.len() },
                { "name": checksums_name, "browser_download_url": format!("{base}/dl/{checksums_name}"), "size": sums.len() }
            ]
        })
        .to_string();

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = [0u8; 2048];
                let n = sock.read(&mut req).await.unwrap();
                let line = String::from_utf8_lossy(&req[..n]).lines().next().unwrap_or("").to_string();
                let (ct, body): (&str, Vec<u8>) = if line.contains("/releases/latest") {
                    ("application/json", release_json.as_bytes().to_vec())
                } else if line.contains(checksums_name) {
                    ("text/plain", sums.as_bytes().to_vec())
                } else {
                    ("application/octet-stream", payload.clone())
                };
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.write_all(&body).await.unwrap();
            }
        });

        let dirs = AppDirs { config: dir.path().join("cfg"), data: dir.path().join("data"), cache: dir.path().join("cache") };
        let cfg = crate::ControllerConfig {
            dirs: dirs.clone(),
            exe: exe_path,
            settings: Settings::default(),
            settings_error: None,
            in_memory_db: true,
            git_env: Vec::new(),
            helpers: false,
            os_integration: false,
        };
        let ctrl = crate::Controller::start_on(tokio::runtime::Handle::current(), cfg, Arc::new(|| {}));
        ctrl.set_api_base_for_test(base);
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctrl.send(crate::Action::CheckForUpdates);

        let deadline = Instant::now() + Duration::from_secs(5);
        while ctrl.snapshot().update.status != UpdateStatus::Available {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        ctrl.send(crate::Action::DownloadUpdate);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let s = ctrl.snapshot();
            if let UpdateStatus::Error(msg) = &s.update.status {
                assert!(msg.contains("SHA-256 mismatch"), "unexpected error: {msg}");
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for Error, got {:?}", s.update.status);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let staged = updater::staging_path(&dirs.updates(), "99.1.0", asset_name).unwrap();
        assert!(!staged.exists());
        let parent = staged.parent().unwrap();
        let leftover_parts: Vec<_> =
            std::fs::read_dir(parent).into_iter().flatten().flatten().filter(|e| e.file_name().to_str().is_some_and(|n| n.contains(".part."))).collect();
        assert!(leftover_parts.is_empty(), "leftover part files: {leftover_parts:?}");
        server.await.unwrap();
    }
}
