-- gh-rustop database, migration 1 (§5.8).

CREATE TABLE repos (
    id          INTEGER PRIMARY KEY,
    path        TEXT NOT NULL UNIQUE,
    name        TEXT NOT NULL,
    -- GitHub owner for grouping, NULL for "Other".
    group_name  TEXT,
    -- Normalised github.com/<owner>/<repo> of each remote, ';'-separated.
    remote_keys TEXT NOT NULL DEFAULT '',
    added_at    INTEGER NOT NULL,
    last_opened INTEGER
);

-- ~1 KB per repo, for instant start and switching (P1, P6).
CREATE TABLE repo_summaries (
    repo_id       INTEGER PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
    branch        TEXT,
    ahead         INTEGER NOT NULL DEFAULT 0,
    behind        INTEGER NOT NULL DEFAULT 0,
    changed_files INTEGER NOT NULL DEFAULT 0,
    conflicted    INTEGER NOT NULL DEFAULT 0,
    updated_at    INTEGER NOT NULL
);

CREATE TABLE drafts (
    repo_id     INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    branch      TEXT NOT NULL,
    summary     TEXT NOT NULL,
    description TEXT NOT NULL,
    PRIMARY KEY (repo_id, branch)
);

CREATE TABLE api_cache (
    key        TEXT PRIMARY KEY,
    json       TEXT NOT NULL,
    etag       TEXT,
    fetched_at INTEGER NOT NULL
);

CREATE TABLE backups (
    id         TEXT PRIMARY KEY,
    repo_id    INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    action     TEXT NOT NULL,
    refs_json  TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX backups_repo ON backups(repo_id, created_at);

CREATE TABLE pending_syncs (
    repo_id INTEGER PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
    json    TEXT NOT NULL
);

-- In-progress squash merges and stash applies (F5).
CREATE TABLE operations (
    repo_id INTEGER PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
    json    TEXT NOT NULL
);

-- Per-repo remembered answers (pull mode, force-push warnings, notices).
CREATE TABLE repo_answers (
    repo_id INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    key     TEXT NOT NULL,
    value   TEXT NOT NULL,
    PRIMARY KEY (repo_id, key)
);

CREATE TABLE fork_remotes (
    repo_id   INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    remote    TEXT NOT NULL,
    last_used INTEGER NOT NULL,
    PRIMARY KEY (repo_id, remote)
);

CREATE TABLE discards (
    id         TEXT PRIMARY KEY,
    repo_id    INTEGER NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    folder     TEXT NOT NULL,
    files_json TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE ui_state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
