//! Branches, tags, HEAD, upstreams and ahead/behind via gix (§5.4).

use std::collections::HashMap;

use gix::ObjectId;
use gix::bstr::ByteSlice;
use serde::{Deserialize, Serialize};

use crate::errors::GitError;
use crate::repo::RepoPaths;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    /// Short name: `main`, or `origin/main` for remote branches.
    pub name: String,
    /// Full ref name: `refs/heads/main`.
    pub full_name: String,
    pub oid: String,
    pub is_remote: bool,
    /// For local branches: the remote-tracking ref, e.g. `refs/remotes/origin/main`.
    pub upstream: Option<String>,
    /// For local branches: the remote name, e.g. `origin`.
    pub upstream_remote: Option<String>,
    /// For local branches: the branch name on the remote, e.g. `main`.
    pub upstream_branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub tip_time: i64,
    pub tip_summary: String,
}

impl Branch {
    pub fn upstream_short(&self) -> Option<String> {
        self.upstream.as_deref().map(|u| u.strip_prefix("refs/remotes/").unwrap_or(u).to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Head {
    Branch { name: String, oid: Option<String> },
    Detached { oid: String },
}

impl Head {
    pub fn oid(&self) -> Option<&str> {
        match self {
            Head::Branch { oid, .. } => oid.as_deref(),
            Head::Detached { oid } => Some(oid),
        }
    }
    pub fn branch(&self) -> Option<&str> {
        match self {
            Head::Branch { name, .. } => Some(name),
            Head::Detached { .. } => None,
        }
    }
    pub fn is_unborn(&self) -> bool {
        matches!(self, Head::Branch { oid: None, .. })
    }
}

fn gerr(e: impl std::fmt::Display) -> GitError {
    GitError::other(e.to_string())
}

pub fn head(paths: &RepoPaths) -> Result<Head, GitError> {
    let repo = paths.open_gix()?;
    head_of(&repo)
}

pub fn head_of(repo: &gix::Repository) -> Result<Head, GitError> {
    let name = repo.head_name().map_err(gerr)?;
    let id = repo.head_id().ok().map(|id| id.detach().to_string());
    Ok(match name {
        Some(n) => Head::Branch { name: n.shorten().to_str_lossy().into_owned(), oid: id },
        None => Head::Detached { oid: id.unwrap_or_default() },
    })
}

/// Counts commits in `a` not in `b` and in `b` not in `a`.
pub fn ahead_behind(repo: &gix::Repository, a: ObjectId, b: ObjectId) -> Result<(u32, u32), GitError> {
    if a == b {
        return Ok((0, 0));
    }
    let count = |x: ObjectId, y: ObjectId| -> Result<u32, GitError> {
        let walk = repo.rev_walk([x]).with_hidden([y]).all().map_err(gerr)?;
        let mut n = 0u32;
        for info in walk {
            info.map_err(gerr)?;
            n += 1;
        }
        Ok(n)
    };
    Ok((count(a, b)?, count(b, a)?))
}

/// Local and remote branches with upstream and ahead/behind information.
pub fn branches(paths: &RepoPaths) -> Result<Vec<Branch>, GitError> {
    let repo = paths.open_gix()?;
    let mut out = Vec::new();
    let refs = repo.references().map_err(gerr)?;
    for r in refs.local_branches().map_err(gerr)? {
        let mut r = r.map_err(gerr)?;
        let full = r.name().as_bstr().to_str_lossy().into_owned();
        let short = r.name().shorten().to_str_lossy().into_owned();
        let Ok(id) = r.peel_to_id() else { continue };
        let oid = id.detach();
        let (mut upstream, mut up_remote, mut up_branch) = (None, None, None);
        if let Some(Ok(track)) = repo.branch_remote_tracking_ref_name(r.name(), gix::remote::Direction::Fetch) {
            upstream = Some(track.as_bstr().to_str_lossy().into_owned());
        }
        if let Some(Ok(merge)) = repo.branch_remote_ref_name(r.name(), gix::remote::Direction::Fetch) {
            up_branch = Some(merge.shorten().to_str_lossy().into_owned());
        }
        if let Some(remote) = repo.branch_remote_name(r.name().shorten(), gix::remote::Direction::Fetch) {
            up_remote = Some(remote.as_bstr().to_str_lossy().into_owned());
        }
        let (mut ahead, mut behind) = (0, 0);
        if let Some(u) = &upstream {
            if let Ok(mut ur) = repo.find_reference(u.as_str()) {
                if let Ok(uid) = ur.peel_to_id() {
                    (ahead, behind) = ahead_behind(&repo, oid, uid.detach()).unwrap_or((0, 0));
                }
            } else {
                // Upstream configured but the remote branch is gone.
                upstream = None;
            }
        }
        let (tip_time, tip_summary) = tip_info(&repo, oid);
        out.push(Branch {
            name: short,
            full_name: full,
            oid: oid.to_string(),
            is_remote: false,
            upstream,
            upstream_remote: up_remote,
            upstream_branch: up_branch,
            ahead,
            behind,
            tip_time,
            tip_summary,
        });
    }
    for r in refs.remote_branches().map_err(gerr)? {
        let mut r = r.map_err(gerr)?;
        let full = r.name().as_bstr().to_str_lossy().into_owned();
        if full.ends_with("/HEAD") {
            continue;
        }
        let short = r.name().shorten().to_str_lossy().into_owned();
        let Ok(id) = r.peel_to_id() else { continue };
        let oid = id.detach();
        let (tip_time, tip_summary) = tip_info(&repo, oid);
        out.push(Branch {
            name: short,
            full_name: full,
            oid: oid.to_string(),
            is_remote: true,
            upstream: None,
            upstream_remote: None,
            upstream_branch: None,
            ahead: 0,
            behind: 0,
            tip_time,
            tip_summary,
        });
    }
    Ok(out)
}

fn tip_info(repo: &gix::Repository, oid: ObjectId) -> (i64, String) {
    match repo.find_commit(oid) {
        Ok(c) => {
            let t = c.time().map(|t| t.seconds).unwrap_or(0);
            let s = c.message().map(|m| m.summary().to_str_lossy().into_owned()).unwrap_or_default();
            (t, s)
        }
        Err(_) => (0, String::new()),
    }
}

/// Ref labels per commit for the history list (branches and tags pointing
/// at it). Backup refs (§9.3) are left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefLabels {
    pub by_commit: HashMap<ObjectId, Vec<RefLabel>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefLabel {
    pub name: String,
    pub kind: RefLabelKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefLabelKind {
    Local,
    Remote,
    Tag,
}

pub fn ref_labels(paths: &RepoPaths) -> Result<RefLabels, GitError> {
    let repo = paths.open_gix()?;
    let mut labels = RefLabels::default();
    let refs = repo.references().map_err(gerr)?;
    for r in refs.all().map_err(gerr)? {
        let Ok(mut r) = r else { continue };
        let full = r.name().as_bstr().to_str_lossy().into_owned();
        let (kind, name) = if let Some(n) = full.strip_prefix("refs/heads/") {
            (RefLabelKind::Local, n.to_string())
        } else if let Some(n) = full.strip_prefix("refs/remotes/") {
            if n.ends_with("/HEAD") {
                continue;
            }
            (RefLabelKind::Remote, n.to_string())
        } else if let Some(n) = full.strip_prefix("refs/tags/") {
            (RefLabelKind::Tag, n.to_string())
        } else {
            continue;
        };
        let Ok(id) = r.peel_to_id() else { continue };
        labels.by_commit.entry(id.detach()).or_default().push(RefLabel { name, kind });
    }
    Ok(labels)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tag {
    pub name: String,
    /// The commit (or other object) the tag finally points at.
    pub target: String,
    /// The ref's own value: the tag object for annotated tags (R-87).
    pub oid: String,
}

pub fn tags(paths: &RepoPaths) -> Result<Vec<Tag>, GitError> {
    let repo = paths.open_gix()?;
    let refs = repo.references().map_err(gerr)?;
    let mut v = Vec::new();
    for r in refs.tags().map_err(gerr)? {
        let Ok(mut r) = r else { continue };
        let name = r.name().shorten().to_str_lossy().into_owned();
        let oid = r.try_id().map(|id| id.detach().to_string());
        if let Ok(id) = r.peel_to_id() {
            let target = id.detach().to_string();
            v.push(Tag { name, oid: oid.unwrap_or_else(|| target.clone()), target });
        }
    }
    Ok(v)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub name: String,
    pub fetch_url: Option<String>,
    pub push_url: Option<String>,
}

pub fn remotes(paths: &RepoPaths) -> Result<Vec<Remote>, GitError> {
    let repo = paths.open_gix()?;
    let mut out = Vec::new();
    for name in repo.remote_names() {
        let n = name.to_str_lossy().into_owned();
        if let Ok(r) = repo.find_remote(gix::bstr::BStr::new(name.as_slice())) {
            let fetch_url = r.url(gix::remote::Direction::Fetch).map(|u| u.to_bstring().to_str_lossy().into_owned());
            let push_url = r.url(gix::remote::Direction::Push).map(|u| u.to_bstring().to_str_lossy().into_owned());
            out.push(Remote { name: n, fetch_url, push_url });
        }
    }
    Ok(out)
}

/// Resolves any revision to a full object id.
pub fn rev_parse(paths: &RepoPaths, spec: &str) -> Result<Option<String>, GitError> {
    let repo = paths.open_gix()?;
    Ok(repo.rev_parse_single(spec).ok().map(|id| id.detach().to_string()))
}

/// Complete ref snapshot read in a single `gix::Repository` open and a single
/// pass over `repo.references()?.all()?`.
pub struct RepoRefsSnapshot {
    pub head: Option<Head>,
    pub branches: Vec<Branch>,
    pub tags: Vec<Tag>,
    pub remotes: Vec<Remote>,
    pub labels: RefLabels,
    /// True when `refs/stash` exists (avoids spawning `git stash list` when empty).
    pub has_stash: bool,
}

fn remotes_of(repo: &gix::Repository) -> Vec<Remote> {
    let mut out = Vec::new();
    for name in repo.remote_names() {
        let n = name.to_str_lossy().into_owned();
        if let Ok(r) = repo.find_remote(gix::bstr::BStr::new(name.as_slice())) {
            let fetch_url = r.url(gix::remote::Direction::Fetch).map(|u| u.to_bstring().to_str_lossy().into_owned());
            let push_url = r.url(gix::remote::Direction::Push).map(|u| u.to_bstring().to_str_lossy().into_owned());
            out.push(Remote { name: n, fetch_url, push_url });
        }
    }
    out
}

/// Reads HEAD, local & remote branches (with upstream & ahead/behind), tags,
/// remotes, commit ref labels, and stash presence in a single repo open.
pub fn read_all(paths: &RepoPaths) -> Result<RepoRefsSnapshot, GitError> {
    let repo = paths.open_gix()?;
    let head = head_of(&repo).ok();
    let remotes = remotes_of(&repo);
    let mut local_raw: Vec<(String, String, ObjectId, Option<String>, Option<String>, Option<String>)> = Vec::new();
    let mut remote_raw: Vec<(String, String, ObjectId)> = Vec::new();
    let mut remote_oids: HashMap<String, ObjectId> = HashMap::new();
    let mut tags = Vec::new();
    let mut labels = RefLabels::default();
    let mut has_stash = false;

    let refs = repo.references().map_err(gerr)?;
    for r in refs.all().map_err(gerr)? {
        let Ok(mut r) = r else { continue };
        let full = r.name().as_bstr().to_str_lossy().into_owned();
        if full == "refs/stash" {
            has_stash = true;
            continue;
        }
        if let Some(short) = full.strip_prefix("refs/heads/") {
            let short = short.to_string();
            let mut upstream = None;
            let mut up_remote = None;
            let mut up_branch = None;
            if let Some(Ok(track)) = repo.branch_remote_tracking_ref_name(r.name(), gix::remote::Direction::Fetch) {
                upstream = Some(track.as_bstr().to_str_lossy().into_owned());
            }
            if let Some(Ok(merge)) = repo.branch_remote_ref_name(r.name(), gix::remote::Direction::Fetch) {
                up_branch = Some(merge.shorten().to_str_lossy().into_owned());
            }
            if let Some(remote) = repo.branch_remote_name(r.name().shorten(), gix::remote::Direction::Fetch) {
                up_remote = Some(remote.as_bstr().to_str_lossy().into_owned());
            }
            let Ok(id) = r.peel_to_id() else { continue };
            let oid = id.detach();
            labels.by_commit.entry(oid).or_default().push(RefLabel { name: short.clone(), kind: RefLabelKind::Local });
            local_raw.push((short, full, oid, upstream, up_remote, up_branch));
        } else if let Some(short) = full.strip_prefix("refs/remotes/") {
            if short.ends_with("/HEAD") {
                continue;
            }
            let short = short.to_string();
            let Ok(id) = r.peel_to_id() else { continue };
            let oid = id.detach();
            labels.by_commit.entry(oid).or_default().push(RefLabel { name: short.clone(), kind: RefLabelKind::Remote });
            remote_oids.insert(full.clone(), oid);
            remote_raw.push((short, full, oid));
        } else if let Some(short) = full.strip_prefix("refs/tags/") {
            let short = short.to_string();
            let raw_oid = r.try_id().map(|id| id.detach().to_string());
            let Ok(id) = r.peel_to_id() else { continue };
            let oid = id.detach();
            labels.by_commit.entry(oid).or_default().push(RefLabel { name: short.clone(), kind: RefLabelKind::Tag });
            let target = oid.to_string();
            tags.push(Tag { name: short, oid: raw_oid.unwrap_or_else(|| target.clone()), target });
        }
    }

    let mut tip_cache: HashMap<ObjectId, (i64, String)> = HashMap::new();
    let mut cached_tip = |oid: ObjectId| -> (i64, String) {
        if let Some(v) = tip_cache.get(&oid) {
            return v.clone();
        }
        let v = tip_info(&repo, oid);
        tip_cache.insert(oid, v.clone());
        v
    };

    let mut branches = Vec::with_capacity(local_raw.len() + remote_raw.len());
    for (short, full, oid, mut upstream, up_remote, up_branch) in local_raw {
        let (mut ahead, mut behind) = (0, 0);
        if let Some(u) = &upstream {
            if let Some(&uid) = remote_oids.get(u) {
                (ahead, behind) = ahead_behind(&repo, oid, uid).unwrap_or((0, 0));
            } else if let Ok(mut ur) = repo.find_reference(u.as_str()) {
                if let Ok(uid) = ur.peel_to_id() {
                    (ahead, behind) = ahead_behind(&repo, oid, uid.detach()).unwrap_or((0, 0));
                }
            } else {
                upstream = None;
            }
        }
        let (tip_time, tip_summary) = cached_tip(oid);
        branches.push(Branch {
            name: short,
            full_name: full,
            oid: oid.to_string(),
            is_remote: false,
            upstream,
            upstream_remote: up_remote,
            upstream_branch: up_branch,
            ahead,
            behind,
            tip_time,
            tip_summary,
        });
    }
    for (short, full, oid) in remote_raw {
        let (tip_time, tip_summary) = cached_tip(oid);
        branches.push(Branch {
            name: short,
            full_name: full,
            oid: oid.to_string(),
            is_remote: true,
            upstream: None,
            upstream_remote: None,
            upstream_branch: None,
            ahead: 0,
            behind: 0,
            tip_time,
            tip_summary,
        });
    }

    Ok(RepoRefsSnapshot { head, branches, tags, remotes, labels, has_stash })
}
