//! Two-device upload, download, conflict preservation, and deletion scenario.

mod support;

use meari_core::model::{
    EntryKey, ManifestEntry, NodeSnapshot, SyncStatus, TrashEntry, blob_object_key,
};
use meari_core::policy::{ConflictOp, DownloadOp, SyncPlan, TrashOp, UploadOp};
use meari_core::storage::{ETag, ObjectStore};
use support::{Cloud, Device, LocalItem, TestResult, hash};

const VAULT: &str = "papers";
const COPY_NAME: &str = "plan (linux-laptop).md";

#[tokio::test]
async fn two_devices_preserve_conflicts_and_propagate_deletion() -> TestResult {
    let cloud = Cloud::new(VAULT)?;
    let mut a = Device::new(VAULT, "win-desktop").await?;
    let mut b = Device::new(VAULT, "linux-laptop").await?;

    let e1 = first_upload(&cloud, &mut a).await?;
    first_download(&cloud, &a, &mut b, &e1).await?;
    concurrent_edits(&cloud, &mut a, &mut b, &e1).await?;
    propagate_deletion(&cloud, &mut a, &mut b).await?;
    Ok(())
}

async fn first_upload(cloud: &Cloud, a: &mut Device) -> TestResult<ETag> {
    a.create_dir("", "docs")?;
    a.write_file("", "notes.txt", b"hello")?;
    a.write_file("docs", "plan.md", b"v1")?;
    let outcome = a.sync(cloud).await?;
    let docs = NodeSnapshot {
        parent_dir: String::new(),
        name: "docs".to_owned(),
        is_dir: true,
        content_hash: None,
        size: 0,
        mtime_ns: 0,
    };
    let notes = file("", "notes.txt", b"hello").await?;
    let plan = file("docs", "plan.md", b"v1").await?;
    assert_eq!(
        outcome.plan,
        SyncPlan {
            uploads: vec![
                UploadOp { entry: docs },
                UploadOp { entry: notes },
                UploadOp { entry: plan }
            ],
            ..SyncPlan::default()
        }
    );
    let e1 = outcome
        .etag
        .ok_or("first upload did not commit a manifest")?;
    assert_blob(cloud, b"hello").await?;
    assert_blob(cloud, b"v1").await?;

    let (etag, manifest) = cloud.read_manifest().await?;
    assert_eq!(etag, Some(e1.clone()));
    let keys: Vec<_> = manifest
        .entries
        .iter()
        .map(ManifestEntry::key_tuple)
        .collect();
    assert_eq!(keys, [("", "docs"), ("", "notes.txt"), ("docs", "plan.md")]);
    assert!(manifest.entries.first().ok_or("docs entry missing")?.is_dir);
    assert_eq!(
        manifest
            .entries
            .get(1)
            .ok_or("notes entry missing")?
            .blob_hash,
        Some(hash(b"hello").await?)
    );
    assert_eq!(
        manifest
            .entries
            .get(2)
            .ok_or("plan entry missing")?
            .blob_hash,
        Some(hash(b"v1").await?)
    );
    assert_eq!(manifest.trash, Vec::<TrashEntry>::new());
    assert_eq!(manifest.writer_device, "win-desktop");

    let root = a.indexed_dir("").await?;
    let names: Vec<_> = root
        .iter()
        .map(|entry| (entry.name.as_str(), entry.is_dir))
        .collect();
    assert_eq!(names, [("docs", true), ("notes.txt", false)]);
    assert!(
        root.iter()
            .all(|entry| entry.status == SyncStatus::Synced && entry.base_hash == entry.local_hash)
    );
    assert_eq!(a.indexed_etag().await?, Some(e1.clone()));
    assert_eq!(a.last_etag, Some(e1.clone()));
    Ok(e1)
}

async fn first_download(cloud: &Cloud, a: &Device, b: &mut Device, e1: &ETag) -> TestResult {
    let outcome = b.sync(cloud).await?;
    let expected = SyncPlan {
        downloads: vec![
            DownloadOp {
                entry: a.base.first().ok_or("docs snapshot missing")?.clone(),
            },
            DownloadOp {
                entry: file("", "notes.txt", b"hello").await?,
            },
            DownloadOp {
                entry: file("docs", "plan.md", b"v1").await?,
            },
        ],
        ..SyncPlan::default()
    };
    assert_eq!(outcome.plan, expected);
    assert_eq!(outcome.etag.as_ref(), Some(e1));
    assert_eq!(cloud.read_manifest().await?.0.as_ref(), Some(e1));
    assert_eq!(b.local, a.local);
    let entry = b
        .indexed_entry("docs", "plan.md")
        .await?
        .ok_or("downloaded index entry missing")?;
    assert_eq!(entry.base_hash, Some(hash(b"v1").await?));
    assert_eq!(entry.local_hash, entry.base_hash);
    assert_eq!(entry.status, SyncStatus::Synced);
    assert_eq!(b.indexed_etag().await?.as_ref(), Some(e1));
    assert_eq!(b.last_etag.as_ref(), Some(e1));
    Ok(())
}

async fn concurrent_edits(cloud: &Cloud, a: &mut Device, b: &mut Device, e1: &ETag) -> TestResult {
    a.write_file("docs", "plan.md", b"from A")?;
    b.write_file("docs", "plan.md", b"from B")?;
    let a_entry = file("docs", "plan.md", b"from A").await?;
    let b_entry = file("docs", "plan.md", b"from B").await?;
    let a_outcome = a.sync(cloud).await?;
    assert_eq!(
        a_outcome.plan,
        SyncPlan {
            uploads: vec![UploadOp {
                entry: a_entry.clone()
            }],
            ..SyncPlan::default()
        }
    );
    let e2 = a_outcome.etag.ok_or("A edit did not commit")?;
    assert_ne!(&e2, e1);
    let b_outcome = b.sync(cloud).await?;
    assert_eq!(
        b_outcome.plan,
        SyncPlan {
            conflicts: vec![ConflictOp {
                local_entry: b_entry,
                remote_entry: a_entry,
                conflict_copy_name: COPY_NAME.to_owned(),
            }],
            ..SyncPlan::default()
        }
    );
    let e3 = b_outcome.etag.ok_or("conflict copy did not commit")?;
    assert_ne!(e3, e2);
    let (etag, manifest) = cloud.read_manifest().await?;
    assert_eq!(etag, Some(e3.clone()));
    assert_eq!(manifest.entries.len(), 4);
    let original = manifest
        .entries
        .iter()
        .find(|entry| entry.key_tuple() == ("docs", "plan.md"))
        .ok_or("original manifest entry missing")?;
    let copy = manifest
        .entries
        .iter()
        .find(|entry| entry.key_tuple() == ("docs", COPY_NAME))
        .ok_or("conflict manifest entry missing")?;
    assert_eq!(original.blob_hash, Some(hash(b"from A").await?));
    assert_eq!(copy.blob_hash, Some(hash(b"from B").await?));
    assert_blob(cloud, b"from A").await?;
    assert_blob(cloud, b"from B").await?;
    assert_eq!(
        b.local.get(&EntryKey::new("docs", "plan.md")),
        Some(&LocalItem::File(b"from A".to_vec()))
    );
    assert_eq!(
        b.local.get(&EntryKey::new("docs", COPY_NAME)),
        Some(&LocalItem::File(b"from B".to_vec()))
    );

    let outcome = a.sync(cloud).await?;
    assert_eq!(
        outcome.plan,
        SyncPlan {
            downloads: vec![DownloadOp {
                entry: file("docs", COPY_NAME, b"from B").await?
            }],
            ..SyncPlan::default()
        }
    );
    assert_eq!(outcome.etag, Some(e3.clone()));
    assert_eq!(cloud.read_manifest().await?.0, Some(e3.clone()));
    assert_eq!(a.local, b.local);
    assert_eq!(a.base, b.base);
    assert_eq!(a.indexed_etag().await?, Some(e3.clone()));
    assert_eq!(b.indexed_etag().await?, Some(e3));
    Ok(())
}

async fn propagate_deletion(cloud: &Cloud, a: &mut Device, b: &mut Device) -> TestResult {
    a.delete_file("", "notes.txt")?;
    let outcome = a.sync(cloud).await?;
    assert_eq!(
        outcome.plan,
        SyncPlan {
            remote_trash_moves: vec![TrashOp {
                entry: file("", "notes.txt", b"hello").await?
            }],
            ..SyncPlan::default()
        }
    );
    let etag = outcome.etag.ok_or("deletion did not commit")?;
    let (remote_etag, manifest) = cloud.read_manifest().await?;
    assert_eq!(remote_etag, Some(etag.clone()));
    assert_eq!(manifest.entries.len(), 3);
    assert!(
        !manifest
            .entries
            .iter()
            .any(|entry| entry.key_tuple() == ("", "notes.txt"))
    );
    assert_eq!(manifest.trash.len(), 1);
    let trash = manifest.trash.first().ok_or("trash entry missing")?;
    assert_eq!(trash.original_parent, "");
    assert_eq!(trash.original_name, "notes.txt");
    assert_eq!(trash.blob_hash, hash(b"hello").await?);
    assert_eq!(trash.size, 5);
    assert!(trash.deleted_at_ms > 0);
    assert_eq!(trash.deleted_at_ms, manifest.updated_at_ms);
    assert_eq!(a.indexed_entry("", "notes.txt").await?, None);

    let outcome = b.sync(cloud).await?;
    assert_eq!(
        outcome.plan,
        SyncPlan {
            local_deletes: vec![EntryKey::new("", "notes.txt")],
            ..SyncPlan::default()
        }
    );
    assert_eq!(outcome.etag, Some(etag.clone()));
    assert!(!b.local.contains_key(&EntryKey::new("", "notes.txt")));
    assert_eq!(b.indexed_entry("", "notes.txt").await?, None);
    assert_eq!(a.local, b.local);
    assert_eq!(a.base, b.base);
    assert_eq!(a.indexed_etag().await?, Some(etag.clone()));
    assert_eq!(b.indexed_etag().await?, Some(etag.clone()));
    assert_eq!(cloud.read_manifest().await?.0, Some(etag));
    assert_blob(cloud, b"hello").await?;
    Ok(())
}

async fn file(parent: &str, name: &str, bytes: &[u8]) -> TestResult<NodeSnapshot> {
    Ok(NodeSnapshot {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        content_hash: Some(hash(bytes).await?),
        size: u64::try_from(bytes.len())?,
        mtime_ns: 0,
    })
}

async fn assert_blob(cloud: &Cloud, bytes: &[u8]) -> TestResult {
    let hash = hash(bytes).await?;
    let meta = cloud
        .store
        .head(&blob_object_key(&hash))
        .await?
        .ok_or("blob missing at canonical key")?;
    assert_eq!(meta.size, u64::try_from(bytes.len())?);
    assert_eq!(cloud.read_blob(&hash).await?, bytes);
    Ok(())
}
