use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use meari_core::builtin::DefaultPathFilter;
use meari_core::daemon::HashOutput;
use tokio::io::AsyncRead;

use super::*;
use crate::hasher::Blake3Hasher;

#[test]
fn timestamps_preserve_sign_and_saturate_at_signed_limits() {
    assert_eq!(system_time_ns(UNIX_EPOCH), 0);
    assert_eq!(
        system_time_ns(UNIX_EPOCH + Duration::new(2, 100)),
        2_000_000_100
    );
    assert_eq!(
        system_time_ns(UNIX_EPOCH - Duration::new(2, 100)),
        -2_000_000_100
    );

    // Windows SystemTime stores 100 ns ticks, so use representable values near the limits.
    let near_limit = Duration::from_nanos(9_223_372_036_854_775_800);
    assert_eq!(
        system_time_ns(UNIX_EPOCH + near_limit),
        9_223_372_036_854_775_800
    );
    assert_eq!(
        system_time_ns(UNIX_EPOCH - near_limit),
        -9_223_372_036_854_775_800
    );
    let beyond_limit = Duration::from_secs(10_000_000_000);
    assert_eq!(system_time_ns(UNIX_EPOCH + beyond_limit), i64::MAX);
    assert_eq!(system_time_ns(UNIX_EPOCH - beyond_limit), i64::MIN);
}

struct CustomMarkerFilter {
    calls: AtomicUsize,
}

impl PathFilter for CustomMarkerFilter {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision {
        assert_eq!(ctx.vault_id, "custom");
        if ctx.is_dir {
            assert_eq!(ctx.parent_dir, "");
            assert_eq!(ctx.name, "folder");
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                let empty: &[&str] = &[];
                assert_eq!(ctx.marker_files, empty);
                FilterDecision::Allow
            } else {
                assert_eq!(call, 1);
                let mut names = ctx.marker_files.to_vec();
                names.sort_unstable();
                assert_eq!(names, ["Thumbs.db", "custom.marker", "ordinary.txt"]);
                FilterDecision::Ignore(IgnoreReason::UserExcluded)
            }
        } else {
            FilterDecision::Allow
        }
    }
}

#[tokio::test]
async fn directory_filter_receives_all_direct_file_names() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let folder = temp.path().join("folder");
    tokio::fs::create_dir_all(folder.join("nested")).await?;
    for name in [
        "ordinary.txt",
        "custom.marker",
        "Thumbs.db",
        "nested/deep.txt",
    ] {
        tokio::fs::write(folder.join(name), b"content").await?;
    }

    let filter = CustomMarkerFilter {
        calls: AtomicUsize::new(0),
    };
    let result = scan_vault(ScanInput {
        vault_id: "custom",
        root: temp.path(),
        previous: &[],
        filter: &filter,
        hasher: &Blake3Hasher::default(),
    })
    .await?;

    assert_eq!(filter.calls.load(Ordering::SeqCst), 2);
    assert_eq!(result.entries, Vec::<NodeSnapshot>::new());
    assert_eq!(
        result.excluded,
        [ExcludedEntry {
            key: EntryKey::new("", "folder"),
            reason: ExcludeReason::Filtered(IgnoreReason::UserExcluded),
        }]
    );
    Ok(())
}

struct FailingHasher;

#[async_trait]
impl ContentHasher for FailingHasher {
    fn algo_id(&self) -> u8 {
        meari_core::model::hash_algo::BLAKE3
    }

    async fn hash_stream(
        &self,
        _reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> io::Result<HashOutput> {
        Err(io::Error::other("simulated read failure"))
    }
}

#[tokio::test]
async fn stream_failure_retains_the_file_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    tokio::fs::write(temp.path().join("file.txt"), b"content").await?;

    let result = scan_vault(ScanInput {
        vault_id: "test",
        root: temp.path(),
        previous: &[],
        filter: &DefaultPathFilter,
        hasher: &FailingHasher,
    })
    .await?;

    assert_eq!(result.entries.len(), 1);
    assert_eq!(result.entries[0].key(), EntryKey::new("", "file.txt"));
    assert_eq!(result.entries[0].size, 7);
    assert_eq!(result.entries[0].content_hash, None);
    assert!(!result.entries[0].is_dir);
    assert_eq!(result.excluded, Vec::<ExcludedEntry>::new());
    Ok(())
}
