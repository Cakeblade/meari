//! Contract tests for `Blake3Hasher` (docs/modules/daemon/interface.md §3).

use std::pin::Pin;
use std::task::{Context, Poll};

use meari_core::daemon::ContentHasher;
use meari_core::model::hash_algo;
use meari_engine::hasher::Blake3Hasher;
use tokio::io::{AsyncRead, ReadBuf};

/// BLAKE3 digests published with the reference implementation.
const EMPTY_DIGEST: &str = "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262";
const ABC_DIGEST: &str = "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85";

/// Hands out at most `step` bytes per read, like a slow disk or socket.
struct Trickle<'a> {
    data: &'a [u8],
    step: usize,
}

impl AsyncRead for Trickle<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let data = self.data;
        let count = self.step.min(buf.remaining()).min(data.len());
        let (head, tail) = data.split_at(count);
        buf.put_slice(head);
        self.data = tail;
        Poll::Ready(Ok(()))
    }
}

/// The byte pattern of the official BLAKE3 test vectors: byte `i` is `i % 251`.
fn pattern(len: usize) -> Vec<u8> {
    (0..=250u8).cycle().take(len).collect()
}

#[tokio::test]
async fn known_inputs_hash_to_published_digests() {
    let hasher = Blake3Hasher::default();
    for (input, digest) in [(&b""[..], EMPTY_DIGEST), (&b"abc"[..], ABC_DIGEST)] {
        let mut reader = input;
        let output = hasher.hash_stream(&mut reader).await.expect("hash");
        assert_eq!(output.hash.algo, hash_algo::BLAKE3, "{input:?}");
        assert_eq!(output.hash.hex_digest(), digest, "{input:?}");
        assert_eq!(
            output.total_bytes,
            u64::try_from(input.len()).expect("len"),
            "{input:?}"
        );
    }
    assert_eq!(hasher.algo_id(), hash_algo::BLAKE3);
}

#[tokio::test]
async fn streaming_in_small_pieces_matches_one_shot_hashing() {
    // Larger than the 4 KiB buffer and not a multiple of it, delivered in odd-sized reads.
    let data = pattern(1024 * 1024 + 123);
    let expected = blake3::hash(&data).to_hex().to_string();
    for (buffer, step) in [(4096, 1000), (4096, 4096), (256 * 1024, 7_777)] {
        let hasher = Blake3Hasher::with_buffer_size(buffer);
        let mut reader = Trickle { data: &data, step };
        let output = hasher.hash_stream(&mut reader).await.expect("hash");
        assert_eq!(
            output.hash.hex_digest(),
            expected,
            "buffer {buffer}, step {step}"
        );
        assert_eq!(
            output.total_bytes,
            u64::try_from(data.len()).expect("len"),
            "buffer {buffer}, step {step}"
        );
    }
}

#[tokio::test]
async fn tiny_buffer_requests_are_raised_to_the_floor() {
    // A zero-byte buffer would never make progress; the hasher keeps a usable minimum.
    let data = pattern(10_000);
    let hasher = Blake3Hasher::with_buffer_size(0);
    let mut reader = &data[..];
    let output = hasher.hash_stream(&mut reader).await.expect("hash");
    assert_eq!(
        output.hash.hex_digest(),
        blake3::hash(&data).to_hex().to_string()
    );
}
