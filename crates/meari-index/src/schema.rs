//! `SQLite` schema matching `docs/data-spec.md`.

macro_rules! v2_schema_sql {
    () => {
        r"
ALTER TABLE vaults ADD COLUMN last_synced_at_ms INTEGER;
ALTER TABLE vaults ADD COLUMN last_error TEXT;
ALTER TABLE vaults ADD COLUMN watch_error TEXT;
ALTER TABLE inbox_issues ADD COLUMN approval_token TEXT;
ALTER TABLE inbox_issues ADD COLUMN requested_action INTEGER;

UPDATE vaults SET state = 0 WHERE state = 1;

CREATE UNIQUE INDEX idx_issues_open_hold ON inbox_issues (vault_id)
    WHERE kind = 3 AND resolved = 0;
CREATE UNIQUE INDEX idx_issues_open_target ON inbox_issues (vault_id, kind, target_path)
    WHERE resolved = 0;
"
    };
}

pub(crate) const MIGRATE_V1_SQL: &str = v2_schema_sql!();

macro_rules! v3_schema_sql {
    () => {
        r"
ALTER TABLE vaults ADD COLUMN trash_state INTEGER NOT NULL DEFAULT 0;

CREATE TABLE blocked_paths (
    vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    path     TEXT NOT NULL,
    reason   INTEGER NOT NULL,
    PRIMARY KEY (vault_id, path)
) WITHOUT ROWID;
"
    };
}

pub(crate) const MIGRATE_V2_SQL: &str = v3_schema_sql!();

macro_rules! v4_schema_sql {
    () => {
        r"
ALTER TABLE inbox_issues ADD COLUMN excludable INTEGER NOT NULL DEFAULT 0;

CREATE TABLE vault_exclusions (
    vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    pattern  TEXT NOT NULL COLLATE NOCASE,
    PRIMARY KEY (vault_id, pattern)
) WITHOUT ROWID;
"
    };
}

pub(crate) const MIGRATE_V3_SQL: &str = v4_schema_sql!();

macro_rules! v5_schema_sql {
    () => {
        r"
ALTER TABLE vaults ADD COLUMN filter_gen INTEGER NOT NULL DEFAULT 0;
"
    };
}

pub(crate) const MIGRATE_V4_SQL: &str = v5_schema_sql!();

/// Full DDL script that creates a fresh schema v5 `SQLite` state database.
pub const INITIAL_SCHEMA_SQL: &str = concat!(
    r"
CREATE TABLE IF NOT EXISTS vaults (
    vault_id        TEXT PRIMARY KEY,
    local_path      TEXT NOT NULL UNIQUE,
    remote_endpoint TEXT NOT NULL,
    remote_bucket   TEXT NOT NULL,
    last_etag       TEXT,
    filter_preset   INTEGER NOT NULL DEFAULT 1,
    state           INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS entries (
    vault_id    TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    parent_dir  TEXT NOT NULL,
    name        TEXT NOT NULL,
    is_dir      INTEGER NOT NULL,
    base_hash   BLOB,
    local_hash  BLOB,
    size        INTEGER NOT NULL DEFAULT 0,
    mtime_ns    INTEGER NOT NULL DEFAULT 0,
    sync_status INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (vault_id, parent_dir, name)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_entries_name
    ON entries (vault_id, name COLLATE NOCASE);

CREATE INDEX IF NOT EXISTS idx_entries_hash
    ON entries (base_hash)
    WHERE base_hash IS NOT NULL;

CREATE TABLE IF NOT EXISTS inbox_issues (
    issue_id    INTEGER PRIMARY KEY AUTOINCREMENT,
    vault_id    TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
    kind        INTEGER NOT NULL,
    target_path TEXT NOT NULL,
    detail_msg  TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    resolved    INTEGER NOT NULL DEFAULT 0
);
",
    v2_schema_sql!(),
    v3_schema_sql!(),
    v4_schema_sql!(),
    v5_schema_sql!()
);
