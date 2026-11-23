//! Self-describing 7-byte envelope [`ManifestCodec`] implementation.

use meari_core::model::VaultManifest;
use meari_core::storage::{CodecError, CompressorId, ManifestCodec, SerializerId};

/// Default [`ManifestCodec`] configured with a target serializer and compressor.
///
/// Decoding always inspects the 7-byte envelope header (`"MARI" + ver + codec + comp`)
/// so historical format combinations remain readable after switching defaults.
#[derive(Clone, Copy, Debug)]
pub struct EnvelopeManifestCodec {
    pub serializer: SerializerId,
    pub compressor: CompressorId,
}

impl Default for EnvelopeManifestCodec {
    fn default() -> Self {
        Self {
            serializer: SerializerId::Postcard,
            compressor: CompressorId::Zstd,
        }
    }
}

impl ManifestCodec for EnvelopeManifestCodec {
    fn encode(&self, _manifest: &VaultManifest) -> Result<Vec<u8>, CodecError> {
        todo!("M1: implement 7-byte envelope encoding with sorted entries")
    }

    fn decode(&self, _raw_bytes: &[u8]) -> Result<VaultManifest, CodecError> {
        todo!("M1: implement 7-byte envelope inspection and decoding")
    }
}
