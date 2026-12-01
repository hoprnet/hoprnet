use bytes::Bytes;
use hopr_api::types::{crypto::prelude::*, internal::prelude::*};
use hopr_crypto_packet::prelude::*;
use hopr_protocol_pix::TaggedEncryptedPartialSsaShare;

/// Packet that is being sent out by us.
pub struct OutgoingPacket {
    /// Offchain public key of the next hop.
    pub next_hop: OffchainPublicKey,
    /// Challenge to be solved from the acknowledgement of the next hop.
    pub ack_challenge: HalfKeyChallenge,
    /// Optional encrypted partial SSA share for PIX protocol.
    pub encrypted_pix_share: Option<TaggedEncryptedPartialSsaShare<HoprPixSpec>>,
    /// Encoded HOPR packet.
    pub data: Bytes,
    /// SURBs minted onto this packet, in the order of the return paths that produced them.
    ///
    /// Surfaced so a layer above can pair each SURB with the return path it encodes — the ids exist
    /// only inside packet construction, and the routing that produced them only outside it, so this
    /// is the single point where the two can be associated. Empty for packets carrying no SURBs.
    pub minted_surbs: Vec<HoprSurbId>,
    /// First 4 bytes (big-endian) of the tag the final hop derives for this packet, if it was built from a forward
    /// path.
    pub forward_receipt_tag: Option<u32>,
}

impl std::fmt::Debug for OutgoingPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutgoingPacket")
            .field("next_hop", &self.next_hop)
            .field("ack_challenge", &self.ack_challenge)
            .field("encrypted_pix_share", &self.encrypted_pix_share)
            .finish_non_exhaustive()
    }
}

/// Contains some miscellaneous information about a received packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct AuxiliaryPacketInfo {
    /// Packet signals that the packet carried.
    ///
    /// Zero if no signal flags were specified.
    pub packet_signals: PacketSignals,
    /// Number of SURBs that the packet carried.
    pub num_surbs: usize,
    /// How many SURBs the store lost on arrival: the ones that left it, or never entered it, because
    /// the per-pseudonym buffer was already full ([`SurbInsertOutcome::evicted`], a share-less newcomer
    /// the store turned away included), plus the ones a newer SURB generation wiped or an older one
    /// refused ([`SurbInsertOutcome::superseded`]). The batch the packet itself carries is counted in
    /// `num_surbs`, so a refused older-generation batch shows up here as its own size.
    ///
    /// This is the only point at which an overflow is visible per packet. The store gives up
    /// share-less SURBs first, and refuses a share-less newcomer before it evicts a share-bearing
    /// SURB, so what an eviction costs depends on what the buffer holds. A share-less SURB is only a
    /// lost return path. A share-bearing one carries a partial SSA share that reaches the
    /// reconstructor only when the SURB is *used*, so evicting it destroys the share. That only
    /// happens once the buffer holds nothing but shares, which makes this count an upper bound on the
    /// shares lost. The exact figure is [`SurbInsertOutcome::evicted_shares`]. It is deliberately not
    /// carried here: it is the store's own business, reported in its eviction summary (the
    /// `ring_share` value of the `cache` label of `hopr_surb_store_evictions_count`, and a warning per
    /// report interval). The redundancy budget that absorbs those losses is a fixed surplus per
    /// polynomial, and emission is windowed, so on deployed dimensions a burst of roughly
    /// `surplus × SHARE_EMISSION_WINDOW` evicted share-bearing SURBs (40 448 at the deployed 79 surplus
    /// shares and a window of 512) is enough to put polynomials below their threshold — and a cycle
    /// short of recovery is worth nothing at all. See
    /// [`SurbStoreConfig::rb_capacity`](crate::SurbStoreConfig::rb_capacity) and
    /// `hopr_protocol_pix::SHARE_EMISSION_WINDOW`.
    ///
    /// The Exit's Session books this count into its SURB flow estimate — an evicted SURB has left the
    /// buffer just as a spent one has — so the meaning above must not change: it is the total of
    /// SURBs that left or never entered the store, not the number of lost shares. The superseded
    /// ones belong in it for the same reason: after the Entry advances the SURB generation, the Exit's
    /// stock is gone, and the keep-alive that reports its level must say so, or the Entry would read
    /// the pre-wipe level back and never refill. See `counterparty_buffer_capacity` in
    /// `hopr-transport-session`.
    pub num_evicted_surbs: usize,
    /// Fewest intermediate hops on the return path of any SURB the packet carried, or `None` if it
    /// carried none.
    ///
    /// Read off each SURB's Proof-of-Relay chain length (`hops + 1`), the same value the reply
    /// ticket is priced by, so it is the SURB creator's word rather than something this node checked.
    /// `Some(0)` means at least one SURB routes the reply straight back to its creator, with no first
    /// relayer to acknowledge it — and that acknowledgement is what a PIX share is decrypted with.
    pub min_return_path_hops: Option<u8>,
    /// First 4 bytes (big-endian) of the packet tag, set only for a packet that is not a reply on a SURB.
    pub forward_receipt_tag: Option<u32>,
}

/// An incoming packet with a payload intended for us.
pub struct IncomingFinalPacket {
    /// Packet tag.
    pub packet_tag: PacketTag,
    /// Offchain public key of the previous hop.
    pub previous_hop: OffchainPublicKey,
    /// Sender pseudonym.
    pub sender: HoprPseudonym,
    /// SURB this packet was a reply on, when it was one.
    ///
    /// `None` for a packet that was not sent using one of our SURBs. Surfaced because decoding
    /// already resolves the sender id to find the reply opener, so the id is known here and
    /// nowhere later.
    pub replied_on_surb: Option<HoprSurbId>,
    /// Plain text payload of the packet.
    pub plain_text: Bytes,
    /// Acknowledgement to be sent to the previous hop.
    pub ack_key: HalfKey,
    /// Miscellaneous information about the packet.
    pub info: AuxiliaryPacketInfo,
}

impl std::fmt::Debug for IncomingFinalPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingFinalPacket")
            .field("packet_tag", &self.packet_tag)
            .field("previous_hop", &self.previous_hop)
            .field("sender", &self.sender)
            .field("ack_key", &self.ack_key)
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

/// Incoming packet that must be forwarded.
pub struct IncomingForwardedPacket {
    /// Packet tag.
    pub packet_tag: PacketTag,
    /// Offchain public key of the previous hop.
    pub previous_hop: OffchainPublicKey,
    /// Offchain public key of the next hop.
    pub next_hop: OffchainPublicKey,
    /// Data to be forwarded to the next hop.
    pub data: Bytes,
    /// Challenge to be solved from the acknowledgement received from the next hop.
    pub ack_challenge: HalfKeyChallenge,
    /// Ticket to be acknowledged by solving the `ack_challenge`.
    pub received_ticket: UnacknowledgedTicket,
    /// Acknowledgement payload to be sent to the previous hop
    pub ack_key_prev_hop: HalfKey,
}

impl std::fmt::Debug for IncomingForwardedPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingForwardedPacket")
            .field("packet_tag", &self.packet_tag)
            .field("previous_hop", &self.previous_hop)
            .field("next_hop", &self.next_hop)
            .field("received_ticket", &self.received_ticket)
            .field("ack_challenge", &self.ack_challenge)
            .field("ack_key_prev_hop", &self.ack_key_prev_hop)
            .finish_non_exhaustive()
    }
}

/// Incoming packet that contains acknowledgements of delivered packets.
pub struct IncomingAcknowledgementPacket {
    /// Packet tag.
    pub packet_tag: PacketTag,
    /// Offchain public key of the previous hop which sent the acknowledgements.
    pub previous_hop: OffchainPublicKey,
    /// Unverified acknowledgements.
    pub received_acks: Vec<Acknowledgement>,
}

impl std::fmt::Debug for IncomingAcknowledgementPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IncomingAcknowledgementPacket")
            .field("packet_tag", &self.packet_tag)
            .field("previous_hop", &self.previous_hop)
            .field("received_acks", &self.received_acks)
            .finish()
    }
}

/// Incoming HOPR packet.
#[derive(Debug, strum::EnumTryAs)]
pub enum IncomingPacket {
    /// Packet is intended for us
    Final(Box<IncomingFinalPacket>),
    /// Packet must be forwarded
    Forwarded(Box<IncomingForwardedPacket>),
    /// The packet contains acknowledgements of delivered packets.
    Acknowledgement(Box<IncomingAcknowledgementPacket>),
}

impl IncomingPacket {
    /// Tag identifying the packet.
    pub fn packet_tag(&self) -> &PacketTag {
        match self {
            IncomingPacket::Final(f) => &f.packet_tag,
            IncomingPacket::Forwarded(f) => &f.packet_tag,
            IncomingPacket::Acknowledgement(f) => &f.packet_tag,
        }
    }

    /// Previous hop that sent us the packet.
    pub fn previous_hop(&self) -> &OffchainPublicKey {
        match self {
            IncomingPacket::Final(f) => &f.previous_hop,
            IncomingPacket::Forwarded(f) => &f.previous_hop,
            IncomingPacket::Acknowledgement(f) => &f.previous_hop,
        }
    }
}

/// Contains a SURB found in the SURB ring buffer via `SurbStore::find_surb`.
#[derive(Debug)]
pub struct FoundSurb {
    /// Complete sender ID of the SURB.
    pub sender_id: HoprSenderId,
    /// The SURB itself.
    pub surb: HoprSurb,
    /// Number of SURBs remaining in the ring buffer with the same pseudonym.
    pub remaining: usize,
}

/// What storing SURBs via `SurbStore::insert_surbs` did to the ring buffer.
///
/// The `evicted` count exists because an overflow is otherwise entirely silent: the buffer drops a
/// SURB to make room — a share-less one whenever there is one to drop — and the caller sees only that
/// the insert "succeeded". That count is the only local evidence that the sender is producing faster
/// than this side can hold. It does not say what the overflow cost, though. Under PIX a share reaches
/// the reconstructor only when its SURB is *used*, so an evicted share-bearing SURB takes its share
/// with it permanently, whereas a share-less one is only a lost return path. `evicted_shares` is the
/// exact number of shares lost to overflow, which is what tells routine share-less churn from a loss
/// that matters.
///
/// The `superseded` count is the other way SURBs leave the buffer: not capacity pressure, but a
/// change of SURB generation. It is kept apart from `evicted` so that the eviction summary and the
/// overflow log stay a statement about capacity, while a caller that must know what the store really
/// holds (the Exit's flow estimate) can add the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SurbInsertOutcome {
    /// Number of SURBs held for the pseudonym after the insert.
    pub retained: usize,
    /// Number of SURBs that left, or never entered, the buffer to make room during this insert:
    /// share-less ones first, oldest first, and the oldest share-bearing one only once none remain. A
    /// share-less SURB turned away because the buffer held nothing but shares counts as well.
    pub evicted: usize,
    /// Of [`evicted`](Self::evicted), how many carried a PIX share: the exact number of shares this
    /// insert lost to overflow, each of them for good. It is zero for as long as the buffer still has
    /// share-less SURBs to give up, and for every refused share-less newcomer.
    ///
    /// `evicted - evicted_shares` is the number of share-less SURBs dropped or refused, which cost a
    /// return path and nothing more.
    pub evicted_shares: usize,
    /// Number of SURBs the generation rule took out of play during this insert, which is not capacity
    /// pressure and so is not part of [`evicted`](Self::evicted):
    /// - on a **newer** generation, everything the buffer held (both tiers), cleared before the batch went in;
    /// - on an **older** generation, the batch itself, refused as a late or reordered leftover.
    ///
    /// The Entry advances the generation when a relayer is judged dead, precisely so that the Exit
    /// stops spending the SURBs it holds. Those SURBs are gone from the Exit's buffer all the same, and
    /// the Exit's flow estimate has to say so.
    pub superseded: usize,
}

/// The SURBs a pop discarded because their return path could no longer be paid for (their first relayer was
/// invalidated), as taken by `SurbStore::take_discarded_surbs`.
///
/// A pop discards rather than skips such a SURB, so it leaves the store without ever being handed out, and the
/// popping packet may find no SURB at all. Whoever tracks what the store holds (the Exit's flow estimate) has to
/// learn of these as well, or its level stays above the real one. They are told apart by what they cost, as
/// [`SurbInsertOutcome::evicted_shares`] is: a discarded share-bearing SURB takes its PIX share with it for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiscardedSurbs {
    /// Share-bearing SURBs discarded.
    pub shares: usize,
    /// Share-less SURBs discarded.
    pub plain: usize,
}

impl DiscardedSurbs {
    /// All SURBs discarded, whatever they carried.
    pub fn total(&self) -> usize {
        self.shares + self.plain
    }
}

/// What [`SurbStore::set_aside_relayer`](crate::SurbStore::set_aside_relayer) did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetAsideOutcome {
    /// No ring is marked for the relayer after the pass: no ring that holds SURBs through it also holds one through a
    /// relayer that is answering, and none was marked before. Nothing was removed and no ring refuses the relayer.
    Uncorroborated {
        /// How many rings (admitted and quarantine) hold SURBs through the relayer; zero if it has none at all.
        stock_rings: usize,
    },
    /// At least one ring is marked for the relayer (held or refused), so that it does not spend its SURBs.
    SetAside {
        /// What the pass removed, per pseudonym: the SURBs through the relayer in the rings that are corroborated,
        /// and the ones it held, for a refuse pass; to be booked by the caller. Empty for a hold pass.
        purged: Vec<(HoprPseudonym, DiscardedSurbs)>,
        /// What a hold pass moved into the rings' held sets, per pseudonym: kept aside, counted nowhere, and not to be
        /// booked. Empty for a refuse pass, and for a hold pass that found everything held already.
        held: Vec<(HoprPseudonym, DiscardedSurbs)>,
        /// How many rings are marked for the relayer after the pass: those it purged, and those marked by an earlier
        /// pass (a pass never clears a mark), some of which may hold none of its SURBs.
        marked_rings: usize,
        /// How many rings hold SURBs through the relayer and are *not* marked: no pass has found them corroborated.
        /// They keep the SURBs and use them.
        kept_rings: usize,
    },
}

/// What a pass of the store does with the SURBs of a relayer in a ring that is corroborated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetAsideStance {
    /// Keep them aside in the ring, unused and unbooked, until the relayer is taken back or given up.
    Hold,
    /// Drop them (they are returned for booking), and refuse the ones that arrive later.
    Refuse,
}

/// What `SurbStore::unsilence_relayer` put back into one ring: the SURBs that were held for the relayer there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReturnedSurbs {
    /// The pseudonym of the ring.
    pub pseudonym: HoprPseudonym,
    /// How many SURBs went back into service, share-bearing and share-less. Nothing was booked for them.
    pub counts: DiscardedSurbs,
    /// When the ring began to hold them.
    pub since: std::time::Instant,
}

/// A relayer set aside in the ring of one pseudonym, as reported by `SurbStore::set_aside_relayers`.
///
/// What tells a Session's Exit which relayers to name to its Entry, and since when: `since` is the instant of the pass
/// that marked the pseudonym's ring for the relayer, after it found SURBs of the pseudonym through it and held or
/// purged them. A later pass on the ring keeps it. It goes with the ring, or with the reinstatement of a relayer that
/// was held; after a reinstatement that follows a give-up the ring keeps naming the relayer for a while, with the same
/// instant, as a stance that refuses nothing (the Entry must not read the end of the notices as "the SURBs are back").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetAsideRelayer {
    /// The relayer that was set aside.
    pub relayer: hopr_crypto_packet::prelude::HoprKeyIdent,
    /// When the ring was marked for it in its current set-aside.
    pub since: std::time::Instant,
}

/// Determines the result of how an acknowledgement was resolved.
#[derive(Debug, strum::EnumTryAs)]
pub enum ResolvedAcknowledgement {
    /// The acknowledgement resulted in a winning ticket.
    RelayingWin(Box<RedeemableTicket>),
    /// The acknowledgement resulted in a losing ticket.
    RelayingLoss(ChannelId),
}
