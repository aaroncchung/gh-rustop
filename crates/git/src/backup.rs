//! Backup refs before destructive operations (§9.3).
//!
//! Each backed-up ref gets `refs/gh-rustop/backup/<id>/<refname>` pointing at
//! its old OID. `<id>` is a UTC time without colons plus a random suffix.

use std::path::Path;

use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::errors::GitError;
use crate::ops::{RefUpdate, update_refs};
use crate::runner::GitRunner;

pub const BACKUP_PREFIX: &str = "refs/gh-rustop/backup/";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackedUpRef {
    /// Full ref name, e.g. `refs/heads/main` or `refs/stash`.
    pub name: String,
    /// None if the ref didn't exist before.
    pub old: Option<String>,
    /// Filled once the operation finishes; None if it was deleted.
    pub new: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    pub id: String,
    /// What made it, e.g. "Amend", "Reword", "Delete branch".
    pub action: String,
    pub refs: Vec<BackedUpRef>,
    pub created_at: i64,
}

pub fn new_backup_id(now: chrono::DateTime<chrono::Utc>) -> String {
    let suffix: u16 = rand::rng().random();
    format!("{}-{:04x}", now.format("%Y%m%dT%H%M%SZ"), suffix)
}

pub fn backup_ref_name(id: &str, refname: &str) -> String {
    format!("{BACKUP_PREFIX}{id}/{refname}")
}

async fn current(runner: &GitRunner, wd: &Path, refname: &str) -> Result<Option<String>, GitError> {
    crate::commit::rev_parse_opt(runner, wd, &format!("{refname}^{{}}")).await.map(|o| o.filter(|s| !s.is_empty()))
}

/// Records the current value of every ref the operation will change and
/// creates the backup refs.
pub async fn create(runner: &GitRunner, wd: &Path, action: &str, refnames: &[String]) -> Result<Backup, GitError> {
    let id = new_backup_id(chrono::Utc::now());
    let mut refs = Vec::new();
    let mut updates = Vec::new();
    for name in refnames {
        let old = if name == "refs/stash" {
            crate::commit::rev_parse_opt(runner, wd, "refs/stash").await?
        } else {
            current(runner, wd, name).await?
        };
        if let Some(o) = &old {
            updates.push(RefUpdate { name: backup_ref_name(&id, name), new: Some(o.clone()), old: None });
        }
        refs.push(BackedUpRef { name: name.clone(), old, new: None });
    }
    if !updates.is_empty() {
        update_refs(runner, wd, &updates).await?;
    }
    Ok(Backup { id, action: action.to_string(), refs, created_at: chrono::Utc::now().timestamp() })
}

/// Backs up one specific OID under a ref name (dropped stashes, deleted
/// branches whose tip is known).
pub async fn create_with_values(runner: &GitRunner, wd: &Path, action: &str, refs: Vec<BackedUpRef>) -> Result<Backup, GitError> {
    let id = new_backup_id(chrono::Utc::now());
    let updates: Vec<RefUpdate> = refs
        .iter()
        .filter_map(|r| r.old.as_ref().map(|o| RefUpdate { name: backup_ref_name(&id, &r.name), new: Some(o.clone()), old: None }))
        .collect();
    if !updates.is_empty() {
        update_refs(runner, wd, &updates).await?;
    }
    Ok(Backup { id, action: action.to_string(), refs, created_at: chrono::Utc::now().timestamp() })
}

/// Fills in each ref's new OID once the operation has finished.
pub async fn record_new(runner: &GitRunner, wd: &Path, backup: &mut Backup) -> Result<(), GitError> {
    for r in &mut backup.refs {
        r.new = if r.name == "refs/stash" {
            crate::commit::rev_parse_opt(runner, wd, "refs/stash").await?
        } else {
            current(runner, wd, &r.name).await?
        };
    }
    Ok(())
}

/// The first ref that moved since the operation finished, if any. Undo is
/// only offered while nothing moved (§9.3).
pub async fn moved_ref(runner: &GitRunner, wd: &Path, backup: &Backup) -> Result<Option<String>, GitError> {
    for r in &backup.refs {
        let now = current(runner, wd, &r.name).await?;
        if now != r.new {
            return Ok(Some(r.name.clone()));
        }
    }
    Ok(None)
}

/// Deletes a backup's refs (pruning).
pub async fn delete_refs(runner: &GitRunner, wd: &Path, backup: &Backup) -> Result<(), GitError> {
    let updates: Vec<RefUpdate> = backup
        .refs
        .iter()
        .filter(|r| r.old.is_some())
        .map(|r| RefUpdate { name: backup_ref_name(&backup.id, &r.name), new: None, old: None })
        .collect();
    if updates.is_empty() {
        return Ok(());
    }
    update_refs(runner, wd, &updates).await
}

/// Backups older than `max_age_secs`, or beyond the newest `keep` (§9.3:
/// 30 days, 50 per repo).
pub fn to_prune(backups: &[Backup], now: i64, max_age_secs: i64, keep: usize) -> Vec<String> {
    let mut sorted: Vec<&Backup> = backups.iter().collect();
    sorted.sort_by_key(|b| std::cmp::Reverse(b.created_at));
    sorted
        .iter()
        .enumerate()
        .filter(|(i, b)| *i >= keep || now - b.created_at > max_age_secs)
        .map(|(_, b)| b.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn ids_have_no_colons() {
        let t = chrono::Utc.with_ymd_and_hms(2026, 12, 3, 16, 30, 6).unwrap();
        let id = new_backup_id(t);
        assert!(id.starts_with("20261203T163006Z-"));
        assert!(!id.contains(':'));
        assert_eq!(backup_ref_name(&id, "refs/heads/main"), format!("refs/gh-rustop/backup/{id}/refs/heads/main"));
    }

    #[test]
    fn prunes_old_and_excess() {
        let mk = |id: &str, t| Backup { id: id.into(), action: "x".into(), refs: vec![], created_at: t };
        let v = vec![mk("a", 100), mk("b", 200), mk("c", 300)];
        assert_eq!(to_prune(&v, 300, 1000, 2), vec!["a".to_string()]);
        assert_eq!(to_prune(&v, 1250, 1000, 50), vec!["a".to_string(), "b".to_string()].into_iter().rev().collect::<Vec<_>>());
    }
}
