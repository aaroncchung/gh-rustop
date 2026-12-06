//! `gh-rustop.db` (SQLite, WAL mode, §5.8).

use std::path::{Path, PathBuf};
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::guard::assert_not_ui_thread;

const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_initial.sql"), include_str!("../migrations/0002_repo_id_sequence.sql")];

pub type RepoId = i64;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("data error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// How long SQLite waits on another connection's lock before `SQLITE_BUSY`.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Extra attempts [`Store::open`] makes after a transient lock error.
const OPEN_RETRIES: u32 = 3;

impl StoreError {
    /// A lock held by another connection or process; worth retrying.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            StoreError::Sql(rusqlite::Error::SqliteFailure(e, _))
                if matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
    }

    /// Why the database couldn't be opened, in words for the error banner
    /// (R-35).
    pub fn open_reason(&self) -> &'static str {
        use rusqlite::ErrorCode::*;
        match self {
            StoreError::Sql(rusqlite::Error::SqliteFailure(e, _)) => match e.code {
                DatabaseBusy | DatabaseLocked => "it is locked by another program (is another copy of gh-rustop running?)",
                CannotOpen | PermissionDenied | ReadOnly => "the file or its folder can't be opened for writing (check its permissions)",
                DatabaseCorrupt | NotADatabase => "the file is damaged or isn't a gh-rustop database",
                DiskFull => "the disk is full",
                SystemIoFailure => "reading or writing the file failed",
                _ => "SQLite reported an error",
            },
            StoreError::Sql(_) => "SQLite reported an error",
            StoreError::Json(_) => "its contents couldn't be read",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRecord {
    pub id: RepoId,
    pub path: PathBuf,
    pub name: String,
    pub group: Option<String>,
    pub remote_keys: Vec<String>,
    pub added_at: i64,
    pub last_opened: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSummary {
    pub branch: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub changed_files: u32,
    pub conflicted: bool,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub summary: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscardRecord {
    pub id: String,
    pub repo_id: RepoId,
    pub folder: PathBuf,
    pub files: Vec<String>,
    pub created_at: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Store {
    /// Opens (creating if needed) the database at `path`. Transient lock
    /// errors are retried briefly; anything else is returned to the caller,
    /// which must say so rather than silently carrying on (R-35).
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let mut attempt = 0;
        loop {
            match Connection::open(path).map_err(StoreError::from).and_then(Self::init) {
                Err(e) if e.is_transient() && attempt < OPEN_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(200 * u64::from(attempt)));
                }
                r => return r,
            }
        }
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        // Before anything else touches the file, so the pragmas and
        // migrations below wait out another connection's lock (R-35).
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Cap the SQLite page cache (512 KB instead of the 2 MB default) and
        // avoid mmaping the DB file into private/shared working set.
        conn.pragma_update(None, "cache_size", -512)?;
        conn.pragma_update(None, "mmap_size", 0)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        for (i, m) in MIGRATIONS.iter().enumerate() {
            let n = i as i64 + 1;
            if n > version {
                let tx = conn.unchecked_transaction()?;
                tx.execute_batch(m)?;
                tx.pragma_update(None, "user_version", n)?;
                tx.commit()?;
            }
        }
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        assert_not_ui_thread("store");
        let c = self.conn.lock();
        Ok(f(&c)?)
    }

    // ------------------------------------------------------------- repos

    pub fn add_repo(&self, path: &Path, name: &str, group: Option<&str>, remote_keys: &[String]) -> Result<RepoId> {
        let p = path.to_string_lossy().into_owned();
        let keys = remote_keys.join(";");
        self.with(|c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            let existing_id = tx
                .query_row("UPDATE repos SET name = ?2, group_name = ?3, remote_keys = ?4 WHERE path = ?1 RETURNING id", params![p, name, group, keys], |r| {
                    r.get(0)
                })
                .optional()?;
            let id = if let Some(id) = existing_id {
                id
            } else {
                let next_id: RepoId = tx.query_row(
                    "SELECT MAX(COALESCE((SELECT value FROM sequences WHERE name = 'repos'), 0), COALESCE((SELECT MAX(id) FROM repos), 0)) + 1",
                    [],
                    |r| r.get(0),
                )?;
                tx.execute("INSERT INTO sequences(name, value) VALUES ('repos', ?1) ON CONFLICT(name) DO UPDATE SET value = excluded.value", [next_id])?;
                tx.execute(
                    "INSERT INTO repos(id, path, name, group_name, remote_keys, added_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![next_id, p, name, group, keys, now()],
                )?;
                next_id
            };
            tx.commit()?;
            Ok(id)
        })
    }

    pub fn update_repo_remotes(&self, id: RepoId, group: Option<&str>, remote_keys: &[String]) -> Result<()> {
        let keys = remote_keys.join(";");
        self.with(|c| c.execute("UPDATE repos SET group_name = ?2, remote_keys = ?3 WHERE id = ?1", params![id, group, keys]).map(|_| ()))
    }

    pub fn remove_repo(&self, id: RepoId) -> Result<()> {
        self.with(|c| c.execute("DELETE FROM repos WHERE id = ?1", [id]).map(|_| ()))
    }

    pub fn touch_repo(&self, id: RepoId) -> Result<()> {
        self.with(|c| c.execute("UPDATE repos SET last_opened = ?2 WHERE id = ?1", params![id, now()]).map(|_| ()))
    }

    pub fn repos(&self) -> Result<Vec<RepoRecord>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, path, name, group_name, remote_keys, added_at, last_opened FROM repos ORDER BY name COLLATE NOCASE")?;
            let rows = st.query_map([], |r| {
                let keys: String = r.get(4)?;
                Ok(RepoRecord {
                    id: r.get(0)?,
                    path: PathBuf::from(r.get::<_, String>(1)?),
                    name: r.get(2)?,
                    group: r.get(3)?,
                    remote_keys: keys.split(';').filter(|s| !s.is_empty()).map(str::to_string).collect(),
                    added_at: r.get(5)?,
                    last_opened: r.get(6)?,
                })
            })?;
            rows.collect()
        })
    }

    pub fn repo_by_path(&self, path: &Path) -> Result<Option<RepoRecord>> {
        let p = path.to_path_buf();
        Ok(self.repos()?.into_iter().find(|r| r.path == p))
    }

    // --------------------------------------------------------- summaries

    pub fn save_summary(&self, id: RepoId, s: &RepoSummary) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO repo_summaries(repo_id, branch, ahead, behind, changed_files, conflicted, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(repo_id) DO UPDATE SET branch = excluded.branch, ahead = excluded.ahead, behind = excluded.behind,
                   changed_files = excluded.changed_files, conflicted = excluded.conflicted, updated_at = excluded.updated_at",
                params![id, s.branch, s.ahead, s.behind, s.changed_files, s.conflicted, s.updated_at],
            )
            .map(|_| ())
        })
    }

    pub fn summaries(&self) -> Result<Vec<(RepoId, RepoSummary)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT repo_id, branch, ahead, behind, changed_files, conflicted, updated_at FROM repo_summaries")?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    RepoSummary {
                        branch: r.get(1)?,
                        ahead: r.get(2)?,
                        behind: r.get(3)?,
                        changed_files: r.get(4)?,
                        conflicted: r.get(5)?,
                        updated_at: r.get(6)?,
                    },
                ))
            })?;
            rows.collect()
        })
    }

    // ------------------------------------------------------------ drafts

    pub fn save_draft(&self, id: RepoId, branch: &str, d: &Draft) -> Result<()> {
        if d.summary.is_empty() && d.description.is_empty() {
            return self.with(|c| c.execute("DELETE FROM drafts WHERE repo_id = ?1 AND branch = ?2", params![id, branch]).map(|_| ()));
        }
        self.with(|c| {
            c.execute(
                "INSERT INTO drafts(repo_id, branch, summary, description) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(repo_id, branch) DO UPDATE SET summary = excluded.summary, description = excluded.description",
                params![id, branch, d.summary, d.description],
            )
            .map(|_| ())
        })
    }

    pub fn draft(&self, id: RepoId, branch: &str) -> Result<Option<Draft>> {
        self.with(|c| {
            c.query_row("SELECT summary, description FROM drafts WHERE repo_id = ?1 AND branch = ?2", params![id, branch], |r| {
                Ok(Draft { summary: r.get(0)?, description: r.get(1)? })
            })
            .optional()
        })
    }

    // --------------------------------------------------------- api cache

    pub fn cache_put(&self, key: &str, json: &str, etag: Option<&str>) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO api_cache(key, json, etag, fetched_at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET json = excluded.json, etag = excluded.etag, fetched_at = excluded.fetched_at",
                params![key, json, etag, now()],
            )
            .map(|_| ())
        })
    }

    /// (json, etag, fetched_at)
    pub fn cache_get(&self, key: &str) -> Result<Option<(String, Option<String>, i64)>> {
        self.with(|c| c.query_row("SELECT json, etag, fetched_at FROM api_cache WHERE key = ?1", [key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional())
    }

    // ----------------------------------------------------------- backups

    pub fn save_backup<B: Serialize>(&self, repo: RepoId, id: &str, action: &str, refs: &B, created_at: i64) -> Result<()> {
        let json = serde_json::to_string(refs)?;
        self.with(|c| {
            c.execute(
                "INSERT INTO backups(id, repo_id, action, refs_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET refs_json = excluded.refs_json",
                params![id, repo, action, json, created_at],
            )
            .map(|_| ())
        })
    }

    /// (id, action, refs_json, created_at), newest first.
    pub fn backups(&self, repo: RepoId) -> Result<Vec<(String, String, String, i64)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, action, refs_json, created_at FROM backups WHERE repo_id = ?1 ORDER BY created_at DESC, id DESC")?;
            let rows = st.query_map([repo], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            rows.collect()
        })
    }

    pub fn delete_backup(&self, id: &str) -> Result<()> {
        self.with(|c| c.execute("DELETE FROM backups WHERE id = ?1", [id]).map(|_| ()))
    }

    // ---------------------------------------------- per-repo JSON records

    fn put_json<T: Serialize>(&self, table: &str, repo: RepoId, value: Option<&T>) -> Result<()> {
        match value {
            Some(v) => {
                let json = serde_json::to_string(v)?;
                self.with(|c| {
                    c.execute(
                        &format!("INSERT INTO {table}(repo_id, json) VALUES (?1, ?2) ON CONFLICT(repo_id) DO UPDATE SET json = excluded.json"),
                        params![repo, json],
                    )
                    .map(|_| ())
                })
            }
            None => self.with(|c| c.execute(&format!("DELETE FROM {table} WHERE repo_id = ?1"), [repo]).map(|_| ())),
        }
    }

    fn get_json<T: DeserializeOwned>(&self, table: &str, repo: RepoId) -> Result<Option<T>> {
        let s: Option<String> = self.with(|c| c.query_row(&format!("SELECT json FROM {table} WHERE repo_id = ?1"), [repo], |r| r.get(0)).optional())?;
        Ok(match s {
            Some(s) => Some(serde_json::from_str(&s)?),
            None => None,
        })
    }

    pub fn set_pending_sync<T: Serialize>(&self, repo: RepoId, v: Option<&T>) -> Result<()> {
        self.put_json("pending_syncs", repo, v)
    }
    pub fn pending_sync<T: DeserializeOwned>(&self, repo: RepoId) -> Result<Option<T>> {
        self.get_json("pending_syncs", repo)
    }
    pub fn set_operation<T: Serialize>(&self, repo: RepoId, v: Option<&T>) -> Result<()> {
        self.put_json("operations", repo, v)
    }
    pub fn operation<T: DeserializeOwned>(&self, repo: RepoId) -> Result<Option<T>> {
        self.get_json("operations", repo)
    }

    // ----------------------------------------------------------- answers

    pub fn set_answer(&self, repo: RepoId, key: &str, value: Option<&str>) -> Result<()> {
        self.with(|c| match value {
            Some(v) => c
                .execute(
                    "INSERT INTO repo_answers(repo_id, key, value) VALUES (?1, ?2, ?3) ON CONFLICT(repo_id, key) DO UPDATE SET value = excluded.value",
                    params![repo, key, v],
                )
                .map(|_| ()),
            None => c.execute("DELETE FROM repo_answers WHERE repo_id = ?1 AND key = ?2", params![repo, key]).map(|_| ()),
        })
    }

    pub fn answer(&self, repo: RepoId, key: &str) -> Result<Option<String>> {
        self.with(|c| c.query_row("SELECT value FROM repo_answers WHERE repo_id = ?1 AND key = ?2", params![repo, key], |r| r.get(0)).optional())
    }

    // ------------------------------------------------------- fork remotes

    pub fn touch_fork_remote(&self, repo: RepoId, remote: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO fork_remotes(repo_id, remote, last_used) VALUES (?1, ?2, ?3) ON CONFLICT(repo_id, remote) DO UPDATE SET last_used = excluded.last_used",
                params![repo, remote, now()],
            )
            .map(|_| ())
        })
    }

    pub fn stale_fork_remotes(&self, repo: RepoId, older_than: i64) -> Result<Vec<String>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT remote FROM fork_remotes WHERE repo_id = ?1 AND last_used < ?2")?;
            let rows = st.query_map(params![repo, older_than], |r| r.get(0))?;
            rows.collect()
        })
    }

    pub fn forget_fork_remote(&self, repo: RepoId, remote: &str) -> Result<()> {
        self.with(|c| c.execute("DELETE FROM fork_remotes WHERE repo_id = ?1 AND remote = ?2", params![repo, remote]).map(|_| ()))
    }

    // ---------------------------------------------------------- discards

    pub fn save_discard(&self, d: &DiscardRecord) -> Result<()> {
        let files = serde_json::to_string(&d.files)?;
        self.with(|c| {
            c.execute(
                "INSERT INTO discards(id, repo_id, folder, files_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![d.id, d.repo_id, d.folder.to_string_lossy(), files, d.created_at],
            )
            .map(|_| ())
        })
    }

    pub fn discards(&self) -> Result<Vec<DiscardRecord>> {
        let rows: Vec<(String, RepoId, String, String, i64)> = self.with(|c| {
            let mut st = c.prepare("SELECT id, repo_id, folder, files_json, created_at FROM discards ORDER BY created_at DESC")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
            rows.collect()
        })?;
        rows.into_iter()
            .map(|(id, repo_id, folder, files, created_at)| {
                Ok(DiscardRecord { id, repo_id, folder: folder.into(), files: serde_json::from_str(&files)?, created_at })
            })
            .collect()
    }

    pub fn delete_discard(&self, id: &str) -> Result<()> {
        self.with(|c| c.execute("DELETE FROM discards WHERE id = ?1", [id]).map(|_| ()))
    }

    // ---------------------------------------------------------- ui state

    pub fn set_ui<T: Serialize>(&self, key: &str, v: &T) -> Result<()> {
        let json = serde_json::to_string(v)?;
        self.with(|c| {
            c.execute("INSERT INTO ui_state(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, json]).map(|_| ())
        })
    }

    pub fn ui<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let s: Option<String> = self.with(|c| c.query_row("SELECT value FROM ui_state WHERE key = ?1", [key], |r| r.get(0)).optional())?;
        Ok(match s {
            Some(s) => serde_json::from_str(&s).ok(),
            None => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_id_is_not_reused_after_removing_only_repo() {
        let store = Store::open_in_memory().unwrap();
        let first = store.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap();
        assert_eq!(first, 1);
        store.remove_repo(first).unwrap();
        assert_eq!(store.add_repo(Path::new("/r/b"), "b", None, &[]).unwrap(), 2);
    }

    // R-155: removing a path and adding the very same path back gives it a
    // new id, so late work for the removed row can't land on the new one.
    #[test]
    fn readding_the_same_path_after_removal_gets_a_new_id() {
        let store = Store::open_in_memory().unwrap();
        let first = store.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap();
        store.remove_repo(first).unwrap();
        let again = store.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap();
        assert!(again > first, "re-added /r/a got id {again}, not newer than {first}");
        assert_eq!(store.repo_by_path(Path::new("/r/a")).unwrap().map(|r| r.id), Some(again));
    }

    #[test]
    fn repo_id_is_not_reused_after_removing_newest_repo() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap(), 1);
        let newest = store.add_repo(Path::new("/r/b"), "b", None, &[]).unwrap();
        assert_eq!(newest, 2);
        store.remove_repo(newest).unwrap();
        assert_eq!(store.add_repo(Path::new("/r/c"), "c", None, &[]).unwrap(), 3);
    }

    #[test]
    fn repo_id_sequence_survives_reopening_an_empty_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let store = Store::open(&db).unwrap();
        let first = store.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap();
        let newest = store.add_repo(Path::new("/r/b"), "b", None, &[]).unwrap();
        store.remove_repo(first).unwrap();
        store.remove_repo(newest).unwrap();
        drop(store);

        let store = Store::open(&db).unwrap();
        assert!(store.repos().unwrap().is_empty());
        assert_eq!(store.add_repo(Path::new("/r/c"), "c", None, &[]).unwrap(), newest + 1);
    }

    #[test]
    fn readding_repo_updates_metadata_without_allocating_an_id() {
        let store = Store::open_in_memory().unwrap();
        let path = Path::new("/r/a");
        let id = store.add_repo(path, "a", None, &[]).unwrap();
        assert_eq!(id, 1);
        store.with(|c| c.execute("UPDATE repos SET added_at = 10, last_opened = 20 WHERE id = ?1", [id])).unwrap();

        let remote_keys = vec!["github.com/owner/a".to_owned(), "github.com/fork/a".to_owned()];
        assert_eq!(store.add_repo(path, "updated", Some("owner"), &remote_keys).unwrap(), id);
        let repo = store.repo_by_path(path).unwrap().unwrap();
        assert_eq!(repo.id, id);
        assert_eq!(repo.name, "updated");
        assert_eq!(repo.group.as_deref(), Some("owner"));
        assert_eq!(repo.remote_keys, remote_keys);
        assert_eq!(repo.added_at, 10);
        assert_eq!(repo.last_opened, Some(20));
        assert_eq!(store.add_repo(Path::new("/r/b"), "b", None, &[]).unwrap(), 2);
    }

    #[test]
    fn migration_seeds_repo_id_sequence_from_v1_repos() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute_batch("INSERT INTO repos(id, path, name, added_at) VALUES (3, '/r/a', 'a', 0), (7, '/r/b', 'b', 0)").unwrap();
        drop(conn);

        let store = Store::open(&db).unwrap();
        let version: i64 = store.with(|c| c.pragma_query_value(None, "user_version", |r| r.get(0))).unwrap();
        assert_eq!(version, 2);
        let ids: Vec<_> = store.repos().unwrap().into_iter().map(|repo| repo.id).collect();
        assert_eq!(ids, [3, 7]);
        store.remove_repo(7).unwrap();
        assert_eq!(store.add_repo(Path::new("/r/c"), "c", None, &[]).unwrap(), 8);
    }

    #[test]
    fn missing_repo_id_sequence_is_recreated_above_existing_ids() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap(), 1);
        store.with(|c| c.execute("DELETE FROM sequences WHERE name = 'repos'", [])).unwrap();

        let id = store.add_repo(Path::new("/r/b"), "b", None, &[]).unwrap();
        assert_eq!(id, 2);
        store.remove_repo(id).unwrap();
        assert_eq!(store.add_repo(Path::new("/r/c"), "c", None, &[]).unwrap(), 3);
    }

    #[test]
    fn failed_repo_insert_rolls_back_id_allocation() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap(), 1);
        store
            .with(|c| {
                c.execute_batch(
                    "CREATE TRIGGER reject_repo BEFORE INSERT ON repos WHEN NEW.path = '/r/b'
                     BEGIN SELECT RAISE(ABORT, 'test insert failure'); END;",
                )
            })
            .unwrap();

        assert!(store.add_repo(Path::new("/r/b"), "b", None, &[]).is_err());
        assert!(store.repo_by_path(Path::new("/r/b")).unwrap().is_none());
        assert_eq!(store.add_repo(Path::new("/r/c"), "c", None, &[]).unwrap(), 2);
    }

    #[test]
    fn concurrent_repo_additions_allocate_distinct_ids() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("store.db");
        let first = Store::open(&db).unwrap();
        let second = Store::open(&db).unwrap();
        let start = std::sync::Barrier::new(2);

        let mut ids = std::thread::scope(|scope| {
            let a = scope.spawn(|| {
                start.wait();
                first.add_repo(Path::new("/r/a"), "a", None, &[]).unwrap()
            });
            start.wait();
            let b = second.add_repo(Path::new("/r/b"), "b", None, &[]).unwrap();
            [a.join().unwrap(), b]
        });
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
    }

    #[test]
    fn repos_and_records() {
        let s = Store::open_in_memory().unwrap();
        let id = s.add_repo(Path::new("/r/a"), "a", Some("owner"), &["github.com/owner/a".into()]).unwrap();
        let id2 = s.add_repo(Path::new("/r/a"), "a", Some("owner"), &[]).unwrap();
        assert_eq!(id, id2, "same path, same id");
        s.save_summary(id, &RepoSummary { branch: Some("main".into()), ahead: 1, ..Default::default() }).unwrap();
        assert_eq!(s.summaries().unwrap()[0].1.ahead, 1);
        s.save_draft(id, "main", &Draft { summary: "wip".into(), description: String::new() }).unwrap();
        assert_eq!(s.draft(id, "main").unwrap().unwrap().summary, "wip");
        s.save_draft(id, "main", &Draft::default()).unwrap();
        assert!(s.draft(id, "main").unwrap().is_none());
        s.set_answer(id, "pull", Some("rebase")).unwrap();
        assert_eq!(s.answer(id, "pull").unwrap().as_deref(), Some("rebase"));
        s.set_operation(id, Some(&vec![1, 2])).unwrap();
        assert_eq!(s.operation::<Vec<i32>>(id).unwrap(), Some(vec![1, 2]));
        s.save_backup(id, "b1", "Amend", &vec!["x"], 5).unwrap();
        assert_eq!(s.backups(id).unwrap().len(), 1);
        s.set_ui("selected_repo", &id).unwrap();
        assert_eq!(s.ui::<i64>("selected_repo").unwrap(), Some(id));
        // Removing a repo removes its records.
        s.remove_repo(id).unwrap();
        assert!(s.summaries().unwrap().is_empty());
        assert!(s.backups(id).unwrap().is_empty());
    }

    // R-35: a busy timeout is set, and lock errors are told apart from
    // damage so the banner can say which.
    #[test]
    fn open_sets_busy_timeout_and_classifies_errors() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.db");
        let s = Store::open(&p).unwrap();
        let ms: i64 = s.conn.lock().pragma_query_value(None, "busy_timeout", |r| r.get(0)).unwrap();
        assert_eq!(ms, BUSY_TIMEOUT.as_millis() as i64);
        drop(s);

        let bad = dir.path().join("bad.db");
        std::fs::write(&bad, vec![b'x'; 8192]).unwrap();
        let err = Store::open(&bad).err().expect("a non-database file is refused");
        assert!(!err.is_transient());
        assert!(err.open_reason().contains("damaged"), "{}", err.open_reason());

        let busy = StoreError::Sql(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None));
        assert!(busy.is_transient());
        assert!(busy.open_reason().contains("locked"));
    }

    #[test]
    fn migrations_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.db");
        Store::open(&p).unwrap().add_repo(Path::new("/a"), "a", None, &[]).unwrap();
        let s = Store::open(&p).unwrap();
        assert_eq!(s.repos().unwrap().len(), 1);
    }
}
