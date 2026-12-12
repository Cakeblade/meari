//! Contract tests for parsing remote object keys back
//! (docs/modules/storage/interface.md §2 invariant 2, docs/plans/M5.md X2).
//! GC deletes only blobs whose keys parse back exactly, so anything unusual must be `None`.
//! Written by the lead before the implementation; workers must not edit this file.

use meari_core::model::{
    TaggedHash, VAULT_INDEX_KEY, blob_object_key, hash_algo, manifest_object_key,
    parse_blob_object_key, parse_manifest_object_key,
};

fn digest(seed: u8) -> Vec<u8> {
    (0..32).map(|index| seed.wrapping_add(index)).collect()
}

#[test]
fn canonical_blob_keys_round_trip() {
    for algo in [hash_algo::BLAKE3, hash_algo::SHA256] {
        for seed in [0x00, 0x0f, 0xa5, 0xff] {
            let hash = TaggedHash::new(algo, digest(seed));
            let key = blob_object_key(&hash);
            assert_eq!(parse_blob_object_key(&key), Some(hash), "{key}");
        }
    }
}

#[test]
fn non_canonical_blob_keys_are_refused() {
    let hash = TaggedHash::new(hash_algo::BLAKE3, digest(0xa5));
    let key = blob_object_key(&hash);
    let hex = hash.hex_digest();
    let short = hex.get(..62).expect("64 hex digits");
    let prefix = hex.get(..2).expect("64 hex digits");
    let wrong_prefix = if prefix == "00" { "01" } else { "00" };
    let bad = [
        String::new(),
        "blobs".to_owned(),
        format!("blobs/1/{prefix}"),
        format!("blobs/1/{prefix}/"),
        format!("{key}/"),
        format!("{key}/extra"),
        format!("/{key}"),
        format!("blob/1/{prefix}/{hex}"),
        format!("blobs/01/{prefix}/{hex}"), // the tag is written without leading zeros
        format!("blobs/+1/{prefix}/{hex}"),
        format!("blobs/9/{prefix}/{hex}"), // unknown algorithm
        format!("blobs/0/{prefix}/{hex}"),
        format!("blobs/256/{prefix}/{hex}"),
        format!("blobs//{prefix}/{hex}"),
        format!("blobs/1/{wrong_prefix}/{hex}"), // the shard must be the first two digits
        format!("blobs/1/{prefix}/{short}"),     // 31 bytes, not 32
        format!("blobs/1/{prefix}/{hex}00"),     // 33 bytes
        format!("blobs/1/{prefix}/{}", hex.to_uppercase()),
        format!("blobs/1/{}/{}", prefix.to_uppercase(), hex.to_uppercase()),
        format!(
            "blobs/1/{prefix}/{}g",
            hex.get(..63).expect("64 hex digits")
        ),
        format!("blobs/1/{prefix}/{hex} "),
        format!("vaults/1/{prefix}/{hex}"),
    ];
    for key in bad {
        assert_eq!(parse_blob_object_key(&key), None, "{key:?}");
    }
}

#[test]
fn canonical_manifest_keys_round_trip() {
    let longest = "z".repeat(64);
    for vault_id in ["a", "papers", "my-vault_2", "0", longest.as_str()] {
        let key = manifest_object_key(vault_id);
        assert_eq!(parse_manifest_object_key(&key), Some(vault_id), "{key}");
    }
}

#[test]
fn other_vault_keys_are_not_manifests() {
    let long = "z".repeat(65);
    let bad = [
        String::new(),
        VAULT_INDEX_KEY.to_owned(),
        "vaults".to_owned(),
        "vaults/".to_owned(),
        "vaults/a".to_owned(),
        "vaults/a/".to_owned(),
        "vaults//manifest".to_owned(),
        "vaults/a/manifest/".to_owned(),
        "vaults/a/manifest/extra".to_owned(),
        "vaults/a/manifest2".to_owned(),
        "vaults/a/Manifest".to_owned(),
        "vaults/A/manifest".to_owned(), // ids are lowercase
        "vaults/a b/manifest".to_owned(),
        "vaults/a.b/manifest".to_owned(),
        format!("vaults/{long}/manifest"),
        "vault/a/manifest".to_owned(),
        "/vaults/a/manifest".to_owned(),
        "blobs/a/manifest".to_owned(),
    ];
    for key in bad {
        assert_eq!(parse_manifest_object_key(&key), None, "{key:?}");
    }
}
