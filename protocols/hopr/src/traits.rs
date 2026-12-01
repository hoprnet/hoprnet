use std::collections::HashSet;

use bytes::Bytes;
use hopr_api::types::{crypto::prelude::*, internal::prelude::*};
use hopr_crypto_packet::prelude::*;

pub use crate::{
    errors::IncomingPacketError,
    types::{
        DiscardedSurbs, FoundSurb, IncomingPacket, OutgoingPacket, ResolvedAcknowledgement, ReturnedSurbs,
        SetAsideOutcome, SetAsideRelayer, SurbInsertOutcome,
    },
};

/// A trait defining the operations required to store and retrieve SURBs (Single Use Reply Blocks) and their reply
/// openers.
///
/// The sending side stores the reply openers, whereas the SURBs are stored by the replying side
/// of the communication.
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait SurbStore {
    /// Tries to find SURB using the given [`matcher`](SurbMatcher).
    ///
    /// This is used by the replying side when it is about to send a reply packet back
    /// to the sender.
    fn find_surb(&self, matcher: SurbMatcher) -> Option<FoundSurb>;

    /// Takes the count of SURBs that [`find_surb`](Self::find_surb) discarded for `pseudonym` since the last
    /// call, and resets it.
    ///
    /// A pop discards the SURBs it cannot use (see [`invalidate_relayer`](Self::invalidate_relayer)), on a
    /// miss as well as on a hit, so the count cannot ride on [`FoundSurb`]. The caller asks right after
    /// `find_surb` and books what it gets, once: a second call returns zero.
    ///
    /// Defaults to zero, for stores that discard nothing.
    fn take_discarded_surbs(&self, _pseudonym: &HoprPseudonym) -> DiscardedSurbs {
        DiscardedSurbs::default()
    }

    /// Stores the `surbs` and associates them with the given [`pseudonym`](HoprPseudonym).
    ///
    /// This is used by the replying side when it receives packets containing SURBs from the sender
    /// with the given `pseudonym`.
    ///
    /// Returns the total number of SURBs available for that `pseudonym` including the newly inserted
    /// ones, along with how many had to be dropped to make room. The eviction count must not be
    /// discarded lightly: it is the only evidence that the sender is over-producing. Evictions fall on
    /// share-less SURBs first, so an evicted SURB takes an undelivered PIX share with it only once the
    /// buffer holds nothing but share-bearing ones; [`SurbInsertOutcome::evicted_shares`] is the exact
    /// number of shares lost that way. SURBs that a change of SURB generation took out of play (the
    /// stock a newer generation cleared, or an older-generation batch that was refused) are not
    /// evictions; they are reported apart, as [`SurbInsertOutcome::superseded`].
    fn insert_surbs(&self, pseudonym: HoprPseudonym, surbs: Vec<(HoprSurbId, HoprSurb)>) -> SurbInsertOutcome;

    /// How many SURBs are held for `pseudonym` in each of the store's tiers, as `(share-bearing,
    /// share-less)`, or `None` if the store holds no SURBs for it or does not tell its SURBs apart that
    /// way.
    ///
    /// For observability only (it feeds a trace line), so it may take a lock and need not be cheap.
    /// The two numbers add up to [`SurbInsertOutcome::retained`] as of the last insert, unless a pop
    /// or another insert got in between.
    ///
    /// Defaults to `None`, for stores that keep no such tiers.
    fn tier_lens(&self, _pseudonym: &HoprPseudonym) -> Option<(usize, usize)> {
        None
    }

    /// Stores the given [`opener`](ReplyOpener) for the given [`sender_id`](HoprSenderId).
    ///
    /// This is done by the sending side, when it creates a packet containing a SURB to be delivered
    /// to the replying side.
    ///
    /// The operation should happen reasonably fast, as it is called from the packet processing code.
    fn insert_reply_opener(&self, sender_id: HoprSenderId, opener: ReplyOpener);

    /// Tries to find a [`ReplyOpener`] given the [`sender_id`](HoprSenderId), without consuming it.
    ///
    /// This is done by the sending side of the original packet when the reply to that packet is received and needs
    /// to be decrypted. It is the read half of a check-then-use pair: the decoder peeks to decrypt the reply, and
    /// [removes](SurbStore::remove_reply_opener) the opener only once the packet has been delivered. Consuming it
    /// at lookup time instead would lose the reply when two copies of it are decoded concurrently - the copy that
    /// loses the race would remove the opener and then fail, taking the winner's decryption key with it.
    ///
    /// The operation should happen reasonably fast, as it is called from the packet processing code.
    fn find_reply_opener(&self, sender_id: &HoprSenderId) -> Option<ReplyOpener>;

    /// Removes a [`ReplyOpener`] that has been used to deliver a reply.
    ///
    /// Called after the reply decrypted with this opener has been delivered, so a reply is only ever spent once it
    /// has actually produced a packet. Removing an opener that is already gone is a no-op, which is what makes the
    /// concurrent case safe: the two copies both decrypt, and only one removal is meaningful.
    fn remove_reply_opener(&self, sender_id: &HoprSenderId);

    /// Marks the edge from this node to `relayer` as unusable, so stored SURBs whose return path
    /// starts there are no longer handed out.
    ///
    /// Used by the replying side once the payment channel towards `relayer` is closing or closed:
    /// replying over it would only burn the SURB. SURBs with a direct return path are unaffected —
    /// their first relayer is the final recipient and needs no channel.
    ///
    /// Defaults to a no-op, for stores that do not track edge validity.
    fn invalidate_relayer(&self, _relayer: &HoprKeyIdent) {}

    /// Reverts [`SurbStore::invalidate_relayer`] once the channel towards `relayer` re-opens.
    ///
    /// Defaults to a no-op, for stores that do not track edge validity.
    fn revalidate_relayer(&self, _relayer: &HoprKeyIdent) {}

    /// Sets `relayer` aside as the first hop of return paths because it stopped acknowledging the packets this node
    /// sends it, in the rings where another first relayer of the same stock is answering (`answering`), in one pass
    /// over the rings. Meant to be repeated while the relayer stays set aside.
    ///
    /// A ring that holds SURBs through `relayer` is *corroborated* when it also holds at least one through a relayer in
    /// `answering` (other than `relayer`, and not one whose channel is invalidated). Purging only helps when healthy
    /// SURBs remain to be spent instead; when every first relayer of a stock is silent, it gains nothing and costs the
    /// stock. For each ring that holds SURBs through `relayer`:
    /// * corroborated: the SURBs are removed, counted per pseudonym (split into share-bearing and share-less SURBs;
    ///   **not** added to the tally of [`take_discarded_surbs`](Self::take_discarded_surbs), the caller books them
    ///   against the Sessions of those pseudonyms, once), the SURBs a hold had kept aside for `relayer` in the ring are
    ///   dropped and counted with them, and the ring is *marked*: SURBs through `relayer` that arrive later are refused
    ///   at its pops, and booked through that tally;
    /// * not corroborated: the SURBs stay. A ring that is marked keeps its mark (the SURBs through `relayer` stay
    ///   refused there), an unmarked ring stays unmarked and uses them.
    ///
    /// A ring that holds no SURB through `relayer` is not touched (a mark it has stays). A pass never clears a
    /// mark: [`unsilence_relayer`](Self::unsilence_relayer) does (a refusal then becomes a naming-only stance, a hold
    /// goes), and so does the sweep of stale marks ([`clear_stale_marks`](Self::clear_stale_marks): a stale refusal
    /// likewise becomes a name); and a mark goes with its ring. A witness must be fresh at the pass, and one that is
    /// not says nothing about the ring. The mark is a property of
    /// the ring: a SURB through `relayer` is refused only in a ring marked for it, and used like any other in a ring
    /// that is not, also while `relayer` is set aside elsewhere. The outcome is
    /// [`SetAsideOutcome::Uncorroborated`] when no ring is marked for it after the pass (also when `relayer` has no
    /// SURB at all), [`SetAsideOutcome::SetAside`] otherwise.
    ///
    /// SURBs with a direct (zero-hop) return path are never touched, and neither corroborate: their "first relayer"
    /// is the final recipient. A stock of direct SURBs plus SURBs through a dead relayer therefore never sets it
    /// aside.
    ///
    /// The mark follows the pass: a relayer that is not corroborated must not be refused, not even for a moment.
    /// Independent of [`invalidate_relayer`](Self::invalidate_relayer): a SURB is usable only if neither applies.
    /// Defaults to "uncorroborated": a store that cannot tell sets nothing aside.
    fn set_aside_relayer(&self, _relayer: &HoprKeyIdent, _answering: &HashSet<HoprKeyIdent>) -> SetAsideOutcome {
        SetAsideOutcome::Uncorroborated { stock_rings: 0 }
    }

    /// The same pass as [`set_aside_relayer`](Self::set_aside_relayer), but the SURBs through `relayer` in the rings
    /// that are corroborated are *held* instead of dropped: they move to the ring's held set, in their order, and the
    /// ring is marked for the relayer as *holding* it. They are not spent (a pop takes them only as a last resort,
    /// when both tiers are empty), not counted as lost, and not returned for booking; SURBs through `relayer` that
    /// arrive while the ring holds it go to the held set as well. They count towards the ring's capacity, and on
    /// overflow the oldest held SURB of the class goes before the oldest one in the tiers. A ring that is marked
    /// `Refuse` already is treated as by a refuse pass; one that holds the relayer already keeps its instant. The
    /// held SURBs are given up by a later refuse pass, or put back by [`unsilence_relayer`](Self::unsilence_relayer).
    /// Same corroboration rule, same outcome. Defaults to "uncorroborated".
    fn hold_relayer_aside(&self, _relayer: &HoprKeyIdent, _answering: &HashSet<HoprKeyIdent>) -> SetAsideOutcome {
        SetAsideOutcome::Uncorroborated { stock_rings: 0 }
    }

    /// Reverts [`SurbStore::set_aside_relayer`] and [`hold_relayer_aside`](Self::hold_relayer_aside): the marks for
    /// `relayer` are removed in every ring, and SURBs through it are spent again.
    ///
    /// A ring that held the relayer gets its held SURBs back into its tiers, at the places their arrival order gives
    /// them (a promotion of a quarantine ring re-stamps what it moves, so its held SURBs come after its tier SURBs);
    /// they are returned (nothing was ever booked for them). Every returned SURB older than what is left at the head
    /// of the ring comes up first, a run as long as what the tiers spent during the hold: the arrival order does not
    /// keep a run of the relayer's SURBs from the front, so the caller takes the relayer back only when it answers
    /// promptly again. A ring that had refused the relayer (a purge happened there) keeps *naming* it with the
    /// mark's instant, as a stance that refuses nothing, for two minutes: the Entry reads the end of the notices
    /// before their window is over as "the kept SURBs are back in service", which must not happen after a purge.
    ///
    /// Does not touch [`invalidate_relayer`](Self::invalidate_relayer): a relayer whose channel is closed stays
    /// unusable. Defaults to a no-op.
    fn unsilence_relayer(&self, _relayer: &HoprKeyIdent) -> Vec<ReturnedSurbs> {
        Vec::new()
    }

    /// Clears the marks of relayers that are no longer set aside (a race between a promotion and a reinstatement can
    /// leave one): a hold returns its SURBs to the tiers and goes, a refusal becomes a naming-only stance; and forgets
    /// the naming of relayers reinstated more than two minutes ago. Meant to run at least every refresh interval.
    /// Returns what it put back. Defaults to nothing.
    fn clear_stale_marks(&self) -> Vec<ReturnedSurbs> {
        Vec::new()
    }

    /// The relayers `pseudonym`'s ring is marked for, each with the instant of the pass that marked it (see
    /// [`SetAsideRelayer`]), oldest first: the relayers set aside that cost this pseudonym SURBs (held or purged), in
    /// their current set-aside, and, for two minutes, the ones reinstated after a purge (a naming-only stance, not a
    /// set-aside). A ring that was not marked (no pass found it corroborated) names none, also while the relayer is set
    /// aside for other pseudonyms. Reading it must not change the rings. Defaults to nothing.
    fn set_aside_relayers(&self, _pseudonym: &HoprPseudonym) -> Vec<SetAsideRelayer> {
        Vec::new()
    }

    /// Current SURB-batch generation to stamp into SURBs minted for `pseudonym`.
    ///
    /// Used by the sending side at mint time. The value is written into every SURB of the batch so
    /// the replying side can tell SURBs for the current return path from ones left over after a
    /// return-path change (see [`SurbStore::bump_generation`]).
    ///
    /// Defaults to `0`, for stores that do not track generations.
    fn current_generation(&self, _pseudonym: &HoprPseudonym) -> u8 {
        0
    }

    /// Advances the SURB-batch generation for `pseudonym` and returns the new value.
    ///
    /// Called by the sending side when it changes the return path for a session (a re-plan): the
    /// next batch it mints will carry the advanced generation, and the replying side drops the SURBs
    /// it still holds for the superseded path. A `u8` serial (RFC-1982) is sufficient because only
    /// two adjacent generations are ever in flight.
    ///
    /// Defaults to a no-op returning `0`, for stores that do not track generations.
    fn bump_generation(&self, _pseudonym: &HoprPseudonym) -> u8 {
        0
    }

    /// Admits `pseudonym` into the store's trusted class, behind an established Session, and returns
    /// the raw number naming this admission.
    ///
    /// Until this is called, SURBs arriving for `pseudonym` are held in the store's untrusted class
    /// (if it has one): tightly capped and short-lived, because the pseudonym a packet names is chosen
    /// by its sender and no ticket on the receiving path binds it to a Session. Admission is what lifts
    /// that cap, so it belongs to the Session lifecycle — never to a mere packet's arrival.
    ///
    /// `expected_surbs` is the Session's announced SURB target; the store sizes the admitted ring from
    /// it and owns the headroom math. It may be `0` when no target was announced, which the store
    /// treats as "unknown", not as "one SURB".
    ///
    /// An implementation that admits must never return `0`: that value is reserved for "no admission"
    /// — the session side's `AdmissionToken::NONE` — and a [`retire`](SurbStore::retire) presenting it
    /// must match nothing, so a store that minted it would let every teardown of a never-committed
    /// Session release a live admission. Returning `0` from a store that does not admit is how the
    /// default below honours the rule.
    ///
    /// Calling this twice for the same `pseudonym` must not discard what it already holds, and
    /// invalidates the number the earlier admission returned.
    ///
    /// Defaults to a no-op, for stores that do not separate a trusted class.
    fn admit(&self, _pseudonym: &HoprPseudonym, _expected_surbs: usize) -> u64 {
        0
    }

    /// Retires `pseudonym` from the store's trusted class, on behalf of the admission `token` names.
    ///
    /// The counterpart of [`SurbStore::admit`], called on every teardown path. It must be idempotent —
    /// retiring a pseudonym that was never admitted is a no-op — and must not touch any SURBs the
    /// pseudonym still holds in the untrusted class, which expire there on their own short lifetime.
    ///
    /// `token` names the admission the teardown is retiring. A teardown may run its retire some time
    /// after it closes the Session — the closing Session's own return-routed notification still needs
    /// its ring while the packet pipeline resolves the route — so the store must treat a `token` that
    /// no longer matches `pseudonym`'s current admission as a no-op: a successor Session was admitted
    /// on the same pseudonym in the meantime, and its ring is not this retire's to release.
    ///
    /// Defaults to a no-op, for stores that do not separate a trusted class.
    fn retire(&self, _pseudonym: &HoprPseudonym, _token: u64) {}

    /// Total SURBs the store currently holds, across all classes.
    ///
    /// For tests and observability only; not a hot path and not required to be cheap. Defaults to `0`,
    /// for stores that do not account for it.
    fn surbs_held(&self) -> usize {
        0
    }
}

/// Trait defining encoder for [outgoing HOPR packets](OutgoingPacket).
///
/// These operations are done directly by the packet processing pipeline before
/// the outgoing packet is handled to the underlying p2p transport.
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait PacketEncoder {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Encodes the given `data` and [`signals`](PacketSignals) for sending.
    ///
    /// The `data` MUST be already correctly sized for HOPR packets, otherwise the operation
    /// must fail.
    ///
    /// `generation` is the SURB-batch generation to stamp onto SURBs minted for a forward packet's
    /// return paths, captured when those return paths were resolved (see
    /// [`PathPlanner::resolve_routing`](../../../hopr_transport/path/planner)). It must be captured
    /// with the plan rather than read here, so a concurrent return-path re-plan cannot label an
    /// already-chosen batch with a newer generation. `None` (no return path, or a non-forward
    /// packet) falls back to the store's current generation.
    fn encode_packet<T: AsRef<[u8]> + Send + 'static, S: Into<PacketSignals> + Send + 'static>(
        &self,
        data: T,
        routing: ResolvedTransportRouting<HoprSurb>,
        signals: S,
        generation: Option<u8>,
    ) -> Result<OutgoingPacket, Self::Error>;

    /// Encodes the given vector of [`VerifiedAcknowledgements`](VerifiedAcknowledgement) as an outgoing packet to be
    /// sent to the given [`destination`](OffchainPublicKey).
    fn encode_acknowledgements(
        &self,
        acks: &[VerifiedAcknowledgement],
        destination: &OffchainPublicKey,
    ) -> Result<OutgoingPacket, Self::Error>;
}

/// Trait defining decoder HOPR packets.
///
/// This operation is done directly by the packet processing pipeline after
/// the underlying p2p transport hands over incoming data packets.
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait PacketDecoder {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Decodes the `data` received from the given [`sender`](PeerId)
    /// returns the corresponding [`IncomingPacket`] if the decoding into a HOPR packet was successful.
    fn decode(&self, sender: PeerId, data: Bytes) -> Result<IncomingPacket, IncomingPacketError<Self::Error>>;
}

/// Defines errors returned by `UnacknowledgedTicketProcessor::acknowledge_ticket`.
#[derive(Debug, thiserror::Error)]
pub enum TicketAcknowledgementError<E> {
    /// An acknowledgement from a peer was not expected.
    #[error("acknowledgement from the peer was not expected")]
    UnexpectedAcknowledgement,
    /// An error occurred while processing the acknowledgement.
    #[error(transparent)]
    Inner(E),
}

impl<E> TicketAcknowledgementError<E> {
    pub fn inner<F: Into<E>>(e: F) -> Self {
        Self::Inner(e.into())
    }
}

/// Performs necessary processing of unacknowledged tickets in the HOPR packet processing pipeline.
#[auto_impl::auto_impl(&, Box, Arc)]
pub trait UnacknowledgedTicketProcessor {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Inserts a verified unacknowledged ticket from a delivered packet into the internal storage.
    ///
    /// The [`ticket`](UnacknowledgedTicket) corresponds to the given [`challenge`](HalfKeyChallenge)
    /// and awaits to be [acknowledged](UnacknowledgedTicketProcessor::acknowledge_tickets)
    /// once an [`Acknowledgement`] is received from the `next_hop`.
    ///
    /// Duplicates are detected per (issuer -> this node channel, epoch, index): `Err` is returned if
    /// a ticket with the same index was already accepted on that channel and epoch (an attacker must
    /// not be able to have many tickets accepted on the same index, since only one of them would
    /// ever be redeemable). Implementations may bound how long an accepted index is remembered (the
    /// HOPR implementation forgets it after `unack_ticket_timeout` or once its capacity is exceeded),
    /// after which the same index is accepted again.
    ///
    /// This operation should be reasonably fast and should not block the main processing pipeline.
    fn insert_unacknowledged_ticket(
        &self,
        next_hop: &OffchainPublicKey,
        challenge: HalfKeyChallenge,
        ticket: UnacknowledgedTicket,
    ) -> Result<(), Self::Error>;

    /// Returns `true` if the given [`Self::Error`] was produced by a duplicate ticket index
    /// rejection ([`insert_unacknowledged_ticket`](Self::insert_unacknowledged_ticket) refusing a
    /// ticket whose index was already accepted on the same channel and epoch).
    ///
    /// Used by the processing pipeline to give such rejections their own rejection metric label.
    /// This method has no default so every processor must state explicitly whether its error type
    /// can carry this rejection.
    fn is_duplicate_ticket_index_error(error: &Self::Error) -> bool;

    /// Finds and acknowledges previously inserted tickets, using incoming [`Acknowledgements`](Acknowledgement) from
    /// the upstream [`peer`](OffchainPublicKey).
    ///
    /// Function should first check if any acknowledgements are expected from the given `peer`.
    ///
    /// Furthermore, the function must verify each given acknowledgement and find if it evaluates to any solutions
    /// to challenges of previously [inserted tickets](UnacknowledgedTicketProcessor::insert_unacknowledged_ticket).
    ///
    /// On success, the [resolutions](ResolvedAcknowledgement) contain decisions whether the previously
    /// stored ticket with a matching challenge was found, and whether it is winning (and thus also redeemable) or
    /// losing.
    /// Challenges for which tickets were not found are skipped.
    ///
    /// Must return [`TicketAcknowledgementError::UnexpectedAcknowledgement`] if no `Acknowledgements` from the given
    /// `peer` was expected.
    ///
    /// This operation is expected to be somewhat long-running and significantly blocking.
    fn acknowledge_tickets(
        &self,
        peer: OffchainPublicKey,
        acks: Vec<Acknowledgement>,
    ) -> Result<Vec<ResolvedAcknowledgement>, TicketAcknowledgementError<Self::Error>>;
}
