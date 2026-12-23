use hopr_api::types::{crypto::prelude::*, primitive::prelude::KeyIdMapping};

/// The process-wide mapping between libp2p peer ids and packet keys.
///
/// Either direction can fail, so code must not assume a peer id carries its packet key. Today every peer id inlines
/// its Ed25519 packet key; a peer id that hashes its key, or belongs to a separate identity key, will need a lookup
/// here instead.
pub fn peer_id_mapper() -> &'static (dyn KeyIdMapping<PeerId, OffchainPublicKey> + Send + Sync) {
    &Ed25519PeerIdMapper
}

/// Reads the packet key out of an Ed25519 peer id, which inlines the key, and builds the peer id from it.
struct Ed25519PeerIdMapper;

impl KeyIdMapping<PeerId, OffchainPublicKey> for Ed25519PeerIdMapper {
    fn map_key_to_id(&self, key: &OffchainPublicKey) -> Option<PeerId> {
        Some(PeerId::from(key))
    }

    fn map_id_to_public(&self, id: &PeerId) -> Option<OffchainPublicKey> {
        OffchainPublicKey::from_peerid(id).ok()
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    #[test]
    fn maps_a_packet_key_to_its_peer_id_and_back() -> anyhow::Result<()> {
        let key = *OffchainKeypair::random().public();

        let peer = peer_id_mapper().map_key_to_id(&key).context("no peer id for the key")?;
        assert_eq!(Some(key), peer_id_mapper().map_id_to_public(&peer));
        Ok(())
    }

    #[test]
    fn a_peer_id_without_an_inline_key_has_no_packet_key() {
        assert_eq!(None, peer_id_mapper().map_id_to_public(&PeerId::random()));
    }
}
