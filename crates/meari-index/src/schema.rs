//! Initial `SQLite` DDL matching `docs/data-spec.md`.

pub const INITIAL_SCHEMA_SQL: &str = r"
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
";
