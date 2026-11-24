//! Contract tests for `SqliteStateIndex`
//! (docs/modules/daemon/interface.md §2, docs/data-spec.md §3, docs/plans/M1.md D8).

use meari_core::index::{IndexError, IndexMutation, SearchQuery, StateIndex};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use meari_index::sqlite::SqliteStateIndex;

const VAULT: &str = "papers";
const OTHER_VAULT: &str = "notes";

fn backend(error: &rusqlite::Error) -> IndexError {
    IndexError::Backend(error.to_string())
}

/// An in-memory index with `VAULT` and `OTHER_VAULT` registered. Vault registration has no
/// API until M2, so the rows are inserted with SQL.
fn index() -> Result<SqliteStateIndex, IndexError> {
    let index = SqliteStateIndex::open_in_memory()?;
    index.with_connection(|conn| {
        for vault in [VAULT, OTHER_VAULT] {
            conn.execute(
                "INSERT INTO vaults (vault_id, local_path) VALUES (?1, ?2)",
                rusqlite::params![vault, format!("/vaults/{vault}")],
            )
            .map_err(|error| backend(&error))?;
        }
        Ok(())
    })?;
    Ok(index)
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
    index.with_connection(|conn| {
        conn.query_row(
            "SELECT last_etag FROM vaults WHERE vault_id = ?1",
            [vault],
            |row| row.get(0),
        )
        .map_err(|error| backend(&error))
    })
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
