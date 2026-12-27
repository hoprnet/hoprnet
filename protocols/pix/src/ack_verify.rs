//! Common acknowledgement verification helper shared by acknowledgement processors.
//!
//! Both the `acknowledge_shares` method on [`crate::ExitAcknowledgementShareProcessor`] and the
//! `HoprUnacknowledgedTicketProcessor::acknowledge_tickets` over in `hopr-protocol-hopr`
//! need to perform the very same steps when an incoming batch of [`Acknowledgement`]s
//! arrives from a peer:
//!
//! 1. Check that *some* state is awaited from the given peer (i.e. that the local awaiting-acks cache contains the peer
//!    entry) without bumping its popularity estimator so that the entry can be evicted normally on inactivity.
//! 2. Translate the half-key of each acknowledgement to its challenge and keep the acknowledgements whose challenge is
//!    awaited from that peer.
//! 3. Verify those (using either per-acknowledgement verification or the more efficient batch verification algorithm).
//!
//! An acknowledgement whose challenge nothing awaits cannot resolve anything in either caller, whether its signature
//! is valid or not, so its signature is not checked. A node that sends its own packets through a peer it also relays
//! through (an Exit node replying over a relay) receives mostly such acknowledgements from that peer.
//!
//! The post-processing of the verified acknowledgements is specific to each caller
//! and is therefore left out of this helper.
use hopr_types::{
    crypto::prelude::{HalfKey, HalfKeyChallenge, OffchainPublicKey},
    internal::prelude::Acknowledgement,
};
#[cfg(feature = "rayon")]
use hopr_utils::parallelize::cpu::rayon::prelude::*;

/// Checks whether an acknowledgement from `peer` is currently expected (by looking at the
/// `awaiting_acks` cache) and, if so, verifies those incoming `acks` whose challenge
/// `is_awaited` in the entry of that peer.
///
/// The challenge is computed from the half-key of each acknowledgement before its signature
/// is checked; acknowledgements whose challenge is not awaited are dropped without the check.
///
/// The lookup is performed in two steps so that the popularity estimator of the
/// `peer` entry inside `awaiting_acks` is not bumped on the initial existence check,
/// allowing the entry to time out naturally on inactivity.
///
/// When `use_batch_verification` is `true`, [`Acknowledgement::verify_batch`] is used,
/// which transparently falls back to per-acknowledgement verification for small batches
/// and switches to the more effective batch verification algorithm for larger ones.
/// Otherwise, each acknowledgement is verified individually.
///
/// Returns the cloned per-peer cache entry alongside the verified `(half-key, challenge)`
/// pairs of the awaited acknowledgements, or [`None`] if no acknowledgement is expected from `peer`.
/// Awaited acknowledgements with an invalid signature are logged and silently dropped;
/// acknowledgements that are not awaited are dropped without their signature being looked at.
pub fn verify_expected_acknowledgements<V, F>(
    peer: OffchainPublicKey,
    acks: Vec<Acknowledgement>,
    awaiting_acks: &moka::sync::Cache<OffchainPublicKey, V>,
    use_batch_verification: bool,
    is_awaited: F,
) -> Option<(V, Vec<(HalfKey, HalfKeyChallenge)>)>
where
    V: Clone + Send + Sync + 'static,
    F: Fn(&V, &HalfKeyChallenge) -> bool + Send + Sync,
{
    use hopr_types::primitive::traits::BytesRepresentable;

    // Check if we're even expecting an acknowledgement from this peer:
    // We need to first do a check that does not update the popularity estimator of `peer` in this cache,
    // so we actually allow the entry to time out eventually. However, this comes at the cost
    // of a double-lookup.
    if !awaiting_acks.contains_key(&peer) {
        tracing::trace!("not awaiting any acknowledgement from peer");
        return None;
    }
    let Some(awaiting_ack_from_peer) = awaiting_acks.get(&peer) else {
        tracing::trace!("not awaiting any acknowledgement from peer");
        return None;
    };

    // Compute the challenges from the (not yet verified) half-keys and keep the awaited ones
    #[cfg(feature = "rayon")]
    let iter = acks.into_par_iter();

    #[cfg(not(feature = "rayon"))]
    let iter = acks.into_iter();

    let awaited = iter
        .filter_map(|ack| {
            let challenge = HalfKey::try_from(&ack.as_ref()[..HalfKey::SIZE])
                .inspect_err(|error| tracing::error!(%error, "failed to process acknowledgement"))
                .ok()?
                .to_challenge()
                .inspect_err(|error| tracing::error!(%error, "failed to process acknowledgement"))
                .ok()?;
            is_awaited(&awaiting_ack_from_peer, &challenge).then_some((ack, challenge))
        })
        .collect::<Vec<_>>();

    // Verify the awaited acknowledgements
    let verified = if use_batch_verification {
        // Uses regular verifications for small batches but switches to a more effective
        // batch verification algorithm for larger ones.
        Acknowledgement::verify_batch(awaited.iter().map(|(ack, _)| (peer, *ack)))
    } else {
        #[cfg(feature = "rayon")]
        let iter = awaited.par_iter();

        #[cfg(not(feature = "rayon"))]
        let iter = awaited.iter();

        iter.map(|(ack, _)| ack.verify(&peer)).collect::<Vec<_>>()
    };

    // Both paths return the results in the order of the acknowledgements, one for each; should
    // `verify_batch` return fewer, they are a prefix and the rest is dropped by the `zip`.

    let half_keys_challenges = verified
        .into_iter()
        .zip(awaited)
        .filter_map(|(verified, (_, challenge))| {
            verified
                .inspect_err(|error| tracing::error!(%error, "failed to process acknowledgement"))
                .ok()
                .map(|verified| (*verified.ack_key_share(), challenge))
        })
        .collect::<Vec<_>>();

    Some((awaiting_ack_from_peer, half_keys_challenges))
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, sync::Arc};

    use hopr_types::{
        crypto::prelude::{HalfKey, Keypair, OffchainKeypair},
        crypto_random::Randomizable,
        internal::prelude::VerifiedAcknowledgement,
    };

    use super::*;

    /// Marker cache value type to assert that the helper returns the entry
    /// associated with the peer (and not some default-constructed one).
    type Marker = u32;

    fn cache() -> moka::sync::Cache<OffchainPublicKey, Marker> {
        moka::sync::CacheBuilder::new(16).build()
    }

    fn make_acks(count: usize, signer: &OffchainKeypair) -> Vec<(HalfKey, Acknowledgement)> {
        (0..count)
            .map(|_| {
                let hk = HalfKey::random();
                let ack = VerifiedAcknowledgement::new(hk, signer).leak();
                (hk, ack)
            })
            .collect()
    }

    #[test]
    fn returns_none_when_peer_is_not_in_cache() {
        let cache = cache();
        let peer = OffchainKeypair::random();

        // Empty cache.
        assert!(verify_expected_acknowledgements(*peer.public(), vec![], &cache, false, |_, _| true).is_none());
        assert!(verify_expected_acknowledgements(*peer.public(), vec![], &cache, true, |_, _| true).is_none());

        // Cache has a different peer.
        let other = OffchainKeypair::random();
        cache.insert(*other.public(), 1);
        assert!(verify_expected_acknowledgements(*peer.public(), vec![], &cache, false, |_, _| true).is_none());
        assert!(verify_expected_acknowledgements(*peer.public(), vec![], &cache, true, |_, _| true).is_none());
    }

    #[test]
    fn returns_empty_pairs_for_empty_acks() -> anyhow::Result<()> {
        for use_batch in [false, true] {
            let cache = cache();
            let peer = OffchainKeypair::random();
            cache.insert(*peer.public(), 42);

            let (value, pairs) =
                verify_expected_acknowledgements(*peer.public(), vec![], &cache, use_batch, |_, _| true)
                    .ok_or_else(|| anyhow::anyhow!("expected Some for peer in cache"))?;
            assert_eq!(42, value, "must return the cached value for the peer");
            assert!(pairs.is_empty());
        }
        Ok(())
    }

    #[test]
    fn verifies_all_valid_acknowledgements() -> anyhow::Result<()> {
        for use_batch in [false, true] {
            let cache = cache();
            let peer = OffchainKeypair::random();
            cache.insert(*peer.public(), 7);

            const N: usize = 5;
            let prepared = make_acks(N, &peer);
            let mut expected: Vec<(HalfKey, HalfKeyChallenge)> = prepared
                .iter()
                .map(|(hk, _)| Ok::<_, anyhow::Error>((*hk, hk.to_challenge()?)))
                .collect::<Result<_, _>>()?;
            let acks = prepared.into_iter().map(|(_, a)| a).collect();

            let (value, mut pairs) =
                verify_expected_acknowledgements(*peer.public(), acks, &cache, use_batch, |_, _| true)
                    .ok_or_else(|| anyhow::anyhow!("expected Some"))?;

            assert_eq!(7, value);
            assert_eq!(N, pairs.len());

            // Order is not guaranteed (rayon iteration), so sort both sides
            // by half-key challenge bytes before comparing.
            let key = |(_, ch): &(HalfKey, HalfKeyChallenge)| ch.as_ref().to_vec();
            pairs.sort_by_key(key);
            expected.sort_by_key(key);
            assert_eq!(expected, pairs);
        }
        Ok(())
    }

    #[test]
    fn drops_acknowledgements_signed_by_wrong_peer() -> anyhow::Result<()> {
        for use_batch in [false, true] {
            let cache = cache();
            let peer = OffchainKeypair::random();
            let imposter = OffchainKeypair::random();
            cache.insert(*peer.public(), 0);

            // 3 valid acks from `peer`, 2 bogus acks signed by `imposter`.
            let valid = make_acks(3, &peer);
            let bogus = make_acks(2, &imposter);

            let expected_challenges: std::collections::HashSet<_> = valid
                .iter()
                .map(|(hk, _)| hk.to_challenge())
                .collect::<Result<_, _>>()?;

            let mut acks: Vec<Acknowledgement> = valid.into_iter().map(|(_, a)| a).collect();
            acks.extend(bogus.into_iter().map(|(_, a)| a));

            let (_, pairs) = verify_expected_acknowledgements(*peer.public(), acks, &cache, use_batch, |_, _| true)
                .ok_or_else(|| anyhow::anyhow!("expected Some"))?;

            assert_eq!(3, pairs.len(), "only valid acks must survive (use_batch={use_batch})");
            let got: std::collections::HashSet<_> = pairs.into_iter().map(|(_, ch)| ch).collect();
            assert_eq!(expected_challenges, got);
        }
        Ok(())
    }

    #[test]
    fn existence_check_does_not_load_default_value() {
        // The cache uses `get`/`contains_key` — never `get_with` — so a peer absent
        // from the cache must not cause an entry to be created as a side effect.
        let cache = cache();
        let peer = OffchainKeypair::random();

        assert!(verify_expected_acknowledgements(*peer.public(), vec![], &cache, false, |_, _| true).is_none());
        assert_eq!(0, cache.entry_count(), "no entry must be inserted on miss");
    }

    #[test]
    fn verifies_only_awaited_acknowledgements() -> anyhow::Result<()> {
        let peer = OffchainKeypair::random();
        let other = OffchainKeypair::random();
        let cache: moka::sync::Cache<OffchainPublicKey, Arc<HashSet<HalfKeyChallenge>>> =
            moka::sync::CacheBuilder::new(16).build();

        for use_batch in [false, true] {
            let awaited = make_acks(9, &peer);
            let not_awaited = make_acks(9, &peer);
            // Awaited, but signed by somebody else
            let forged = make_acks(3, &other);

            let mut expected = HashSet::new();
            for (hk, _) in awaited.iter().chain(forged.iter()) {
                expected.insert(hk.to_challenge()?);
            }
            cache.insert(*peer.public(), Arc::new(expected));

            // Not awaited and not even validly signed: dropped without an error as well
            let acks = not_awaited
                .iter()
                .chain(awaited.iter())
                .chain(forged.iter())
                .chain(make_acks(4, &other).iter())
                .map(|(_, ack)| *ack)
                .collect::<Vec<_>>();

            let (_, pairs) =
                verify_expected_acknowledgements(*peer.public(), acks, &cache, use_batch, |set, c| set.contains(c))
                    .ok_or_else(|| anyhow::anyhow!("expected Some for peer in cache"))?;

            let mut got = pairs.iter().map(|(hk, _)| *hk).collect::<Vec<_>>();
            let mut want = awaited.iter().map(|(hk, _)| *hk).collect::<Vec<_>>();
            got.sort_by_key(|hk| hk.as_ref().to_vec());
            want.sort_by_key(|hk| hk.as_ref().to_vec());
            assert_eq!(want, got, "use_batch={use_batch}");
            for (hk, challenge) in pairs {
                assert_eq!(hk.to_challenge()?, challenge);
            }
        }
        Ok(())
    }
}
