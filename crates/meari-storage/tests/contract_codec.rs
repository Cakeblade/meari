//! Contract tests for `EnvelopeManifestCodec`
//! (docs/modules/storage/interface.md §3, docs/plans/M1.md D7).

use meari_core::model::{ManifestEntry, TaggedHash, TrashEntry, VaultManifest};
use meari_core::storage::{
    CodecError, CompressorId, MANIFEST_MAGIC, MANIFEST_SCHEMA_V1, MAX_MANIFEST_BYTES,
    ManifestCodec, SerializerId,
};
use meari_storage::codec::EnvelopeManifestCodec;

/// Serializer/compressor combinations implemented in M1 (D7).
const SUPPORTED: [(SerializerId, CompressorId); 4] = [
    (SerializerId::Postcard, CompressorId::None),
    (SerializerId::Postcard, CompressorId::Zstd),
    (SerializerId::Json, CompressorId::None),
    (SerializerId::Json, CompressorId::Zstd),
];

fn codec(serializer: SerializerId, compressor: CompressorId) -> EnvelopeManifestCodec {
    EnvelopeManifestCodec {
        serializer,
        compressor,
    }
}

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(1, vec![byte; 32])
}

fn entry(parent_dir: &str, name: &str, blob: Option<u8>) -> ManifestEntry {
    ManifestEntry {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: blob.is_none(),
        blob_hash: blob.map(hash),
        size: blob.map_or(0, |byte| 1_000 + u64::from(byte)),
        mtime_ns: 1_700_000_000_000_000_000,
    }
}

/// A manifest whose entries are already in `(parent_dir, name)` order, with a folder,
/// a non-ASCII name, and trash.
fn sample_manifest() -> VaultManifest {
    VaultManifest {
        updated_at_ms: 1_700_000_000_000,
        writer_device: "win-desktop".to_owned(),
        entries: vec![
            entry("", "2026", None),
            entry("", "readme.md", Some(1)),
            // Byte order: ASCII "figures" sorts before the UTF-8 bytes of a Hangul name.
            entry("2026", "figures", None),
            entry("2026", "논문초안.docx", Some(2)),
        ],
        trash: vec![
            TrashEntry {
                original_parent: "2026".to_owned(),
                original_name: "old.pdf".to_owned(),
                blob_hash: hash(3),
                size: 2_048,
                deleted_at_ms: 1_699_000_000_000,
            },
            TrashEntry {
                original_parent: String::new(),
                original_name: "draft.txt".to_owned(),
                blob_hash: hash(4),
                size: 12,
                deleted_at_ms: 1_699_500_000_000,
            },
        ],
    }
}

fn header(serializer: SerializerId, compressor: CompressorId) -> Vec<u8> {
    let mut bytes = MANIFEST_MAGIC.to_vec();
    bytes.extend([MANIFEST_SCHEMA_V1, serializer as u8, compressor as u8]);
    bytes
}

#[test]
fn every_supported_format_round_trips() {
    let manifest = sample_manifest();
    for (serializer, compressor) in SUPPORTED {
        let codec = codec(serializer, compressor);
        let bytes = codec.encode(&manifest).expect("encode");
        assert_eq!(
            bytes[..7],
            header(serializer, compressor)[..],
            "{serializer:?}/{compressor:?}: 7-byte envelope header"
        );
        assert_eq!(
            codec.decode(&bytes).expect("decode"),
            manifest,
            "{serializer:?}/{compressor:?}"
        );
    }
}

#[test]
fn decoder_reads_every_supported_format() {
    // The decoder follows the header, not its own configuration, so formats can change
    // without breaking readers.
    let manifest = sample_manifest();
    let reader = EnvelopeManifestCodec::default();
    for (serializer, compressor) in SUPPORTED {
        let bytes = codec(serializer, compressor)
            .encode(&manifest)
            .expect("encode");
        assert_eq!(
            reader.decode(&bytes).expect("decode"),
            manifest,
            "{serializer:?}/{compressor:?}"
        );
    }
}

#[test]
fn entries_are_sorted_at_the_codec_boundary() {
    let mut unsorted = sample_manifest();
    unsorted.entries.reverse();
    let codec = EnvelopeManifestCodec::default();

    let round_tripped = codec
        .decode(&codec.encode(&unsorted).expect("encode"))
        .expect("decode");
    assert_eq!(round_tripped, sample_manifest(), "encode sorts entries");

    // A payload written unsorted by another writer is sorted on decode as well.
    let mut raw = header(SerializerId::Json, CompressorId::None);
    raw.extend(serde_json::to_vec(&unsorted).expect("json"));
    assert_eq!(
        codec.decode(&raw).expect("decode"),
        sample_manifest(),
        "decode sorts entries"
    );
}

#[test]
fn malformed_headers_are_rejected() {
    let codec = EnvelopeManifestCodec::default();
    let valid = codec.encode(&sample_manifest()).expect("encode");
    let with_byte = |index: usize, value: u8| {
        let mut bytes = valid.clone();
        bytes[index] = value;
        bytes
    };

    assert!(matches!(
        codec.decode(&[]),
        Err(CodecError::TruncatedHeader)
    ));
    assert!(matches!(
        codec.decode(&valid[..6]),
        Err(CodecError::TruncatedHeader)
    ));
    assert!(matches!(
        codec.decode(&with_byte(0, b'X')),
        Err(CodecError::InvalidMagic)
    ));
    assert!(matches!(
        codec.decode(&with_byte(4, 2)),
        Err(CodecError::UnsupportedSchemaVersion(2))
    ));
    assert!(matches!(
        codec.decode(&with_byte(5, 9)),
        Err(CodecError::UnsupportedSerializer(9))
    ));
    assert!(matches!(
        codec.decode(&with_byte(6, 9)),
        Err(CodecError::UnsupportedCompressor(9))
    ));
}

#[test]
fn unimplemented_formats_are_reported_not_guessed() {
    // MsgPack (2) and LZ4 (2) have header IDs but no implementation in M1 (D7).
    let manifest = sample_manifest();
    assert!(matches!(
        codec(SerializerId::MsgPack, CompressorId::Zstd).encode(&manifest),
        Err(CodecError::UnsupportedSerializer(2))
    ));
    assert!(matches!(
        codec(SerializerId::Postcard, CompressorId::Lz4).encode(&manifest),
        Err(CodecError::UnsupportedCompressor(2))
    ));

    let reader = EnvelopeManifestCodec::default();
    let mut msgpack = header(SerializerId::MsgPack, CompressorId::None);
    msgpack.extend(b"payload");
    assert!(matches!(
        reader.decode(&msgpack),
        Err(CodecError::UnsupportedSerializer(2))
    ));
    let mut lz4 = header(SerializerId::Postcard, CompressorId::Lz4);
    lz4.extend(b"payload");
    assert!(matches!(
        reader.decode(&lz4),
        Err(CodecError::UnsupportedCompressor(2))
    ));
}

fn is_duplicate(
    result: &Result<impl std::fmt::Debug, CodecError>,
    parent: &str,
    key: &str,
) -> bool {
    matches!(
        result,
        Err(CodecError::DuplicateEntry { parent_dir, name }) if parent_dir == parent && name == key
    )
}

#[test]
fn duplicate_entry_keys_are_rejected_on_encode() {
    // The same key as a folder and as a file: a reader would have to pick one silently.
    let mut manifest = sample_manifest();
    manifest.entries.push(entry("2026", "figures", Some(9)));
    for (serializer, compressor) in SUPPORTED {
        let result = codec(serializer, compressor).encode(&manifest);
        assert!(
            is_duplicate(&result, "2026", "figures"),
            "{serializer:?}/{compressor:?}: {result:?}"
        );
    }
}

#[test]
fn duplicate_entry_keys_are_rejected_on_decode() {
    // Another writer may have produced duplicates. They are not adjacent in the payload,
    // so the check has to run on the sorted entries.
    let mut manifest = sample_manifest();
    manifest
        .entries
        .insert(0, entry("2026", "논문초안.docx", Some(7)));
    let reader = EnvelopeManifestCodec::default();

    let mut json = header(SerializerId::Json, CompressorId::None);
    json.extend(serde_json::to_vec(&manifest).expect("json"));
    let result = reader.decode(&json);
    assert!(
        is_duplicate(&result, "2026", "논문초안.docx"),
        "json: {result:?}"
    );

    let mut postcard = header(SerializerId::Postcard, CompressorId::None);
    postcard.extend(postcard::to_allocvec(&manifest).expect("postcard"));
    let result = reader.decode(&postcard);
    assert!(
        is_duplicate(&result, "2026", "논문초안.docx"),
        "postcard: {result:?}"
    );
}

#[test]
fn keys_differing_by_case_or_parent_are_distinct() {
    // Keys compare byte for byte: Linux allows `README.md` next to `readme.md`, and the same
    // name in two folders is two entries. Trash may hold one path deleted more than once.
    let mut manifest = sample_manifest();
    manifest.entries.push(entry("", "README.md", Some(5)));
    manifest.entries.push(entry("2026", "readme.md", Some(6)));
    let deleted_twice = manifest.trash.first().cloned().expect("trash entry");
    manifest.trash.push(TrashEntry {
        deleted_at_ms: deleted_twice.deleted_at_ms + 1,
        ..deleted_twice
    });
    manifest.sort_entries();

    let codec = EnvelopeManifestCodec::default();
    let bytes = codec.encode(&manifest).expect("encode");
    assert_eq!(codec.decode(&bytes).expect("decode"), manifest);
}

fn is_too_large<T>(result: &Result<T, CodecError>) -> bool {
    matches!(result, Err(CodecError::ManifestTooLarge { limit }) if *limit == MAX_MANIFEST_BYTES)
}

/// An envelope whose payload is the sample manifest as JSON, padded with trailing whitespace
/// (still valid JSON) to exactly `payload_len` bytes.
fn padded_json(
    payload_len: usize,
    compressor: CompressorId,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut payload = serde_json::to_vec(&sample_manifest())?;
    if payload.len() > payload_len {
        return Err("sample manifest is longer than the padding".into());
    }
    payload.resize(payload_len, b' ');
    let mut raw = header(SerializerId::Json, compressor);
    match compressor {
        CompressorId::Zstd => raw.extend(zstd::encode_all(payload.as_slice(), 3)?),
        CompressorId::None => raw.extend(payload),
        CompressorId::Lz4 => return Err("LZ4 is not implemented".into()),
    }
    Ok(raw)
}

#[test]
fn decompressed_size_is_capped() {
    let limit = usize::try_from(MAX_MANIFEST_BYTES).expect("limit fits in usize");
    let codec = EnvelopeManifestCodec::default();
    for compressor in [CompressorId::Zstd, CompressorId::None] {
        // Exactly at the limit: still a valid manifest.
        let at_limit = padded_json(limit, compressor).expect("payload");
        assert_eq!(
            codec.decode(&at_limit).expect("decode at the limit"),
            sample_manifest(),
            "{compressor:?}"
        );
        // One byte over. With zstd this is a compression bomb: a few kilobytes that would
        // inflate past the limit; decoding stops instead of allocating it all.
        let over_limit = padded_json(limit + 1, compressor).expect("payload");
        let result = codec.decode(&over_limit);
        assert!(
            is_too_large(&result),
            "{compressor:?}: {:?}",
            result.as_ref().map(|manifest| manifest.entries.len())
        );
    }
}

#[test]
fn encode_refuses_a_manifest_readers_would_reject() {
    // Compresses to almost nothing but would inflate past the limit when decoded, so the
    // serialized size is what counts, not the compressed size.
    let mut manifest = sample_manifest();
    manifest.writer_device = "a".repeat(usize::try_from(MAX_MANIFEST_BYTES).expect("limit"));
    for (serializer, compressor) in SUPPORTED {
        let result = codec(serializer, compressor).encode(&manifest);
        assert!(
            is_too_large(&result),
            "{serializer:?}/{compressor:?}: {:?}",
            result.as_ref().map(Vec::len)
        );
    }
}

#[test]
fn corrupted_payload_is_an_error_not_a_panic() {
    let codec = EnvelopeManifestCodec::default();
    let valid = codec.encode(&sample_manifest()).expect("encode");
    assert!(
        codec.decode(&valid[..valid.len() / 2]).is_err(),
        "truncated zstd payload"
    );

    for (serializer, compressor) in SUPPORTED {
        let mut raw = header(serializer, compressor);
        raw.extend(b"\xff\x00 not a manifest");
        assert!(
            codec.decode(&raw).is_err(),
            "{serializer:?}/{compressor:?}: garbage payload"
        );
    }
}
