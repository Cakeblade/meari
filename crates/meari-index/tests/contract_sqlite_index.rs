//! Contract tests for `SqliteStateIndex`
//! (docs/modules/daemon/interface.md §2, docs/data-spec.md §3, docs/plans/M1.md D8,
//! docs/plans/M2.md M2-a).

use meari_core::index::{
    IndexError, IndexMutation, RemoteIdentity, SearchQuery, StateIndex, VaultRecord, VaultState,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use meari_index::sqlite::SqliteStateIndex;

const VAULT: &str = "papers";
const OTHER_VAULT: &str = "notes";

fn backend(error: &rusqlite::Error) -> IndexError {
    IndexError::Backend(error.to_string())
}

fn remote() -> RemoteIdentity {
    RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-test")
}

/// An in-memory index with `VAULT` and `OTHER_VAULT` registered.
fn index() -> Result<SqliteStateIndex, IndexError> {
    let index = SqliteStateIndex::open_in_memory()?;
    for vault in [VAULT, OTHER_VAULT] {
        index.register_vault(vault, &format!("/vaults/{vault}"), &remote())?;
    }
    Ok(index)
}

fn count_rows(index: &SqliteStateIndex, sql: &str, vault: &str) -> Result<i64, IndexError> {
    index.with_connection(|conn| {
        conn.query_row(sql, [vault], |row| row.get(0))
            .map_err(|error| backend(&error))
    })
}

fn pragma(index: &SqliteStateIndex, name: &str) -> Result<i64, IndexError> {
    index.with_connection(|conn| {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .map_err(|error| backend(&error))
    })
}

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(1, vec![byte; 32])
}

fn file(parent_dir: &str, name: &str, content: u8) -> EntryRecord {
    EntryRecord {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        base_hash: Some(hash(content)),
        local_hash: Some(hash(content)),
        size: 1_000 + u64::from(content),
        mtime_ns: 1_700_000_000_000_000_000,
        status: SyncStatus::Synced,
    }
}

fn dir(parent_dir: &str, name: &str) -> EntryRecord {
    EntryRecord {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: true,
        base_hash: None,
        local_hash: None,
        size: 0,
        mtime_ns: 0,
        status: SyncStatus::Synced,
    }
}

fn upsert_all(
    index: &SqliteStateIndex,
    vault: &str,
    records: &[EntryRecord],
) -> Result<(), IndexError> {
    let mutations: Vec<IndexMutation> =
        records.iter().cloned().map(IndexMutation::Upsert).collect();
    index.apply_batch(vault, &mutations, None)
}

fn last_etag(index: &SqliteStateIndex, vault: &str) -> Result<Option<String>, IndexError> {
    let record = index
        .get_vault(vault)?
        .ok_or_else(|| IndexError::VaultNotFound(vault.to_owned()))?;
    Ok(record.last_etag)
}

fn paths(records: &[EntryRecord]) -> Vec<(String, String)> {
    records
        .iter()
        .map(|record| (record.parent_dir.clone(), record.name.clone()))
        .collect()
}

fn expected(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(parent_dir, name)| ((*parent_dir).to_owned(), (*name).to_owned()))
        .collect()
}

#[test]
fn get_entry_round_trips_every_field() {
    let index = index().expect("index");
    let mut record = file("2026/papers", "draft.pdf", 1);
    record.local_hash = Some(hash(2));
    record.size = 5_000_000_000;
    record.mtime_ns = -1;
    record.status = SyncStatus::Dirty;
    upsert_all(&index, VAULT, &[record.clone(), dir("", "2026")]).expect("upsert");

    assert_eq!(
        index
            .get_entry(VAULT, "2026/papers", "draft.pdf")
            .expect("get"),
        Some(record)
    );
    assert_eq!(
        index.get_entry(VAULT, "", "2026").expect("get"),
        Some(dir("", "2026"))
    );
    assert_eq!(
        index
            .get_entry(VAULT, "2026/papers", "missing.pdf")
            .expect("get"),
        None
    );
    assert_eq!(
        index
            .get_entry(OTHER_VAULT, "2026/papers", "draft.pdf")
            .expect("get"),
        None,
        "vaults are isolated"
    );

    for status in [
        SyncStatus::Synced,
        SyncStatus::Dirty,
        SyncStatus::Conflict,
        SyncStatus::Blocked,
    ] {
        let mut record = file("status", &format!("{status:?}"), 3);
        record.status = status;
        upsert_all(&index, VAULT, std::slice::from_ref(&record)).expect("upsert");
        assert_eq!(
            index.get_entry(VAULT, "status", &record.name).expect("get"),
            Some(record)
        );
    }
}

#[test]
fn list_dir_returns_direct_children_folders_first() {
    let index = index().expect("index");
    upsert_all(
        &index,
        VAULT,
        &[
            file("", "z.txt", 1),
            dir("", "b"),
            file("", "c.txt", 2),
            dir("", "a"),
            file("a", "x.txt", 3),
            dir("a", "deep"),
            file("a/deep", "y.txt", 4),
        ],
    )
    .expect("upsert");
    upsert_all(&index, OTHER_VAULT, &[file("", "other.txt", 5)]).expect("upsert");

    assert_eq!(
        paths(&index.list_dir(VAULT, "").expect("list")),
        expected(&[("", "a"), ("", "b"), ("", "c.txt"), ("", "z.txt")])
    );
    assert_eq!(
        paths(&index.list_dir(VAULT, "a").expect("list")),
        expected(&[("a", "deep"), ("a", "x.txt")]),
        "grandchild a/deep/y.txt is not listed"
    );
    assert_eq!(
        index.list_dir(VAULT, "empty").expect("list"),
        Vec::<EntryRecord>::new()
    );
}

#[test]
fn search_by_name_matches_case_insensitively_and_literally() {
    let index = index().expect("index");
    upsert_all(
        &index,
        VAULT,
        &[
            file("", "Report.docx", 1),
            file("docs", "report-final.pdf", 2),
            file("docs", "my_report.txt", 3),
            file("", "myXreport.txt", 4),
            file("", "100%.txt", 5),
            file("", "notes.md", 6),
            file("", r"back\slash.txt", 7),
        ],
    )
    .expect("upsert");
    upsert_all(&index, OTHER_VAULT, &[file("", "report.txt", 8)]).expect("upsert");
    let search = |keyword: &str, limit: usize| {
        let query = SearchQuery {
            keyword: keyword.to_owned(),
            limit,
        };
        paths(&index.search_by_name(VAULT, &query).expect("search"))
    };

    // Ordered by (parent_dir, name) in byte order; ASCII case is ignored when matching.
    assert_eq!(
        search("REPORT", 10),
        expected(&[
            ("", "Report.docx"),
            ("", "myXreport.txt"),
            ("docs", "my_report.txt"),
            ("docs", "report-final.pdf"),
        ])
    );
    // `_`, `%` and `\` are literal characters, not LIKE wildcards or escapes.
    assert_eq!(
        search("_report", 10),
        expected(&[("docs", "my_report.txt")])
    );
    assert_eq!(search("%", 10), expected(&[("", "100%.txt")]));
    assert_eq!(search(r"\s", 10), expected(&[("", r"back\slash.txt")]));
    // The limit keeps the first results in order.
    assert_eq!(
        search("report", 2),
        expected(&[("", "Report.docx"), ("", "myXreport.txt")])
    );
    assert_eq!(search("report", 0), expected(&[]));
}

#[test]
fn contains_hash_looks_at_base_hashes_in_every_vault() {
    let index = index().expect("index");
    let mut edited = file("", "a.txt", 1);
    edited.local_hash = Some(hash(2));
    upsert_all(&index, VAULT, &[edited]).expect("upsert");
    upsert_all(&index, OTHER_VAULT, &[file("", "b.txt", 3)]).expect("upsert");

    assert!(index.contains_hash(&hash(1)).expect("lookup"), "base hash");
    assert!(
        index.contains_hash(&hash(3)).expect("lookup"),
        "base hash in another vault"
    );
    assert!(
        !index.contains_hash(&hash(2)).expect("lookup"),
        "local-only content is not uploaded yet (D8)"
    );
    assert!(
        !index
            .contains_hash(&TaggedHash::new(2, vec![1; 32]))
            .expect("lookup"),
        "the algorithm tag is part of the hash"
    );
    assert!(!index.contains_hash(&hash(9)).expect("lookup"));
}

#[test]
fn apply_batch_upserts_removes_and_records_the_etag() {
    let index = index().expect("index");
    index
        .apply_batch(
            VAULT,
            &[
                IndexMutation::Upsert(file("", "a.txt", 1)),
                IndexMutation::Upsert(file("", "b.txt", 2)),
            ],
            Some("etag-1"),
        )
        .expect("first batch");
    assert_eq!(
        last_etag(&index, VAULT).expect("etag"),
        Some("etag-1".to_owned())
    );

    index
        .apply_batch(
            VAULT,
            &[
                IndexMutation::Upsert(file("", "a.txt", 3)),
                IndexMutation::Remove {
                    parent_dir: String::new(),
                    name: "b.txt".to_owned(),
                },
                IndexMutation::Remove {
                    parent_dir: String::new(),
                    name: "never-existed.txt".to_owned(),
                },
            ],
            None,
        )
        .expect("second batch");
    assert_eq!(
        index.get_entry(VAULT, "", "a.txt").expect("get"),
        Some(file("", "a.txt", 3)),
        "upsert replaces the row"
    );
    assert_eq!(index.get_entry(VAULT, "", "b.txt").expect("get"), None);
    assert_eq!(
        last_etag(&index, VAULT).expect("etag"),
        Some("etag-1".to_owned()),
        "no new etag keeps the old one"
    );
}

#[test]
fn failed_batch_changes_nothing() {
    let index = index().expect("index");
    index
        .apply_batch(
            VAULT,
            &[IndexMutation::Upsert(file("", "a.txt", 1))],
            Some("etag-1"),
        )
        .expect("first batch");
    // Make any insert named "poison" fail inside the database.
    index
        .with_connection(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER poison BEFORE INSERT ON entries WHEN NEW.name = 'poison'
                 BEGIN SELECT RAISE(ABORT, 'poisoned row'); END;",
            )
            .map_err(|error| backend(&error))
        })
        .expect("trigger");

    let result = index.apply_batch(
        VAULT,
        &[
            IndexMutation::Upsert(file("", "good.txt", 2)),
            IndexMutation::Remove {
                parent_dir: String::new(),
                name: "a.txt".to_owned(),
            },
            IndexMutation::Upsert(file("", "poison", 3)),
        ],
        Some("etag-2"),
    );

    assert!(matches!(result, Err(IndexError::Backend(_))));
    assert_eq!(
        index.get_entry(VAULT, "", "good.txt").expect("get"),
        None,
        "earlier upsert rolled back"
    );
    assert_eq!(
        index.get_entry(VAULT, "", "a.txt").expect("get"),
        Some(file("", "a.txt", 1)),
        "earlier remove rolled back"
    );
    assert_eq!(
        last_etag(&index, VAULT).expect("etag"),
        Some("etag-1".to_owned()),
        "etag unchanged"
    );
}

#[test]
fn unregistered_vault_is_rejected() {
    let index = index().expect("index");
    for new_etag in [None, Some("etag-1")] {
        let result = index.apply_batch(
            "ghost",
            &[IndexMutation::Upsert(file("", "a.txt", 1))],
            new_etag,
        );
        assert!(
            matches!(&result, Err(IndexError::VaultNotFound(id)) if id == "ghost"),
            "etag {new_etag:?}: {result:?}"
        );
    }
    assert_eq!(index.get_entry("ghost", "", "a.txt").expect("get"), None);
}

#[test]
fn vaults_register_and_read_back() {
    let index = SqliteStateIndex::open_in_memory().expect("index");
    let spelled = RemoteIdentity::new("HTTPS://Account.R2.CloudflareStorage.com/", "meari-test");
    index
        .register_vault("papers", "/data/papers", &spelled)
        .expect("register papers");
    index
        .register_vault("notes", "/data/notes", &remote())
        .expect("register notes");

    assert_eq!(
        index.get_vault("papers").expect("get"),
        Some(VaultRecord {
            vault_id: "papers".to_owned(),
            local_path: "/data/papers".to_owned(),
            remote: remote(),
            last_etag: None,
            filter_preset: true,
            state: VaultState::Synced,
            last_synced_at_ms: None,
            last_error: None,
            watch_error: None,
            filter_gen: 0,
        })
    );
    assert_eq!(index.get_vault("ghost").expect("get"), None);
    let ids: Vec<String> = index
        .list_vaults()
        .expect("list")
        .into_iter()
        .map(|vault| vault.vault_id)
        .collect();
    assert_eq!(ids, ["notes", "papers"], "ordered by vault_id");

    index
        .apply_batch("papers", &[], Some("etag-1"))
        .expect("record etag");
    assert_eq!(
        last_etag(&index, "papers").expect("etag"),
        Some("etag-1".to_owned())
    );
}

#[test]
fn duplicate_vault_id_is_rejected() {
    let index = index().expect("index");
    let result = index.register_vault(VAULT, "/elsewhere/papers", &remote());
    assert!(
        matches!(&result, Err(IndexError::VaultAlreadyExists(id)) if id == VAULT),
        "{result:?}"
    );
    assert_eq!(
        index
            .get_vault(VAULT)
            .expect("get")
            .expect("still registered")
            .local_path,
        "/vaults/papers",
        "the first registration is kept"
    );
}

#[test]
fn overlapping_vault_paths_are_rejected_component_by_component() {
    let index = SqliteStateIndex::open_in_memory().expect("index");
    index
        .register_vault("base", "/data/vault", &remote())
        .expect("register base");
    for (id, path) in [
        ("same", "/data/vault"),
        ("trailing", "/data/vault/"),
        ("child", "/data/vault/sub"),
        ("parent", "/data"),
    ] {
        let result = index.register_vault(id, path, &remote());
        assert!(
            matches!(result, Err(IndexError::OverlappingVaultPath(_))),
            "{path}: {result:?}"
        );
        assert_eq!(index.get_vault(id).expect("get"), None, "{path} not stored");
    }
    // A shared string prefix is not containment.
    index
        .register_vault("sibling", "/data/vault2", &remote())
        .expect("register sibling");
    index
        .register_vault("other", "/data/other", &remote())
        .expect("register other");

    // Windows paths use `\` between components.
    let windows = SqliteStateIndex::open_in_memory().expect("index");
    windows
        .register_vault("base", r"C:\Users\me\Vault", &remote())
        .expect("register base");
    let result = windows.register_vault("child", r"C:\Users\me\Vault\Sub", &remote());
    assert!(
        matches!(result, Err(IndexError::OverlappingVaultPath(_))),
        "{result:?}"
    );
    windows
        .register_vault("sibling", r"C:\Users\me\Vault2", &remote())
        .expect("register sibling");
}

#[test]
fn vault_paths_that_cannot_be_compared_are_rejected() {
    let index = SqliteStateIndex::open_in_memory().expect("index");
    for path in [
        "",
        "vault",
        "./vault",
        "data/vault",
        "C:",
        "C:vault",
        "/data/../vault",
        "/data/./vault",
        r"C:\data\..\vault",
        r"\\?\C:\data\.",
        // A bare root has no components, so it would overlap every other path.
        "/",
        r"\\",
        r"\\?\UNC\",
    ] {
        let result = index.register_vault("bad", path, &remote());
        assert!(
            matches!(&result, Err(IndexError::InvalidVaultPath(rejected)) if rejected == path),
            "{path:?}: {result:?}"
        );
    }
    assert_eq!(index.list_vaults().expect("list"), []);

    // The path check runs before the duplicate-id check.
    index
        .register_vault("papers", "/data/papers", &remote())
        .expect("register papers");
    let result = index.register_vault("papers", "relative", &remote());
    assert!(
        matches!(result, Err(IndexError::InvalidVaultPath(_))),
        "{result:?}"
    );

    // Rooted spellings are accepted on every OS; the value is stored as given.
    for (id, path) in [
        ("drive", r"C:\Vault"),
        ("drive_slash", "D:/Vault"),
        ("unc", r"\\server\share\vault"),
        ("verbatim_volume", r"\\?\Volume{0f1e}\vault"),
        ("dots_in_names", "/data/..hidden/.vault"),
    ] {
        index
            .register_vault(id, path, &remote())
            .unwrap_or_else(|error| panic!("{path}: {error}"));
        assert_eq!(
            index
                .get_vault(id)
                .expect("get")
                .expect("stored")
                .local_path,
            path
        );
    }
}

#[test]
fn extended_length_prefixes_do_not_hide_overlap() {
    let index = SqliteStateIndex::open_in_memory().expect("index");
    index
        .register_vault("plain", r"C:\Users\me\Vault", &remote())
        .expect("register plain");
    index
        .register_vault("share", r"\\server\share\vault", &remote())
        .expect("register share");
    for (id, path) in [
        ("verbatim_same", r"\\?\C:\Users\me\Vault"),
        ("verbatim_child", r"\\?\C:\Users\me\Vault\Sub"),
        ("verbatim_parent", r"\\?\C:\Users"),
        ("verbatim_unc_child", r"\\?\UNC\server\share\vault\sub"),
        ("verbatim_unc_parent", r"\\?\UNC\server\share"),
    ] {
        let result = index.register_vault(id, path, &remote());
        assert!(
            matches!(result, Err(IndexError::OverlappingVaultPath(_))),
            "{path}: {result:?}"
        );
    }
    index
        .register_vault("verbatim_sibling", r"\\?\C:\Users\me\Vault2", &remote())
        .expect("a sibling with a prefix is not containment");

    // A stored prefixed path blocks plain spellings too.
    let prefixed = SqliteStateIndex::open_in_memory().expect("index");
    prefixed
        .register_vault("verbatim", r"\\?\D:\Data", &remote())
        .expect("register verbatim");
    prefixed
        .register_vault("verbatim_unc", r"\\?\UNC\nas\home", &remote())
        .expect("register verbatim unc");
    for (id, path) in [
        ("plain_child", r"D:\Data\x"),
        ("unc_child", r"\\nas\home\x"),
    ] {
        let result = prefixed.register_vault(id, path, &remote());
        assert!(
            matches!(result, Err(IndexError::OverlappingVaultPath(_))),
            "{path}: {result:?}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_compares_vault_paths_without_case() {
    let index = SqliteStateIndex::open_in_memory().expect("index");
    index
        .register_vault("base", r"C:\Users\Me\Vault", &remote())
        .expect("register base");
    index
        .register_vault("accented", r"C:\Données", &remote())
        .expect("register accented");
    for (id, path) in [
        ("lower", r"c:\users\me\vault"),
        ("upper_child", r"C:\USERS\ME\VAULT\Sub"),
        ("parent", r"c:\Users"),
        ("verbatim", r"\\?\c:\users\me\VAULT"),
        ("accented_child", r"C:\DONNÉES\x"),
    ] {
        let result = index.register_vault(id, path, &remote());
        assert!(
            matches!(result, Err(IndexError::OverlappingVaultPath(_))),
            "{path}: {result:?}"
        );
    }
    index
        .register_vault("sibling", r"c:\users\me\vault2", &remote())
        .expect("register sibling");
}

#[cfg(not(windows))]
#[test]
fn other_systems_compare_vault_paths_with_case() {
    let index = SqliteStateIndex::open_in_memory().expect("index");
    index
        .register_vault("base", "/data/vault", &remote())
        .expect("register base");
    for (id, path) in [
        ("upper", "/data/Vault"),
        ("upper_parent", "/DATA/vault/sub"),
    ] {
        index
            .register_vault(id, path, &remote())
            .unwrap_or_else(|error| panic!("{path}: {error}"));
    }
}

#[test]
fn list_entries_returns_the_whole_vault_in_key_order() {
    let index = index().expect("index");
    upsert_all(
        &index,
        VAULT,
        &[
            file("b", "x.txt", 1),
            dir("", "b"),
            file("", "Z.txt", 2),
            file("", "a.txt", 3),
            dir("", "a"),
            file("a", "y.txt", 4),
            file("a/deep", "z.txt", 5),
        ],
    )
    .expect("upsert");
    upsert_all(&index, OTHER_VAULT, &[file("", "other.txt", 6)]).expect("upsert");

    // Binary (parent_dir, name) order, the same as `EntryKey`'s `Ord`: uppercase sorts before
    // lowercase, and a shorter prefix sorts first.
    assert_eq!(
        paths(&index.list_entries(VAULT).expect("list")),
        expected(&[
            ("", "Z.txt"),
            ("", "a"),
            ("", "a.txt"),
            ("", "b"),
            ("a", "y.txt"),
            ("a/deep", "z.txt"),
            ("b", "x.txt"),
        ])
    );
    let entries = index.list_entries(VAULT).expect("list");
    assert_eq!(
        entries.iter().find(|entry| entry.name == "y.txt"),
        Some(&file("a", "y.txt", 4)),
        "every field is returned"
    );

    let result = index.list_entries("ghost");
    assert!(
        matches!(&result, Err(IndexError::VaultNotFound(id)) if id == "ghost"),
        "{result:?}"
    );
}

#[test]
fn foreign_keys_tie_rows_to_registered_vaults() {
    let index = index().expect("index");
    upsert_all(&index, VAULT, &[file("", "a.txt", 1)]).expect("upsert");

    let orphan_entry = index.with_connection(|conn| {
        conn.execute(
            "INSERT INTO entries (vault_id, parent_dir, name, is_dir) VALUES ('ghost', '', 'x', 0)",
            [],
        )
        .map_err(|error| backend(&error))
    });
    assert!(orphan_entry.is_err(), "entries need a registered vault");
    let orphan_issue = index.with_connection(|conn| {
        conn.execute(
            "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at)
             VALUES ('ghost', 1, 'x', 'y', 0)",
            [],
        )
        .map_err(|error| backend(&error))
    });
    assert!(orphan_issue.is_err(), "issues need a registered vault");

    // Removing a vault removes its rows (ON DELETE CASCADE). There is no removal API until M4.
    index
        .with_connection(|conn| {
            conn.execute(
                "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at)
                 VALUES (?1, 1, 'a.txt', 'conflict', 0)",
                [VAULT],
            )
            .map_err(|error| backend(&error))?;
            conn.execute("DELETE FROM vaults WHERE vault_id = ?1", [VAULT])
                .map_err(|error| backend(&error))
        })
        .expect("delete vault");
    assert_eq!(
        count_rows(
            &index,
            "SELECT COUNT(*) FROM entries WHERE vault_id = ?1",
            VAULT
        )
        .expect("count"),
        0
    );
    assert_eq!(
        count_rows(
            &index,
            "SELECT COUNT(*) FROM inbox_issues WHERE vault_id = ?1",
            VAULT
        )
        .expect("count"),
        0
    );
}

#[test]
fn file_database_tracks_its_schema_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("state.db");
    {
        let index = SqliteStateIndex::open(&path).expect("create");
        assert_eq!(pragma(&index, "user_version").expect("pragma"), 5);
        assert_eq!(pragma(&index, "foreign_keys").expect("pragma"), 1);
        assert!(pragma(&index, "busy_timeout").expect("pragma") >= 5_000);
        index
            .register_vault(VAULT, "/vaults/papers", &remote())
            .expect("register");
    }

    {
        let reopened = SqliteStateIndex::open(&path).expect("reopen");
        assert!(
            reopened.get_vault(VAULT).expect("get").is_some(),
            "data survives reopening"
        );
        assert_eq!(pragma(&reopened, "foreign_keys").expect("pragma"), 1);
    }

    // A database written by a newer schema is refused rather than guessed at.
    rusqlite::Connection::open(&path)
        .expect("raw open")
        .execute_batch("PRAGMA user_version = 6")
        .expect("bump version");
    let result = SqliteStateIndex::open(&path);
    assert!(
        matches!(result, Err(IndexError::Backend(_))),
        "{:?}",
        result.as_ref().err()
    );
}
