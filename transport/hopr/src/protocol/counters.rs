use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use hopr_api::types::crypto::types::OffchainPublicKey;

/// Minimal atomic counters for per-peer protocol conformance tracking.
///
/// Tracks the number of messages sent and acknowledgments received for a
/// single peer. All operations are lock-free using relaxed atomic ordering.
///
/// Next to the counters that every flush swaps to zero, it keeps totals that never reset, so a
/// second reader (the ack-silence judge) can follow a peer without disturbing the flush.
///
/// The two count "sent" at different points. For a packet this node originates, the flush counter
/// (read by the path planner) counts it when it is encoded. The total (read by the judge) counts it
/// only once the send queue took it, so a packet the queue drops after its timeout does not count
/// against the peer's silence. "The send queue" is the mixer's input: a packet that the stream layer
/// drops below it (a peer's full channel, a stalled or failed stream) still counts as sent.
#[derive(Debug, Default)]
pub struct PeerProtocolCounters {
    messages_sent: AtomicU64,
    acks_received: AtomicU64,
    total_sent: AtomicU64,
    total_acked: AtomicU64,
}

impl PeerProtocolCounters {
    /// Record that a message was sent to this peer, in both the flush counter and the total: for a
    /// packet that the send queue already took (a forwarded one).
    #[inline]
    pub fn record_message_sent(&self) {
        self.record_message_encoded();
        self.record_message_taken();
    }

    /// Record a message for this peer in the flush counter only, when it is encoded and not yet
    /// handed to the send queue.
    #[inline]
    pub fn record_message_encoded(&self) {
        self.messages_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Record in the total only that the send queue took a message for this peer. Pairs with
    /// [`Self::record_message_encoded`].
    #[inline]
    pub fn record_message_taken(&self) {
        self.total_sent.fetch_add(1, Ordering::Relaxed);
    }

    /// Record that an acknowledgment was received from this peer.
    #[inline]
    pub fn record_ack_received(&self) {
        self.acks_received.fetch_add(1, Ordering::Relaxed);
        self.total_acked.fetch_add(1, Ordering::Relaxed);
    }

    /// Record that `count` acknowledgments were received from this peer in a batch.
    #[inline]
    pub fn record_acks_received(&self, count: u64) {
        self.acks_received.fetch_add(count, Ordering::Relaxed);
        self.total_acked.fetch_add(count, Ordering::Relaxed);
    }

    /// Cumulative `(sent, acknowledged)` counts since creation; unlike [`Self::take`] a read leaves
    /// them untouched. "Sent" is a packet the send queue (the mixer's input) took, not one that was only encoded; a
    /// packet dropped below the mixer still counts.
    ///
    /// The two loads are independent, like the swaps in [`Self::take`].
    pub fn totals(&self) -> (u64, u64) {
        (
            self.total_sent.load(Ordering::Relaxed),
            self.total_acked.load(Ordering::Relaxed),
        )
    }

    /// Swap the sent-message counter to 0, returning the accumulated value.
    #[inline]
    pub fn take_sent(&self) -> u64 {
        self.messages_sent.swap(0, Ordering::Relaxed)
    }

    /// Swap the acknowledgment counter to 0, returning the accumulated value.
    #[inline]
    pub fn take_acks(&self) -> u64 {
        self.acks_received.swap(0, Ordering::Relaxed)
    }

    /// Swap both counters to 0, returning accumulated values.
    ///
    /// Each counter is swapped independently via its own atomic operation;
    /// there is no single atomic snapshot of the pair.
    pub fn take(&self) -> (u64, u64) {
        (self.take_sent(), self.take_acks())
    }
}

/// Thread-safe registry of per-peer protocol conformance counters.
///
/// Keyed by [`OffchainPublicKey`] — no PeerId conversion needed since the
/// protocol pipeline already operates on offchain keys.
#[derive(Debug, Default, Clone)]
pub struct PeerProtocolCounterRegistry {
    inner: Arc<DashMap<OffchainPublicKey, Arc<PeerProtocolCounters>>>,
}

impl PeerProtocolCounterRegistry {
    /// Get or create counters for the given peer.
    pub fn get_or_create(&self, peer: &OffchainPublicKey) -> Arc<PeerProtocolCounters> {
        self.inner
            .entry(*peer)
            .or_insert_with(|| Arc::new(PeerProtocolCounters::default()))
            .value()
            .clone()
    }

    /// Drains the counters for one conformance report, giving every packet in it `ack_grace` to be
    /// acknowledged.
    ///
    /// [`Self::drain`] reads both counters at the same instant, so a packet still in flight then is
    /// reported as sent but never acknowledged. In steady traffic that is a sliver of the window. A
    /// burst that starts just before the flush, though, is in flight almost entirely: the report
    /// reads as an acknowledgment rate near zero, the edge falls below the path planner's
    /// `min_ack_rate`, and it stays out of path selection until the next report (hoprnet#8484).
    ///
    /// So the sent counts are taken first, and the acknowledgments only `ack_grace` later. Packets
    /// sent during the grace stay counted for the next report. Their acknowledgments that arrive
    /// within it are credited to this one, a report early. The decayed totals the graph keeps absorb
    /// that: a report later, a burst's acknowledgments still weigh 0.9 against its packets.
    ///
    /// A peer first seen during the grace is left for the next report.
    ///
    /// Not cancellation safe: the sent counts are taken before the grace, so dropping the future
    /// while it waits loses them from every report. The acknowledgments are only taken after the
    /// grace and stay counted. The flush task is only dropped when the transport stops.
    ///
    /// Returns `(peer, msgs_sent, acks_received)` for non-zero entries, like [`Self::drain`].
    pub async fn drain_settled(&self, ack_grace: Duration) -> Vec<(OffchainPublicKey, u64, u64)> {
        // Each peer's counters are held through the grace, so its acks are taken without a second
        // lookup. Collected before the await: no map guard may be held across it.
        let pending = self
            .inner
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone(), entry.value().take_sent()))
            .collect::<Vec<_>>();

        if !ack_grace.is_zero() {
            futures_timer::Delay::new(ack_grace).await;
        }

        pending
            .into_iter()
            .filter_map(|(peer, counters, sent)| {
                let received = counters.take_acks();
                (sent > 0 || received > 0).then_some((peer, sent, received))
            })
            .collect()
    }

    /// Cumulative `(peer, total_sent, total_acked)` of every peer, including idle ones.
    ///
    /// Not reset by [`Self::drain`] or [`Self::drain_settled`], so it can be read at any rate next to
    /// the flush.
    pub fn totals_snapshot(&self) -> Vec<(OffchainPublicKey, u64, u64)> {
        self.inner
            .iter()
            .map(|entry| {
                let (sent, acked) = entry.value().totals();
                (*entry.key(), sent, acked)
            })
            .collect()
    }

    /// Swap all counters to 0, returning `(peer, msgs_sent, acks_received)` for non-zero entries.
    pub fn drain(&self) -> Vec<(OffchainPublicKey, u64, u64)> {
        self.inner
            .iter()
            .filter_map(|entry| {
                let (sent, received) = entry.value().take();
                if sent > 0 || received > 0 {
                    Some((*entry.key(), sent, received))
                } else {
                    None
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::Context;
    use hopr_api::types::crypto::prelude::{Keypair, OffchainKeypair};

    use super::*;

    #[test]
    fn counters_should_start_at_zero() {
        let counters = PeerProtocolCounters::default();
        let (sent, received) = counters.take();

        assert_eq!(sent, 0);
        assert_eq!(received, 0);
    }

    #[test]
    fn encoded_message_should_raise_only_the_flush_counter() {
        let counters = PeerProtocolCounters::default();

        counters.record_message_encoded();

        assert_eq!(counters.totals(), (0, 0));
        assert_eq!(counters.take_sent(), 1);
    }

    #[test]
    fn taken_message_should_raise_only_the_total() {
        let counters = PeerProtocolCounters::default();

        counters.record_message_taken();

        assert_eq!(counters.take_sent(), 0);
        assert_eq!(counters.totals(), (1, 0));
    }

    #[test]
    fn counters_should_record_messages_sent() {
        let counters = PeerProtocolCounters::default();

        counters.record_message_sent();
        counters.record_message_sent();
        counters.record_message_sent();

        let (sent, received) = counters.take();
        assert_eq!(sent, 3);
        assert_eq!(received, 0);
    }

    #[test]
    fn counters_should_record_acks_received() {
        let counters = PeerProtocolCounters::default();

        counters.record_ack_received();
        counters.record_ack_received();

        let (sent, received) = counters.take();
        assert_eq!(sent, 0);
        assert_eq!(received, 2);
    }

    #[test]
    fn take_should_reset_counters_to_zero() {
        let counters = PeerProtocolCounters::default();

        counters.record_message_sent();
        counters.record_ack_received();

        let (sent1, received1) = counters.take();
        assert_eq!(sent1, 1);
        assert_eq!(received1, 1);

        let (sent2, received2) = counters.take();
        assert_eq!(sent2, 0);
        assert_eq!(received2, 0);
    }

    #[test]
    fn registry_should_create_and_retrieve_counters() -> anyhow::Result<()> {
        let registry = PeerProtocolCounterRegistry::default();
        let peer = *OffchainKeypair::random().public();

        let counters = registry.get_or_create(&peer);
        counters.record_message_sent();

        let same_counters = registry.get_or_create(&peer);
        same_counters.record_message_sent();

        let (sent, _) = counters.take();
        assert_eq!(sent, 2, "both calls should share the same counter instance");
        Ok(())
    }

    #[test]
    fn drain_should_return_only_nonzero_entries() -> anyhow::Result<()> {
        let registry = PeerProtocolCounterRegistry::default();
        let peer_a = *OffchainKeypair::random().public();
        let peer_b = *OffchainKeypair::random().public();
        let peer_c = *OffchainKeypair::random().public();

        registry.get_or_create(&peer_a).record_message_sent();
        registry.get_or_create(&peer_b); // no activity
        registry.get_or_create(&peer_c).record_ack_received();

        let drained = registry.drain();
        assert_eq!(drained.len(), 2, "only peers with non-zero counters should be drained");

        let a_entry = drained
            .iter()
            .find(|(p, ..)| *p == peer_a)
            .context("peer_a should be in drain results")?;
        assert_eq!(a_entry.1, 1);
        assert_eq!(a_entry.2, 0);

        let c_entry = drained
            .iter()
            .find(|(p, ..)| *p == peer_c)
            .context("peer_c should be in drain results")?;
        assert_eq!(c_entry.1, 0);
        assert_eq!(c_entry.2, 1);

        Ok(())
    }

    #[test]
    fn drain_should_reset_counters() {
        let registry = PeerProtocolCounterRegistry::default();
        let peer = *OffchainKeypair::random().public();

        registry.get_or_create(&peer).record_message_sent();

        let first_drain = registry.drain();
        assert_eq!(first_drain.len(), 1);

        let second_drain = registry.drain();
        assert!(second_drain.is_empty(), "counters should be zero after drain");
    }

    #[tokio::test]
    async fn totals_should_survive_every_way_of_draining() -> anyhow::Result<()> {
        let registry = PeerProtocolCounterRegistry::default();
        let peer = *OffchainKeypair::random().public();
        let counters = registry.get_or_create(&peer);

        for _ in 0..5 {
            counters.record_message_sent();
        }
        counters.record_ack_received();
        counters.record_acks_received(2);
        assert_eq!(counters.totals(), (5, 3));

        assert_eq!(counters.take(), (5, 3));
        assert_eq!(counters.totals(), (5, 3), "take must not touch the totals");

        counters.record_message_sent();
        assert_eq!(registry.drain().len(), 1);
        counters.record_message_sent();
        assert_eq!(registry.drain_settled(Duration::ZERO).await.len(), 1);
        counters.record_acks_received(4);

        let snapshot = registry.totals_snapshot();
        let (_, sent, acked) = snapshot.first().context("the peer must be in the snapshot")?;
        assert_eq!(
            (*sent, *acked),
            (7, 7),
            "drain and drain_settled must not touch the totals"
        );
        assert_eq!(
            counters.take(),
            (0, 4),
            "reading the totals must not disturb the swapped counters"
        );
        Ok(())
    }

    #[test]
    fn totals_snapshot_should_list_idle_peers_too() {
        let registry = PeerProtocolCounterRegistry::default();
        let peer = *OffchainKeypair::random().public();
        registry.get_or_create(&peer);

        assert_eq!(registry.totals_snapshot(), vec![(peer, 0, 0)]);
    }

    #[tokio::test]
    async fn drain_settled_should_credit_acks_that_arrive_within_the_grace() -> anyhow::Result<()> {
        let registry = PeerProtocolCounterRegistry::default();
        let peer = *OffchainKeypair::random().public();
        let counters = registry.get_or_create(&peer);

        // A burst whose acknowledgments are all still in flight when the flush starts.
        for _ in 0..10 {
            counters.record_message_sent();
        }

        // Drive the drain into its grace deterministically rather than racing a timer: the first
        // poll takes the `sent` snapshot and starts the grace, so the acks recorded next are
        // guaranteed to land inside the window before `take_acks` reads them. A starved executor
        // could otherwise let the grace timer and an ack timer fire together, with the drain polled
        // first and reading zero acks.
        let mut drained = std::pin::pin!(registry.drain_settled(Duration::from_millis(50)));
        anyhow::ensure!(
            futures::poll!(drained.as_mut()).is_pending(),
            "the drain must be waiting out its grace before the acks are recorded"
        );
        counters.record_acks_received(10);
        let drained = drained.await;

        let (_, sent, received) = drained.first().context("the peer must be reported")?;
        assert_eq!(
            (*sent, *received),
            (10, 10),
            "acknowledgments arriving within the grace must be credited"
        );
        Ok(())
    }

    #[tokio::test]
    async fn drain_settled_should_carry_packets_sent_during_the_grace_into_the_next_report() -> anyhow::Result<()> {
        let registry = PeerProtocolCounterRegistry::default();
        let peer = *OffchainKeypair::random().public();
        let counters = registry.get_or_create(&peer);

        counters.record_message_sent();

        // First poll takes the `sent` snapshot (one packet) and starts the grace; the packets
        // recorded next therefore land after the snapshot, inside the grace, with no dependence on
        // timer order.
        let mut first = std::pin::pin!(registry.drain_settled(Duration::from_millis(50)));
        anyhow::ensure!(
            futures::poll!(first.as_mut()).is_pending(),
            "the drain must be waiting out its grace before the in-grace packets are recorded"
        );
        counters.record_message_sent();
        counters.record_message_sent();
        let first = first.await;
        let (_, sent, _) = first.first().context("the peer must be reported")?;
        assert_eq!(*sent, 1, "only the packet sent before the grace belongs to this report");

        let second = registry.drain_settled(Duration::ZERO).await;
        let (_, sent, _) = second.first().context("the carried packets must be reported")?;
        assert_eq!(*sent, 2, "packets sent during the grace must be reported next time");
        Ok(())
    }

    #[tokio::test]
    async fn drain_settled_should_report_only_active_peers() {
        let registry = PeerProtocolCounterRegistry::default();
        registry.get_or_create(OffchainKeypair::random().public());

        assert!(
            registry.drain_settled(Duration::ZERO).await.is_empty(),
            "a peer with nothing sent or received must not be reported"
        );
    }
}
