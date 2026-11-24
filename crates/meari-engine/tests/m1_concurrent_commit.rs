//! Concurrent manifest commits preserve losing devices until a fresh sync succeeds.

#[expect(
    dead_code,
    reason = "The shared support also provides deletion and single-entry lookup for other scenarios"
)]
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use meari_core::index::IndexError;
use meari_core::model::{
    EntryKey, EntryRecord, NodeSnapshot, TrashEntry, VaultManifest, blob_object_key,
};
use meari_core::policy::{ConflictOp, DownloadOp, SyncPlan, TrashOp, UploadOp};
use meari_core::storage::{ETag, ObjectStore, StorageError};
use support::{Cloud, Device, LocalItem, PreparedSync, SyncOutcome, TestResult, hash};

const VAULT: &str = "papers";
const COPY_NAME: &str = "plan (linux-laptop).md";
const FILES: [(&str, &[u8]); 4] = [
    ("a.md", b"a"),
    ("b.md", b"b"),
    ("c.md", b"c"),
    ("d.md", b"d"),
];

#[tokio::test]
async fn stale_commit_preserves_state_and_retry_creates_conflict_copy() -> TestResult {
    let cloud = Cloud::new(VAULT)?;
    let mut a = Device::new(VAULT, "win-desktop").await?;
    let mut b = Device::new(VAULT, "linux-laptop").await?;
    a.create_dir("", "docs")?;
    a.write_file("docs", "plan.md", b"v1")?;
    let e1 = a.sync(&cloud).await?.etag.ok_or("initial ETag missing")?;
    assert_eq!(b.sync(&cloud).await?.etag.as_ref(), Some(&e1));
    assert_eq!(a.last_etag.as_ref(), Some(&e1));
    assert_eq!(b.last_etag.as_ref(), Some(&e1));

    a.write_file("docs", "plan.md", b"from A")?;
    b.write_file("docs", "plan.md", b"from B")?;
    let before_a = DeviceState::read(&a).await?;
    let before_b = DeviceState::read(&b).await?;
    let pa = a.prepare_sync(&cloud).await?;
    let pb = b.prepare_sync(&cloud).await?;
    assert_prepared_upload(&pa, &e1, "plan.md", b"from A").await?;
    assert_prepared_upload(&pb, &e1, "plan.md", b"from B").await?;
    assert_eq!(DeviceState::read(&a).await?, before_a);
    assert_eq!(DeviceState::read(&b).await?, before_b);
    assert_eq!(before_b.indexed_etag.as_ref(), Some(&e1));
    assert_eq!(before_b.last_etag.as_ref(), Some(&e1));

    let e2 = a
        .finish_sync(&cloud, pa)
        .await??
        .etag
        .ok_or("winning ETag missing")?;
    assert_ne!(e2, e1);
    let result = b.finish_sync(&cloud, pb).await?;
    assert!(matches!(result, Err(StorageError::PreconditionFailed)));
    assert_eq!(DeviceState::read(&b).await?, before_b);
    assert_eq!(b.indexed_etag().await?.as_ref(), Some(&e1));
    assert_eq!(b.last_etag.as_ref(), Some(&e1));
    assert_losing_blob_is_unreferenced(&cloud, &e2).await?;

    let e3 = retry_conflict(&cloud, &mut b, &e2).await?;
    let outcome = a.sync(&cloud).await?;
    assert_eq!(
        outcome.plan,
        SyncPlan {
            downloads: vec![DownloadOp {
                entry: file(COPY_NAME, b"from B").await?,
            }],
            ..SyncPlan::default()
        }
    );
    assert_eq!(outcome.etag.as_ref(), Some(&e3));
    assert_eq!(a.local, b.local);
    assert_eq!(a.base, b.base);
    assert_eq!(a.indexed_etag().await?.as_ref(), Some(&e3));
    assert_eq!(b.indexed_etag().await?.as_ref(), Some(&e3));
    assert_eq!(cloud.read_manifest().await?.0.as_ref(), Some(&e3));
    Ok(())
}

async fn assert_losing_blob_is_unreferenced(cloud: &Cloud, e2: &ETag) -> TestResult {
    let (etag, manifest) = cloud.read_manifest().await?;
    assert_eq!(etag.as_ref(), Some(e2));
    assert_eq!(manifest.entries.len(), 2);
    assert_manifest_file(&manifest, "plan.md", b"from A").await?;
    let losing_hash = hash(b"from B").await?;
    assert!(
        manifest
            .entries
            .iter()
            .all(|entry| entry.blob_hash.as_ref() != Some(&losing_hash))
    );
    assert_eq!(manifest.trash, Vec::<TrashEntry>::new());
    assert!(
        cloud
            .store
            .head(&blob_object_key(&losing_hash))
            .await?
            .is_some()
    );
    assert_eq!(cloud.read_blob(&losing_hash).await?, b"from B");
    Ok(())
}

async fn retry_conflict(cloud: &Cloud, b: &mut Device, e2: &ETag) -> TestResult<ETag> {
    let outcome = b.sync(cloud).await?;
    assert_eq!(
        outcome.plan,
        SyncPlan {
            conflicts: vec![ConflictOp {
                local_entry: file("plan.md", b"from B").await?,
                remote_entry: file("plan.md", b"from A").await?,
                conflict_copy_name: COPY_NAME.to_owned(),
            }],
            ..SyncPlan::default()
        }
    );
    let e3 = outcome.etag.ok_or("conflict commit ETag missing")?;
    assert_ne!(&e3, e2);
    let (etag, manifest) = cloud.read_manifest().await?;
    assert_eq!(etag.as_ref(), Some(&e3));
    assert_eq!(manifest.entries.len(), 3);
    assert_manifest_file(&manifest, "plan.md", b"from A").await?;
    assert_manifest_file(&manifest, COPY_NAME, b"from B").await?;
    assert_local_file(b, "plan.md", b"from A");
    assert_local_file(b, COPY_NAME, b"from B");
    assert_eq!(b.indexed_etag().await?.as_ref(), Some(&e3));
    assert_eq!(b.last_etag.as_ref(), Some(&e3));
    Ok(e3)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exactly_one_concurrent_commit_wins_and_distinct_files_converge() -> TestResult {
    let cloud = Cloud::new(VAULT)?;
    let mut a = Device::new(VAULT, "win-desktop").await?;
    let mut b = Device::new(VAULT, "linux-laptop").await?;
    let mut c = Device::new(VAULT, "mac-mini").await?;
    let mut d = Device::new(VAULT, "nas").await?;
    a.create_dir("", "docs")?;
    let e1 = a.sync(&cloud).await?.etag.ok_or("initial ETag missing")?;
    for device in [&mut b, &mut c, &mut d] {
        assert_eq!(device.sync(&cloud).await?.etag.as_ref(), Some(&e1));
        assert_eq!(device.base, a.base);
    }
    for (device, (name, bytes)) in [&mut a, &mut b, &mut c, &mut d].into_iter().zip(FILES) {
        assert_eq!(device.last_etag.as_ref(), Some(&e1));
        assert_eq!(device.indexed_etag().await?.as_ref(), Some(&e1));
        device.write_file("docs", name, bytes)?;
    }
    let before = [
        DeviceState::read(&a).await?,
        DeviceState::read(&b).await?,
        DeviceState::read(&c).await?,
        DeviceState::read(&d).await?,
    ];
    let prepared = [
        a.prepare_sync(&cloud).await?,
        b.prepare_sync(&cloud).await?,
        c.prepare_sync(&cloud).await?,
        d.prepare_sync(&cloud).await?,
    ];
    for ((prepared, device), (state, (name, bytes))) in prepared
        .iter()
        .zip([&a, &b, &c, &d])
        .zip(before.iter().zip(FILES))
    {
        assert_prepared_upload(prepared, &e1, name, bytes).await?;
        assert_eq!(&DeviceState::read(device).await?, state);
    }
    let [pa, pb, pc, pd] = prepared;
    let (ra, rb, rc, rd) = tokio::join!(
        a.finish_sync(&cloud, pa),
        b.finish_sync(&cloud, pb),
        c.finish_sync(&cloud, pc),
        d.finish_sync(&cloud, pd),
    );
    let results = [ra?, rb?, rc?, rd?];
    let mut devices = [a, b, c, d];
    assert_race_results(&cloud, &devices, &before, &results, &e1).await?;

    for ((device, result), (name, bytes)) in devices.iter_mut().zip(&results).zip(FILES) {
        if result.is_err() {
            let outcome = device.sync(&cloud).await?;
            assert_eq!(outcome.plan.conflicts, Vec::<ConflictOp>::new());
            assert_eq!(
                outcome.plan.uploads,
                [UploadOp {
                    entry: file(name, bytes).await?,
                }]
            );
            assert_eq!(outcome.plan.remote_trash_moves, Vec::<TrashOp>::new());
            let etag = outcome.etag.ok_or("retry ETag missing")?;
            assert_eq!(device.indexed_etag().await?.as_ref(), Some(&etag));
            assert_eq!(cloud.read_manifest().await?.0.as_ref(), Some(&etag));
        }
    }
    assert_final_convergence(&cloud, &mut devices).await?;
    Ok(())
}

async fn assert_race_results(
    cloud: &Cloud,
    devices: &[Device; 4],
    before: &[DeviceState; 4],
    results: &[Result<SyncOutcome, StorageError>; 4],
    e1: &ETag,
) -> TestResult {
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|result| result.is_err()).count(), 3);
    let (remote_etag, manifest) = cloud.read_manifest().await?;
    assert_eq!(manifest.entries.len(), 2);
    for (((device, state), result), (name, bytes)) in
        devices.iter().zip(before).zip(results).zip(FILES)
    {
        match result {
            Ok(outcome) => {
                let etag = outcome.etag.as_ref().ok_or("winning ETag missing")?;
                assert_ne!(etag, e1);
                assert_eq!(remote_etag.as_ref(), Some(etag));
                assert_eq!(device.last_etag.as_ref(), Some(etag));
                assert_eq!(device.indexed_etag().await?.as_ref(), Some(etag));
                assert_eq!(manifest.writer_device, device.name);
                assert_manifest_file(&manifest, name, bytes).await?;
            }
            Err(error) => {
                assert!(matches!(error, StorageError::PreconditionFailed));
                assert_eq!(&DeviceState::read(device).await?, state);
                assert_eq!(device.indexed_etag().await?.as_ref(), Some(e1));
                assert_eq!(device.last_etag.as_ref(), Some(e1));
            }
        }
    }
    Ok(())
}

async fn assert_final_convergence(cloud: &Cloud, devices: &mut [Device; 4]) -> TestResult {
    let (final_etag, manifest) = cloud.read_manifest().await?;
    assert!(final_etag.is_some());
    assert_eq!(manifest.entries.len(), 5);
    assert_eq!(manifest.trash, Vec::<TrashEntry>::new());
    let docs = manifest
        .entries
        .iter()
        .find(|entry| entry.key_tuple() == ("", "docs"))
        .ok_or("docs directory missing")?;
    assert!(docs.is_dir);
    for (name, bytes) in FILES {
        assert_manifest_file(&manifest, name, bytes).await?;
    }
    for device in devices.iter_mut() {
        let outcome = device.sync(cloud).await?;
        assert_eq!(outcome.plan.uploads, Vec::<UploadOp>::new());
        assert_eq!(outcome.plan.remote_trash_moves, Vec::<TrashOp>::new());
        assert_eq!(outcome.plan.conflicts, Vec::<ConflictOp>::new());
        assert_eq!(outcome.etag, final_etag);
        assert_eq!(device.last_etag, final_etag);
        assert_eq!(device.indexed_etag().await?, final_etag);
        assert_eq!(cloud.read_manifest().await?.0, final_etag);
        assert_eq!(device.local.len(), 5);
        assert_eq!(device.base.len(), 5);
        assert_eq!(
            device.local.get(&EntryKey::new("", "docs")),
            Some(&LocalItem::Directory)
        );
        for (name, bytes) in FILES {
            assert_local_file(device, name, bytes);
        }
        assert_eq!(device.base, device.local_snapshots().await?);
    }
    for device in &devices[1..] {
        assert_eq!(device.local, devices[0].local);
        assert_eq!(device.base, devices[0].base);
    }
    Ok(())
}

async fn assert_prepared_upload(
    prepared: &PreparedSync,
    etag: &ETag,
    name: &str,
    bytes: &[u8],
) -> TestResult {
    assert_eq!(prepared.read_etag.as_ref(), Some(etag));
    assert!(prepared.manifest.is_some());
    assert_eq!(
        prepared.plan,
        SyncPlan {
            uploads: vec![UploadOp {
                entry: file(name, bytes).await?,
            }],
            ..SyncPlan::default()
        }
    );
    Ok(())
}

async fn file(name: &str, bytes: &[u8]) -> TestResult<NodeSnapshot> {
    Ok(NodeSnapshot {
        parent_dir: "docs".to_owned(),
        name: name.to_owned(),
        is_dir: false,
        content_hash: Some(hash(bytes).await?),
        size: u64::try_from(bytes.len())?,
        mtime_ns: 0,
    })
}

async fn assert_manifest_file(manifest: &VaultManifest, name: &str, bytes: &[u8]) -> TestResult {
    let entry = manifest
        .entries
        .iter()
        .find(|entry| entry.key_tuple() == ("docs", name))
        .ok_or("manifest file missing")?;
    assert!(!entry.is_dir);
    assert_eq!(entry.blob_hash, Some(hash(bytes).await?));
    assert_eq!(entry.size, u64::try_from(bytes.len())?);
    Ok(())
}

fn assert_local_file(device: &Device, name: &str, bytes: &[u8]) {
    assert_eq!(
        device.local.get(&EntryKey::new("docs", name)),
        Some(&LocalItem::File(bytes.to_vec()))
    );
}

#[derive(Debug, PartialEq, Eq)]
struct DeviceState {
    local: BTreeMap<EntryKey, LocalItem>,
    base: Vec<NodeSnapshot>,
    entries: Vec<EntryRecord>,
    indexed_etag: Option<ETag>,
    last_etag: Option<ETag>,
}

impl DeviceState {
    async fn read(device: &Device) -> TestResult<Self> {
        Ok(Self {
            local: device.local.clone(),
            base: device.base.clone(),
            entries: indexed_entries(device).await?,
            indexed_etag: device.indexed_etag().await?,
            last_etag: device.last_etag.clone(),
        })
    }
}

async fn indexed_entries(device: &Device) -> TestResult<Vec<EntryRecord>> {
    let index = Arc::clone(&device.index);
    let vault = device.vault_id.clone();
    // Read parents from SQLite so unexpected entries outside the local tree are included.
    let parents: Vec<String> = tokio::task::spawn_blocking(move || {
        index.with_connection(|conn| {
            let mut statement = conn
                .prepare("SELECT DISTINCT parent_dir FROM entries WHERE vault_id = ?1 ORDER BY parent_dir")
                .map_err(|error| IndexError::Backend(error.to_string()))?;
            let parents = statement
                .query_map([vault], |row| row.get(0))
                .map_err(|error| IndexError::Backend(error.to_string()))?;
            parents
                .collect::<Result<Vec<String>, _>>()
                .map_err(|error| IndexError::Backend(error.to_string()))
        })
    })
    .await??;
    let mut entries = Vec::new();
    for parent in parents {
        entries.extend(device.indexed_dir(&parent).await?);
    }
    entries.sort_by(|left, right| {
        (&left.parent_dir, &left.name).cmp(&(&right.parent_dir, &right.name))
    });
    Ok(entries)
}
