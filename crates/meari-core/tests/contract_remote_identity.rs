//! Contract tests for `RemoteIdentity` normalization
//! (docs/modules/daemon/interface.md §2, docs/plans/M2.md U6).

use meari_core::index::RemoteIdentity;

#[test]
fn equivalent_endpoint_spellings_normalize_to_one_value() {
    let canonical = RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-test");
    for spelling in [
        "https://account.r2.cloudflarestorage.com/",
        "HTTPS://Account.R2.CloudflareStorage.com",
        "  https://account.r2.cloudflarestorage.com//  ",
    ] {
        let identity = RemoteIdentity::new(spelling, " meari-test ");
        assert_eq!(identity, canonical, "{spelling:?}");
        assert_eq!(
            identity.endpoint(),
            "https://account.r2.cloudflarestorage.com"
        );
        assert_eq!(identity.bucket(), "meari-test");
    }
}

#[test]
fn ports_and_paths_survive_normalization() {
    let local = RemoteIdentity::new("HTTP://LocalHost:9000/", "bucket");
    assert_eq!(local.endpoint(), "http://localhost:9000");

    // Only the scheme and host are case-insensitive; a path keeps its case.
    let with_path = RemoteIdentity::new("https://Gateway.Example/S3/", "bucket");
    assert_eq!(with_path.endpoint(), "https://gateway.example/S3");
}

#[test]
fn different_buckets_or_hosts_stay_different() {
    let base = RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-test");
    assert_ne!(
        base,
        RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-prod")
    );
    assert_ne!(
        base,
        RemoteIdentity::new("https://other.r2.cloudflarestorage.com", "meari-test")
    );
    // Bucket names are compared exactly.
    assert_ne!(
        base,
        RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "Meari-Test")
    );
}
