//! Fixed-buffer streaming BLAKE3 implementation of [`ContentHasher`].

use async_trait::async_trait;
use meari_core::daemon::{ContentHasher, HashOutput};
use meari_core::model::{TaggedHash, hash_algo};
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// Default streaming read buffer size (256 KiB) to enforce bounded memory usage.
pub const DEFAULT_HASH_BUFFER_BYTES: usize = 256 * 1024;

/// Streaming BLAKE3 [`ContentHasher`].
#[derive(Clone, Copy, Debug)]
pub struct Blake3Hasher {
    buffer_size: usize,
}

impl Default for Blake3Hasher {
    fn default() -> Self {
        Self {
            buffer_size: DEFAULT_HASH_BUFFER_BYTES,
        }
    }
}

impl Blake3Hasher {
    /// Creates a hasher with the given read buffer size, clamped to at least 4 KiB.
    pub fn with_buffer_size(buffer_size: usize) -> Self {
        Self {
            buffer_size: buffer_size.max(4 * 1024),
        }
    }
}

#[async_trait]
impl ContentHasher for Blake3Hasher {
    fn algo_id(&self) -> u8 {
        hash_algo::BLAKE3
    }

    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> std::io::Result<HashOutput> {
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; self.buffer_size];
        let mut total_bytes: u64 = 0;

        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            let chunk = buf.get(..n).ok_or_else(|| {
                std::io::Error::other("reader reported more bytes than requested")
            })?;
            hasher.update(chunk);
            let read_bytes = u64::try_from(n).map_err(std::io::Error::other)?;
            total_bytes = total_bytes.saturating_add(read_bytes);
        }

        let digest = hasher.finalize().as_bytes().to_vec();
        Ok(HashOutput {
            hash: TaggedHash::new(self.algo_id(), digest),
            total_bytes,
        })
    }
}
