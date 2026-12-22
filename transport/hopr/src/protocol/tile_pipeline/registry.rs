//! Grow-only concurrent registry mapping `(OffchainPublicKey, PeerId)` pairs to compact `u32`
//! indices carried inside 64-byte [`hopr_tile::FragDesc`] descriptors.

use std::collections::HashMap;

use hopr_api::{PeerId, types::crypto::prelude::OffchainPublicKey};
use hopr_protocol_hopr::prelude::peer_id_mapper;
use parking_lot::RwLock;

#[derive(Debug, Clone, Copy)]
struct PeerEntry {
    key: Option<OffchainPublicKey>,
    peer_id: PeerId,
}

#[derive(Debug, Default)]
struct PeerRegistryInner {
    entries: Vec<PeerEntry>,
    by_key: HashMap<OffchainPublicKey, u32, ahash::RandomState>,
    by_peer: HashMap<PeerId, u32, ahash::RandomState>,
}

/// Concurrent grow-only peer index registry for hot tile rings.
///
/// Tile rings carry only a 4-byte `u32` peer index instead of copying 32-byte public keys or
/// heap-allocated `PeerId` bytes per packet. Indices are assigned monotonically and never reused,
/// so lookups remain valid for the lifetime of the pipeline.
#[derive(Debug, Default)]
pub struct PeerRegistry {
    inner: RwLock<PeerRegistryInner>,
}

impl PeerRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry pre-sized for `capacity` distinct peers.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: RwLock::new(PeerRegistryInner {
                entries: Vec::with_capacity(capacity),
                by_key: HashMap::with_capacity_and_hasher(capacity, ahash::RandomState::default()),
                by_peer: HashMap::with_capacity_and_hasher(capacity, ahash::RandomState::default()),
            }),
        }
    }

    /// Returns the compact index for `peer_id`, registering it on first sight.
    ///
    /// Resolves the corresponding [`OffchainPublicKey`] through [`peer_id_mapper`] when possible.
    /// Non-Ed25519 peer IDs are still registered with `key = None` so the wire ingress bridge can
    /// pass them unchanged to [`hopr_protocol_hopr::PacketDecoder::decode`].
    pub fn register_peer_id(&self, peer_id: PeerId) -> u32 {
        {
            let guard = self.inner.read();
            if let Some(&idx) = guard.by_peer.get(&peer_id) {
                return idx;
            }
        }

        let resolved_key = peer_id_mapper().map_id_to_public(&peer_id);
        let mut guard = self.inner.write();
        if let Some(&idx) = guard.by_peer.get(&peer_id) {
            return idx;
        }
        if let Some(key) = resolved_key
            && let Some(&idx) = guard.by_key.get(&key)
        {
            guard.by_peer.insert(peer_id, idx);
            return idx;
        }

        let idx = u32::try_from(guard.entries.len()).expect("peer registry capacity overflowed u32");
        guard.entries.push(PeerEntry {
            key: resolved_key,
            peer_id,
        });
        guard.by_peer.insert(peer_id, idx);
        if let Some(key) = resolved_key {
            guard.by_key.insert(key, idx);
        }
        idx
    }

    /// Returns `(peer_idx, PeerId)` for `key`, registering it through [`peer_id_mapper`] on first
    /// sight.
    ///
    /// Returns `None` if [`peer_id_mapper`] cannot map `key` to a [`PeerId`].
    pub fn register_key(&self, key: OffchainPublicKey) -> Option<(u32, PeerId)> {
        {
            let guard = self.inner.read();
            if let Some(&idx) = guard.by_key.get(&key) {
                let peer_id = guard.entries[idx as usize].peer_id;
                return Some((idx, peer_id));
            }
        }

        let peer_id = peer_id_mapper().map_key_to_id(&key)?;
        let mut guard = self.inner.write();
        if let Some(&idx) = guard.by_key.get(&key) {
            let peer_id = guard.entries[idx as usize].peer_id;
            return Some((idx, peer_id));
        }
        if let Some(&idx) = guard.by_peer.get(&peer_id) {
            guard.entries[idx as usize].key = Some(key);
            guard.by_key.insert(key, idx);
            return Some((idx, peer_id));
        }

        let idx = u32::try_from(guard.entries.len()).expect("peer registry capacity overflowed u32");
        guard.entries.push(PeerEntry {
            key: Some(key),
            peer_id,
        });
        guard.by_key.insert(key, idx);
        guard.by_peer.insert(peer_id, idx);
        Some((idx, peer_id))
    }

    /// Looks up `(Option<OffchainPublicKey>, PeerId)` for `peer_idx`.
    #[inline]
    #[must_use]
    pub fn get(&self, peer_idx: u32) -> Option<(Option<OffchainPublicKey>, PeerId)> {
        let guard = self.inner.read();
        guard
            .entries
            .get(peer_idx as usize)
            .map(|entry| (entry.key, entry.peer_id))
    }

    /// Looks up `(OffchainPublicKey, PeerId)` for `peer_idx`, returning `None` if the index is
    /// unknown or lacks a resolved offchain key.
    #[inline]
    #[must_use]
    pub fn get_key_and_peer(&self, peer_idx: u32) -> Option<(OffchainPublicKey, PeerId)> {
        let guard = self.inner.read();
        guard
            .entries
            .get(peer_idx as usize)
            .and_then(|entry| entry.key.map(|key| (key, entry.peer_id)))
    }

    /// Returns the number of registered peers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.read().entries.len()
    }

    /// Returns `true` if no peers are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use hopr_api::types::crypto::prelude::{Keypair, OffchainKeypair};

    use super::*;

    #[test]
    fn registers_keys_and_peer_ids_idempotently() {
        let reg = PeerRegistry::new();
        assert!(reg.is_empty());

        let key = *OffchainKeypair::random().public();
        let peer_id = PeerId::from(key);

        let idx_from_peer = reg.register_peer_id(peer_id);
        let (idx_from_key, mapped_peer) = reg.register_key(key).expect("ed25519 key maps to peer id");

        assert_eq!(idx_from_peer, idx_from_key);
        assert_eq!(mapped_peer, peer_id);
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get_key_and_peer(idx_from_key), Some((key, peer_id)));
    }

    #[test]
    fn preserves_non_ed25519_peer_ids_without_key() {
        let reg = PeerRegistry::new();
        let synthetic = PeerId::random();

        let idx = reg.register_peer_id(synthetic);
        assert_eq!(reg.get(idx), Some((None, synthetic)));
        assert_eq!(reg.get_key_and_peer(idx), None);
        assert_eq!(reg.register_peer_id(synthetic), idx);
    }
}
