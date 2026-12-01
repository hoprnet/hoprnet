//! This crate defines the Start sub-protocol used for HOPR Session initiation and management.
//!
//! The Start protocol is used to establish Session as described in HOPR
//! [`RFC-0012`](https://github.com/hoprnet/rfc/tree/main/rfcs/RFC-0012-session-start-protocol).
//! and is implemented via the [`StartProtocol`] enum.
//!
//! The protocol is defined via generic arguments `I` (for Session ID), `T` (for Session Target),
//! `C` (for Session capabilities) and `G` (for Session Stealth Address commitment representation).
//!
//! Per `RFC-0012`, the types `I` and `T` are serialized/deserialized to the CBOR binary format
//! (see [`RFC7049`](https://datatracker.ietf.org/doc/html/rfc7049)) and therefore must implement
//! `serde::Serialize + serde::Deserialize`.
//! The capability type `C` must be expressible as a single unsigned byte.
//!
//! The `G` type is used to represent the Session Stealth Address commitment representation.
//! It is typically a [`PixGroupRepr`](hopr_protocol_pix::PixGroupRepr)
//!
//! See [`StartProtocol`] docs for the protocol diagram.

/// Contains errors raised by the Start protocol.
pub mod errors;

use hopr_crypto_packet::prelude::HoprPacket;
use hopr_protocol_app::prelude::{ApplicationData, ReservedTag, Tag};
use hopr_protocol_pix::{MAX_POLYS_PER_SSA, SsaCommitment};

use crate::errors::StartProtocolError;

/// Challenge that identifies a Start initiation protocol message.
pub type StartChallenge = u64;

/// Lists all Start protocol error reasons.
#[repr(u8)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, strum::Display, strum::FromRepr)]
pub enum StartErrorReason {
    /// Unknown error.
    Unknown = 0,
    /// No more slots are available at the recipient.
    NoSlotsAvailable = 1,
    /// Recipient is busy.
    Busy = 2,
    /// The recipient requires incentivization or the incentivization parameters are not acceptable.
    UnacceptablePixParams = 3,
    /// The recipient does not serve this Session's target, or does not serve it on the offered
    /// terms.
    ///
    /// Distinct from [`UnacceptablePixParams`](Self::UnacceptablePixParams) because the two call for
    /// different responses: those parameters could be re-offered differently, whereas this target
    /// will not be served by this recipient however the request is phrased. Distinct from
    /// [`Busy`](Self::Busy) because that one is transient and worth retrying.
    TargetNotAdmitted = 4,
    /// The recipient cannot resume the Session under this pseudonym; open a new one under a fresh
    /// pseudonym.
    NotResumable = 5,
}

impl StartErrorReason {
    /// Whether repeating the same request cannot succeed.
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            Self::NotResumable | Self::UnacceptablePixParams | Self::TargetNotAdmitted
        )
    }
}

/// Identifies which entity a [`StartErrorType`] refers to.
///
/// During session establishment (before `SessionEstablished` is sent), errors
/// refer back to the initiation [`StartChallenge`]. After the session is
/// established, errors refer to the established session by its `SessionId`.
#[derive(Debug, Clone, PartialEq, Eq, strum::EnumDiscriminants)]
#[strum_discriminants(vis(pub))]
#[strum_discriminants(derive(strum::FromRepr, strum::EnumCount), repr(u8))]
pub enum ErrorIdentifier<I> {
    /// The error relates to a pending session initiation identified by this challenge.
    Challenge(StartChallenge),
    /// The error relates to an established session identified by this session ID.
    SessionId(I),
}

/// Error message in the Start protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartErrorType<I> {
    /// Identifies the session initiation or established session this error refers to.
    pub identifier: ErrorIdentifier<I>,
    /// The [reason](StartErrorReason) of this error.
    pub reason: StartErrorReason,
}

/// The session initiation message of the Start protocol.
///
/// ## Generic parameters
/// - `T` is the session target
/// - `C` are session capabilities
///
/// The `additional_data` are set dependent on the `capabilities`
/// or set to `0` to be ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartInitiation<T, C> {
    /// Random challenge for this initiation.
    pub challenge: StartChallenge,
    /// Target of the session, i.e., what should the other party do with the traffic.
    pub target: T,
    /// Requested capabilities of the session.
    ///
    /// This might also contain information required for the PIX protocol.
    pub capabilities: C,
    /// Additional options (might be `capabilities` dependent), ignored if `0`.
    ///
    /// The most significant 64 bits carry the negotiated options: when PIX is offered, the upper
    /// 32 bits of them are the [`PixParams`](hopr_protocol_pix::PixParams) word — see
    /// [`PixParams::into_additional_data`](hopr_protocol_pix::PixParams::into_additional_data) —
    /// and the lower 32 bits of them are the SURB balancer target.
    ///
    /// The least significant 64 bits are reserved: the lowest 32 carry the sender's session idle timeout in
    /// whole seconds (`0` if not announced), bit 32 asks the Exit for forward receipts (see
    /// [`StartProtocol::ForwardReceipts`]), and bit 33 marks an attempt to resume a Session (answered by
    /// [`StartProtocol::SessionResumed`]). Bits 34 to 63 stay reserved (for a resume secret, see hoprnet#8723).
    /// Senders set unused bits to `0` and receivers ignore them, so that they can be allocated later without
    /// breaking older decoders.
    pub additional_data: u128,
}

/// Message of the Start protocol that confirms the establishment of a session.
///
/// ## Generic parameters
/// `I` is for session identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartEstablished<I> {
    /// Challenge that was used in the [initiation message](StartInitiation) to establish correspondence.
    pub orig_challenge: StartChallenge,
    /// Session ID that was selected by the recipient.
    pub session_id: I,
}

/// Message of the Start protocol that confirms a takeover of a Session the Exit still held.
///
/// It is sent by an Exit only in answer to a resume attempt (see [`StartInitiation::additional_data`]),
/// in place of [`StartEstablished`], after the Exit took over a Session
/// it was still holding for the same pseudonym. The Entry then keeps its accounting state for the
/// pseudonym, numbers its stream from [`stream_base`](Self::stream_base) and expects the Exit's frames
/// to be numbered from it, so that the predecessor's frames are all below the base.
///
/// ## Generic parameters
/// `I` is for session identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartResumed<I> {
    /// Challenge that was used in the [initiation message](StartInitiation) to establish correspondence.
    pub orig_challenge: StartChallenge,
    /// Session ID that was selected by the recipient.
    pub session_id: I,
    /// First frame ID of the successor stream in both directions.
    pub stream_base: u32,
}

#[cfg_attr(doc, aquamarine::aquamarine)]
/// Lists all messages of the Start protocol for a session establishment.
///
/// ## Generic parameters
/// - `I` is the session identifier.
/// - `T` is the session target.
/// - `C` are session capabilities.
/// - `G` is the type of the commitment to the Session Stealth Address (SSA).
/// - `K` is the wire form of the proof of knowledge going with a client SSA commitment.
/// - `D` is the type of the deposit data carried in the Server's SSA commitment.
///
/// # Diagram of the protocol
/// ```mermaid
/// sequenceDiagram
///      Entry->>Exit: SessionInitiation (Challenge)
///      alt If Exit can accept a new session
///      Note right of Exit: SessionID [Pseudonym, Tag]
///      Exit->>Entry: SessionEstablished (Challenge, SessionID)
///      Note left of Entry: SessionID [Pseudonym, Tag]
///      Note over Entry,Exit: after a takeover of a held Session, to a resume attempt only, SessionResumed (Challenge, SessionID, StreamBase) replaces SessionEstablished
///      Exit->>Entry: SsaRequest (SessionID, SsaIndex, ServerCommitments)
///      Entry->>Exit: SsaCommit (SessionID, SsaIndex, CoeffIndex, PolyCoeffs)
///      Entry->>Exit: KeepAlive (SessionID)
///      Exit->>Entry: KeepAlive (SessionID)
///      Note over Entry,Exit: if the Entry set the receipts bit, ForwardReceipts (SessionID, Seq, Tags) from Exit to Entry
///      Note over Entry,Exit: Data
///      else If Exit cannot accept a new session
///      Exit->>Entry: SessionError (Challenge, Reason)
///      end
///      opt If Exit's answer does not arrive
///      Entry->>Exit: SessionInitiation (same Challenge), repeated
///      Exit->>Entry: SessionEstablished (Challenge, SessionID)
///      end
///      opt If initiation attempt times out
///      Note left of Entry: Failure
///      end
/// ```
#[derive(Debug, Clone, PartialEq, Eq, strum::EnumDiscriminants)]
#[strum_discriminants(vis(pub))]
#[strum_discriminants(derive(strum::FromRepr, strum::EnumCount))]
#[repr(u8)]
pub enum StartProtocol<I, T, C, G, K, D> {
    /// Request to initiate a new session.
    StartSession(StartInitiation<T, C>),
    /// Confirmation that a new session has been established by the counterparty.
    SessionEstablished(StartEstablished<I>),
    /// Client's message to fill Client commitments to establish a Session Stealth Address (SSA).
    SsaCommit(SsaClientCommitmentMessage<I, G, K>),
    /// Server-side commitment to Session Stealth Address (SSA).
    SsaRequest(SsaServerCommitmentMessage<I, G, D>),
    /// Counterparty could not establish a new session due to an error.
    SessionError(StartErrorType<I>),
    /// A ping message to keep the session alive.
    KeepAlive(KeepAliveMessage<I>),
    /// Receipts of the Session packets that reached the Exit.
    ForwardReceipts(ForwardReceiptsMessage<I>) = 6,
    /// Confirmation that the counterparty took over a Session it still held (see [`StartResumed`]).
    ///
    /// Sent only in answer to a resume attempt, in place of
    /// [`SessionEstablished`](StartProtocol::SessionEstablished).
    SessionResumed(StartResumed<I>) = 7,
}

/// Filling up the Client's commitment to the Session Stealth Address (SSA).
///
/// The generic argument `G` typically represents a [`PixGroupRepr`](hopr_protocol_pix::PixGroupRepr).
///
/// The overall Client's commitment to a single new SSA usually requires multiple messages, all
/// sharing the same [`SsaIndex`](hopr_protocol_pix::SsaIndex).
///
/// Each of these messages contains commitments to polynomial coefficients that all belong
/// to the same coefficient in each polynomial.
///
/// In practice every message carries `coefficient_index == 0`: PIX commits to each polynomial's
/// constant term and nothing else, so the constant-term pass *is* the whole commitment. The field
/// (and phase 2 of [`new_multiple`](Self::new_multiple), which now has nothing to emit) is retained
/// because the wire format still admits higher coefficient indices; a peer that sends them merely
/// wastes bandwidth, since the receiver ignores them.
///
/// See [`hopr_protocol_pix::SsaPartCommitment`] for why the non-constant coefficient commitments
/// were dropped and what that costs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsaClientCommitmentMessage<I, G, K> {
    /// Session ID.
    pub session_id: I,
    /// Index of the Session Stealth Address (SSA) that is being committed.
    pub ssa_index: hopr_protocol_pix::SsaIndex,
    /// Index of the polynomial coefficient that is being committed.
    ///
    /// Zero value indicates the polynomial constant term commitment, which when summed over
    /// all polynomials for a given [`SsaIndex`](hopr_protocol_pix::SsaIndex)
    /// results in the Client's SSA commitment.
    ///
    /// This is always zero in practice — see the type-level documentation.
    pub coefficient_index: u16,
    /// Proof that the Client knows the discrete logarithm of its SSA commitment.
    ///
    /// Present exactly when `coefficient_index == 0`: the commitment it opens is the *sum* of all
    /// constant terms, so it belongs with the messages that deliver them, and there is no
    /// separate presence flag on the wire — the coefficient index decides it. Every constant-term
    /// message carries it rather than only one, so no single lost packet can strand a cycle that
    /// would otherwise be recoverable, and the receiver keeps the first it sees.
    ///
    /// Without it the receiver cannot distinguish a genuine commitment from one crafted so the
    /// *combined* deposit key is known to the sender alone. See
    /// [`hopr_protocol_pix::SsaCommitmentProof`].
    pub commitment_proof: Option<K>,
    /// Contains the serialized coefficient commitments of multiple polynomials,
    /// all belonging to the same `coefficient_index` in each polynomial.
    ///
    /// This might not be the complete set yet and might require multiple messages to deliver
    /// the complete commitment to the given coefficient of all polynomials for the given SSA.
    pub coefficient_commitments: std::collections::HashMap<hopr_protocol_pix::PolynomialIndex, G>,
}

impl<I: serde::Serialize + Clone, G: Clone, K: Clone> SsaClientCommitmentMessage<I, G, K> {
    /// Uses given the `session_id` and an [`SsaCommitment`] that will be split across multiple messages.
    ///
    /// The returned messages are ordered by coefficient index, making sure the constant terms
    /// of the polynomials are delivered first.
    pub fn new_multiple<S: hopr_protocol_pix::PixSpec>(
        session_id: I,
        commitment: SsaCommitment<S, S::Pseudonym>,
    ) -> Result<Vec<Self>, StartProtocolError>
    where
        G: From<hopr_protocol_pix::PixGroupRepr<S>>,
        K: From<hopr_protocol_pix::SsaCommitmentProof<S>>,
    {
        let ssa_index = commitment.ssa_id.ssa_index();
        let commitment_proof = K::from(commitment.commitment_proof);

        // A single message can only carry a limited number of coefficient commitments so that the
        // resulting encoded message still fits within a HOPR packet payload. The commitments of a
        // single coefficient (across all polynomials) might therefore need to be split across
        // multiple messages. The encode layout this is derived from is documented on the helper.
        let SsaCommitChunking {
            max_commitments_per_message,
            max_constant_terms_per_message,
        } = StartProtocol::<I, (), (), G, K, ()>::ssa_commit_chunking(&session_id)?;

        // Group the transposed verifiers by coefficient index, each group sorted by polynomial
        // index. A `BTreeMap` keeps the coefficient order deterministic; the inner sort is what
        // lets a block of polynomials be addressed as the same slice range in every coefficient.
        let mut by_coefficient: std::collections::BTreeMap<u16, Vec<(hopr_protocol_pix::PolynomialIndex, G)>> =
            std::collections::BTreeMap::new();

        for (coefficient_index, coefficients) in commitment.verifiers {
            let entry = by_coefficient.entry(coefficient_index).or_default();
            for (poly_index, coefficient_commitment) in coefficients {
                entry.push((poly_index, G::from(coefficient_commitment)));
            }
        }
        for coefficients in by_coefficient.values_mut() {
            coefficients.sort_unstable_by_key(|(poly_index, _)| *poly_index);
        }

        let mut messages = Vec::new();
        let mut push_chunk = |coefficient_index: u16, chunk: &[(hopr_protocol_pix::PolynomialIndex, G)]| {
            messages.push(Self {
                session_id: session_id.clone(),
                ssa_index,
                coefficient_index,
                // Presence is decided by the coefficient index, matching what the decoder expects.
                commitment_proof: (coefficient_index == 0).then(|| commitment_proof.clone()),
                coefficient_commitments: chunk.iter().cloned().collect(),
            });
        };

        // Phase 1 — every polynomial's constant term, so the Exit can derive the SSA deposit
        // address as early as possible. This is the one coefficient that must be delivered across
        // *all* polynomials before anything else, because the address is their sum.
        let constant_terms = by_coefficient.remove(&0).unwrap_or_default();
        for chunk in constant_terms.chunks(max_constant_terms_per_message) {
            push_chunk(0, chunk);
        }

        // Phase 2 — any remaining coefficients, a block of polynomials at a time.
        //
        // Dead in practice: PIX commits to constant terms only, so `by_coefficient` is empty after
        // the `remove(&0)` above and this loop body never runs. It is kept because the wire format
        // still admits higher coefficient indices, and because the block-major layout is the
        // non-obvious part — emitting one polynomial's row at a time would waste most of each
        // packet, while walking coefficient-major would complete no polynomial until the very last
        // message.
        let num_polys = constant_terms
            .len()
            .max(by_coefficient.values().map(|c| c.len()).max().unwrap_or(0));
        for block_start in (0..num_polys).step_by(max_commitments_per_message) {
            for (&coefficient_index, coefficients) in &by_coefficient {
                if block_start >= coefficients.len() {
                    continue;
                }
                let block_end = (block_start + max_commitments_per_message).min(coefficients.len());
                push_chunk(coefficient_index, &coefficients[block_start..block_end]);
            }
        }

        Ok(messages)
    }
}

/// Inclusive run of polynomial indices, as carried by
/// [`SsaServerCommitmentMessage::missing`].
///
/// A run rather than a list of indices because commitment loss is chunk-shaped: the sender slices a
/// cycle's commitment into packet-sized slices of *consecutive* polynomial indices, so one lost
/// packet is one run of a couple of dozen, and a burst that never arrived at all is a single run.
pub type PolynomialRun = (hopr_protocol_pix::PolynomialIndex, hopr_protocol_pix::PolynomialIndex);

/// Sent by the Server either to deliver the commitment to new Session Stealth Addresses (SSAs), or
/// to ask for the parts of an earlier commitment it never received.
///
/// The first kind is typically sent right after the [`StartEstablished`] message if PIX capabilities
/// are indicated in the [`StartInitiation`] message and the Server accepts it, and then again every
/// time the Server needs the next batch of SSAs (with indices strictly greater than in the last
/// batch) to be committed to.
///
/// The second kind exists because the Client's answer to the first is not one message but hundreds,
/// and the Server can use none of it until every one of them has landed. It names the gaps in
/// [`missing`](Self::missing) and asks for nothing new; see there.
///
/// Exactly one of [`commitments`](Self::commitments) and [`missing`](Self::missing) is populated,
/// which is what makes the two kinds impossible to confuse — [`Self::new`] and [`Self::recommit`]
/// each build one of them, and both encoding and decoding refuse a message that is neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsaServerCommitmentMessage<I, G, D> {
    /// Session ID.
    pub session_id: I,
    /// Parameters of the PIX protocol the server requires, packed by
    /// [`PixParams::to_u32`](hopr_protocol_pix::PixParams::to_u32).
    pub params: u32,
    /// Per-SSA deposit/payment data, carried in CBOR as a single map keyed by the same
    /// [`SsaIndex`](hopr_protocol_pix::SsaIndex) as [`commitments`](Self::commitments).
    ///
    /// Empty on a retransmission request: it asks for no new SSA, and the deposit data of the cycles
    /// it names was delivered when they were first requested.
    pub deposit_data: std::collections::HashMap<hopr_protocol_pix::SsaIndex, D>,
    /// Server's serialized commitments to the SSAs, ordered by the SSA index.
    ///
    /// Empty on a retransmission request — see the type-level documentation.
    pub commitments: std::collections::BTreeMap<hopr_protocol_pix::SsaIndex, G>,
    /// Polynomial-index runs whose commitments the Server never received, per SSA.
    ///
    /// Empty on a request for new SSAs. Non-empty makes this a *retransmission* request: the Server
    /// is asking the Client to re-send the commitments it names for cycles it has already committed
    /// to, and nothing else. Nothing new is requested, no deposit follows, and the Client must not
    /// announce one — the deposit address of a cycle is fixed when it is first committed.
    ///
    /// The runs of one SSA are ascending and disjoint, which the decoder enforces: it makes the scope
    /// canonical, bounds the indices one request can name at the cycle's polynomial count, and lets
    /// the answer be assembled without deduplicating.
    pub missing: std::collections::BTreeMap<hopr_protocol_pix::SsaIndex, Vec<PolynomialRun>>,
}

impl<I, G, D> SsaServerCommitmentMessage<I, G, D> {
    /// Convenience constructor for creating a new `SsaServerCommitmentMessage`.
    pub fn new(
        session_id: I,
        params: hopr_protocol_pix::PixParams,
        commitments: impl IntoIterator<Item = (hopr_protocol_pix::SsaIndex, G)>,
        deposit_data: impl IntoIterator<Item = (hopr_protocol_pix::SsaIndex, D)>,
    ) -> Self {
        Self {
            session_id,
            params: params.to_u32(),
            deposit_data: deposit_data.into_iter().collect(),
            commitments: commitments.into_iter().collect(),
            missing: Default::default(),
        }
    }

    /// Asks the Client to re-send the commitments of polynomial runs the Server never received.
    ///
    /// A constructor of its own rather than a field to fill in, so the two request kinds cannot be
    /// mixed: this one carries no commitments and no deposit data, which is the invariant the codec
    /// enforces. `params` is echoed so the recipient can check the request against what was
    /// negotiated, exactly as it does for a request for new SSAs.
    ///
    /// The caller is responsible for keeping the runs of each SSA ascending and disjoint, and for
    /// naming no more of them than [`StartProtocol::max_missing_runs`] allows.
    pub fn recommit(
        session_id: I,
        params: hopr_protocol_pix::PixParams,
        missing: impl IntoIterator<Item = (hopr_protocol_pix::SsaIndex, Vec<PolynomialRun>)>,
    ) -> Self {
        Self {
            session_id,
            params: params.to_u32(),
            deposit_data: Default::default(),
            commitments: Default::default(),
            missing: missing.into_iter().collect(),
        }
    }

    /// Total number of polynomial runs this request names, across every SSA.
    ///
    /// The wire form is a flat table, so this — not the number of SSAs — is what has to fit a packet.
    pub fn missing_run_count(&self) -> usize {
        self.missing.values().map(Vec::len).sum()
    }

    /// The PIX dimensions this request was made under, and the curve suite they are dimensions of.
    ///
    /// Fails if the peer packed values outside the protocol ranges, or named a curve suite that does
    /// not exist. The name predates the suite and is kept because the callers read it for the
    /// dimensions; the suite rides along because both sides must agree on it too.
    pub fn dimensions(&self) -> errors::Result<hopr_protocol_pix::PixParams> {
        hopr_protocol_pix::PixParams::try_from_u32(self.params)
            .map_err(|error| StartProtocolError::ParseError(format!("ssa_req.params: {error}")))
    }
}

/// Keep-alive message for a Session with the identifier `T`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepAliveMessage<I> {
    /// Session ID.
    pub session_id: I,
    /// Additional flags that govern how the `additional_data` field is interpreted or 0.
    pub flags: KeepAliveFlags,
    /// Additional data (usually `flags` dependent), ignored if `0`.
    pub additional_data: u64,
}

/// The most tags a [`ForwardReceiptsMessage`] can carry.
pub const MAX_FORWARD_RECEIPT_TAGS: usize = 768;

/// Receipt of the Session packets that reached the Exit, sent by the Exit to the Entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardReceiptsMessage<I> {
    /// Session ID.
    pub session_id: I,
    /// Receipt number, starting at 1; the last interval it covers.
    pub seq: u32,
    /// The first interval it covers: it repeats the tags of `first_seq..=seq`, so that a lost receipt is covered.
    pub first_seq: u32,
    /// Tags of the packets received in those intervals, see `forward_receipt_tag` of the packet info.
    pub tags: Vec<u32>,
}

/// [Flags](KeepAliveFlag) that can be sent via the [`KeepAliveMessage`].
///
/// The flags can define the meaning of the `additional_data` field.
pub type KeepAliveFlags = flagset::FlagSet<KeepAliveFlag>;

flagset::flags! {
    /// Individual flags that can be set in a [`KeepAliveMessage`].
    pub enum KeepAliveFlag: u8 {
        /// The `additional_data` field contains load balancer target information.
        ///
        /// The value of `additional_data` represents the optimal number of SURBs that the
        /// Session Initiator wishes to maintain at the Session Recipient.
        ///
        /// Mutually exclusive with `BalancerState`.
        BalancerTarget = 0x01,
        /// The `additional_data` field contains load balancer state information.
        ///
        /// The value of `additional_data` represents the current number of SURBs
        /// that the Session Recipient estimates to have.
        ///
        /// Mutually exclusive with `BalancerTarget`.
        BalancerState = 0x02,
        /// The keep-alive was sent by an explicit ping, not by a SURB balancer.
        ///
        /// It gives `additional_data` no meaning of its own; any other flag set beside it keeps its
        /// meaning, but the keep-alive still does not count as a balancer's. A recipient must not read
        /// it as evidence that the sender runs a SURB balancer and refills SURBs: a sender without one
        /// can ping by hand, and an unflagged keep-alive cannot say so, because a balancer that does not
        /// announce its target sends those too.
        ///
        /// A node that predates this flag drops the bit when it decodes the message, and treats the
        /// ping as it always did.
        ManualPing = 0x04,
        /// Set-aside: alone, the keep-alive is a set-aside notice; beside [`BalancerState`](Self::BalancerState) it is
        /// the capability mark.
        ///
        /// **Notice.** The sender is setting the relayers it names aside: it keeps the SURBs of this Session through them
        /// aside for a hold, and names them from the start of the hold. `additional_data` holds two relayer key ids of 4
        /// bytes, big-endian: the first in the high half, the second in the low half. A notice for one relayer repeats it
        /// in both. If the relayer answers inside the hold the sender takes it back and stops naming it, and the kept SURBs
        /// are spent again; if not, it purges them when the hold ends and names the relayer to the end of the 45 s window.
        /// So a notice tells the Entry that the Exit is not spending the SURBs of this Session through those relayers, so
        /// the Entry need not have the Exit drop its whole stock (a SURB generation bump) for a relayer it judges dead; and
        /// notices that stop long before the window is over (and that the relayer was not named for the hold's cap plus
        /// a notice spacing after they began) tell it that the SURBs it treated as gone are being spent again: the
        /// sender takes a relayer back only once it has answered again for twice its silence threshold. A lost notice
        /// alone says nothing: an Entry that reads notices takes an absence as one only after 9 s, and believes a
        /// notice for 5 s after it arrived.
        ///
        /// **Capability mark.** Beside `BalancerState` the bit names nobody and `additional_data` stays the level: it
        /// only says that this replier sets silent first relayers aside and sends notices, so that the Entry can wait
        /// for one before it gives up the stock. Beside `BalancerTarget` the bit means nothing.
        ///
        /// The figure of `BalancerState` or `BalancerTarget` owns `additional_data`, so a keep-alive that carries one is
        /// never read as a notice ([`KeepAliveMessage::set_aside_relayers`]).
        ///
        /// A node that predates this flag drops the bit when it decodes the message and reads a keep-alive without
        /// flags (a notice), which it counts as a spent SURB and otherwise ignores, or the level report it is.
        SettingRelayersAside = 0x08,
    }
}

impl<I> KeepAliveMessage<I> {
    /// A set-aside notice for the relayers `first` and `second` (key ids), see [`KeepAliveFlag::SettingRelayersAside`].
    /// Pass the same id twice to name one relayer.
    pub fn set_aside_notice(session_id: I, first: u32, second: u32) -> Self {
        Self {
            session_id,
            flags: KeepAliveFlag::SettingRelayersAside.into(),
            additional_data: (u64::from(first) << 32) | u64::from(second),
        }
    }

    /// Whether this keep-alive is a level report that carries the capability mark: its sender sets silent first
    /// relayers aside and sends notices (see [`KeepAliveFlag::SettingRelayersAside`]).
    pub fn shows_set_aside_capability(&self) -> bool {
        self.flags.contains(KeepAliveFlag::SettingRelayersAside) && self.flags.contains(KeepAliveFlag::BalancerState)
    }

    /// The relayer key ids this keep-alive names as set aside, if it is a set-aside notice: it carries
    /// [`KeepAliveFlag::SettingRelayersAside`] and neither of the flags whose figure owns `additional_data`.
    pub fn set_aside_relayers(&self) -> Option<[u32; 2]> {
        (self.flags.contains(KeepAliveFlag::SettingRelayersAside)
            && !self.flags.contains(KeepAliveFlag::BalancerState)
            && !self.flags.contains(KeepAliveFlag::BalancerTarget))
        .then_some([(self.additional_data >> 32) as u32, self.additional_data as u32])
    }
}

impl<I: serde::Serialize> KeepAliveMessage<I> {
    /// Number of SURBs that fit alongside this message, including the application tag.
    pub fn max_surbs(&self) -> errors::Result<usize> {
        // Start header (version, discriminant, body length), flags, additional data and CBOR session ID.
        let message_len = 4 + size_of::<u8>() + size_of::<u64>() + serde_cbor_2::to_vec(&self.session_id)?.len();
        Ok(HoprPacket::max_surbs_with_message(Tag::SIZE + message_len))
    }
}

impl<I> From<I> for KeepAliveMessage<I> {
    fn from(value: I) -> Self {
        Self {
            session_id: value,
            flags: None.into(),
            additional_data: 0,
        }
    }
}

impl<I, T, C, G, K, D> StartProtocol<I, T, C, G, K, D> {
    /// Maximum size of the CBOR-serialized
    /// [`deposit_data`](SsaServerCommitmentMessage::deposit_data) map an
    /// [`SsaRequest`](StartProtocol::SsaRequest) message can carry.
    pub const MAX_DEPOSIT_DATA_SIZE: usize = ApplicationData::PAYLOAD_SIZE.saturating_sub(
        4 + size_of::<u32>()
            + size_of::<u16>()
            + size_of::<hopr_protocol_pix::SsaIndex>()
            + Self::PIX_COEFF_COMMITMENT_REPR_SIZE
            + size_of::<u16>()
            + 1,
    );
    /// Maximum number of SSAs that can be requested in a single SsaRequest message.
    pub const MAX_SSAS_PER_REQUEST: u16 = ((ApplicationData::PAYLOAD_SIZE - 13)
        / (size_of::<hopr_protocol_pix::SsaIndex>() + Self::PIX_COEFF_COMMITMENT_REPR_SIZE))
        as u16;
    /// Wire size of one [`missing`](SsaServerCommitmentMessage::missing) table entry: the SSA index
    /// it belongs to, then the run's inclusive first and last polynomial index.
    pub const MISSING_RUN_ENTRY_SIZE: usize =
        size_of::<hopr_protocol_pix::SsaIndex>() + 2 * size_of::<hopr_protocol_pix::PolynomialIndex>();
    /// Size of the PIX coefficient commitment representation in bytes.
    pub const PIX_COEFF_COMMITMENT_REPR_SIZE: usize = size_of::<G>();
    /// Size of the serialized client SSA commitment proof of knowledge in bytes.
    ///
    /// Carried only by constant-term `SsaCommit` messages, so it reduces the entry budget of those
    /// and of no others.
    pub const PIX_COMMITMENT_PROOF_SIZE: usize = size_of::<K>();
    /// Size of the Start protocol message header in bytes.
    pub const START_HEADER_SIZE: usize =
        size_of_val(&Self::START_PROTOCOL_MESSAGE_TAG) + size_of::<u8>() + size_of::<u16>();
    /// Fixed [`Tag`] of every protocol message.
    pub const START_PROTOCOL_MESSAGE_TAG: Tag = Tag::Reserved(ReservedTag::SessionStart as u64);
    /// Current version of the Start protocol.
    pub const START_PROTOCOL_VERSION: u8 = 0x04;

    /// How many commitment entries one [`SsaCommit`](StartProtocol::SsaCommit) message can carry,
    /// for each of the two delivery phases.
    ///
    /// This is the bound
    /// [`SsaClientCommitmentMessage::new_multiple`] chunks by, exposed so that a caller predicting
    /// the message count for a commitment does not have to restate the encode layout. Restating it
    /// is error-prone in a way that hides: the copy this replaced used `SsaIndex` (4 B) where an
    /// `SsaCommit` entry prefix is a `PolynomialIndex` (2 B), against a different fixed overhead,
    /// and agreed with the encoder only because the two mistakes floored to the same divisor at the
    /// dimensions it ran at.
    ///
    /// Takes the `session_id` itself rather than a precomputed length: its CBOR encoding is part of
    /// the layout, so leaving the caller to measure it is the same footgun one level up.
    pub fn ssa_commit_chunking(session_id: &I) -> Result<SsaCommitChunking, StartProtocolError>
    where
        I: serde::Serialize,
    {
        // A single message can only carry a limited number of coefficient commitments
        // so that the resulting encoded message still fits within a HOPR packet payload.
        // The commitments of a single coefficient (across all polynomials) might therefore
        // need to be split across multiple messages.
        //
        // The bound is derived from the actual SsaCommit encode layout:
        //   header:     version(1) + disc(1) + data_len(2) = 4
        //   fixed:      ssa_index(4) + coefficient_index(2) + poly_count(2) = 8
        //   proof:      PIX_COMMITMENT_PROOF_SIZE, constant-term messages only
        //   per-entry:  PolynomialIndex(2) + commitment_repr(PIX_COEFF_COMMITMENT_REPR_SIZE)
        //   trailer:    CBOR-encoded session_id
        let header_and_fixed: usize = 4 + 4 + 2 + 2; // header + ssa_index + coeff_index + num_polys
        let per_entry = size_of::<hopr_protocol_pix::PolynomialIndex>() + Self::PIX_COEFF_COMMITMENT_REPR_SIZE;
        // Compute the exact CBOR size of the session_id for this instantiation.
        let cbor_session_id_size = serde_cbor_2::to_vec(session_id)?.len();
        let budget = ApplicationData::PAYLOAD_SIZE.saturating_sub(header_and_fixed + cbor_session_id_size);

        Ok(SsaCommitChunking {
            max_commitments_per_message: (budget / per_entry).max(1),
            // Constant-term messages additionally carry the proof, so they fit fewer entries. Phase
            // 2 keeps the full budget, which is what the block size in `new_multiple` is aligned to;
            // only phase 1 pays for the proof, costing a handful of extra messages per cycle.
            max_constant_terms_per_message: (budget.saturating_sub(Self::PIX_COMMITMENT_PROOF_SIZE) / per_entry).max(1),
        })
    }

    /// How many [`missing`](SsaServerCommitmentMessage::missing) runs one retransmission request can
    /// carry.
    ///
    /// Exposed for the same reason as [`ssa_commit_chunking`](Self::ssa_commit_chunking): the caller
    /// choosing the scope must not restate the encode layout, because a copy that drifts either
    /// overflows a packet or silently under-reports what is missing. It takes the `session_id`
    /// itself rather than a length, since the id's CBOR encoding is part of that layout.
    ///
    /// Derived against a request built by [`SsaServerCommitmentMessage::recommit`], which carries no
    /// commitments and an empty `deposit_data` map:
    ///
    /// ```text
    ///   header:    version(1) + disc(1) + data_len(2) = 4
    ///   fixed:     params(4) + empty CBOR map(1) + num_commitments(2) + num_missing_runs(2) = 9
    ///   per-entry: MISSING_RUN_ENTRY_SIZE
    ///   trailer:   CBOR-encoded session_id
    /// ```
    ///
    /// At least one, so a caller can always ask for something: a budget that rounded to zero would
    /// leave a repairable cycle with no way to be repaired.
    pub fn max_missing_runs(session_id: &I) -> Result<usize, StartProtocolError>
    where
        I: serde::Serialize,
    {
        let header_and_fixed: usize = 4 + size_of::<u32>() + 1 + size_of::<u16>() + size_of::<u16>();
        let cbor_session_id_size = serde_cbor_2::to_vec(session_id)?.len();
        let budget = ApplicationData::PAYLOAD_SIZE.saturating_sub(header_and_fixed + cbor_session_id_size);

        Ok((budget / Self::MISSING_RUN_ENTRY_SIZE).max(1))
    }
}

/// How many commitment entries one `SsaCommit` message can carry, per delivery phase.
///
/// Returned by [`StartProtocol::ssa_commit_chunking`]. The two are easy to confuse and differ only
/// by the proof of knowledge, so they are named rather than returned as a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SsaCommitChunking {
    /// Phase 2 — higher-coefficient messages, which get the full entry budget.
    pub max_commitments_per_message: usize,
    /// Phase 1 — constant-term messages, which also carry the proof of knowledge and so fit fewer.
    pub max_constant_terms_per_message: usize,
}

impl<I, T, C, G, K, D> StartProtocol<I, T, C, G, K, D>
where
    I: serde::Serialize,
    T: serde::Serialize,
    C: Into<u8>,
    G: AsRef<[u8]>,
    K: AsRef<[u8]>,
    D: serde::Serialize,
{
    /// Tries to encode the message into binary format and [`Tag`]
    pub fn encode(self) -> errors::Result<(Tag, Box<[u8]>)> {
        let mut out = Vec::with_capacity(ApplicationData::PAYLOAD_SIZE);
        out.push(Self::START_PROTOCOL_VERSION);
        out.push(StartProtocolDiscriminants::from(&self) as u8);

        let mut data = Vec::with_capacity(ApplicationData::PAYLOAD_SIZE - 2);
        match self {
            StartProtocol::StartSession(init) => {
                data.extend_from_slice(&init.challenge.to_be_bytes());
                data.push(init.capabilities.into());
                data.extend_from_slice(&init.additional_data.to_be_bytes());
                let target = serde_cbor_2::to_vec(&init.target)?;
                data.extend_from_slice(&target);
            }
            StartProtocol::SessionEstablished(est) => {
                data.extend_from_slice(&est.orig_challenge.to_be_bytes());
                let session_id = serde_cbor_2::to_vec(&est.session_id)?;
                data.extend(session_id);
            }
            StartProtocol::SessionResumed(res) => {
                data.extend_from_slice(&res.orig_challenge.to_be_bytes());
                data.extend_from_slice(&res.stream_base.to_be_bytes());
                let session_id = serde_cbor_2::to_vec(&res.session_id)?;
                data.extend(session_id);
            }
            StartProtocol::SessionError(err) => {
                match err.identifier {
                    ErrorIdentifier::Challenge(challenge) => {
                        data.push(ErrorIdentifierDiscriminants::Challenge as u8);
                        data.extend_from_slice(&challenge.to_be_bytes());
                    }
                    ErrorIdentifier::SessionId(id) => {
                        data.push(ErrorIdentifierDiscriminants::SessionId as u8);
                        let id_bytes = serde_cbor_2::to_vec(&id)?;
                        data.extend(id_bytes);
                    }
                }
                data.push(err.reason as u8);
            }
            StartProtocol::KeepAlive(ping) => {
                data.push(ping.flags.bits());
                data.extend_from_slice(&ping.additional_data.to_be_bytes());
                let session_id = serde_cbor_2::to_vec(&ping.session_id)?;
                data.extend(session_id);
            }
            StartProtocol::ForwardReceipts(receipts) => {
                if receipts.tags.len() > MAX_FORWARD_RECEIPT_TAGS {
                    return Err(StartProtocolError::ParseError("fr.too_many_tags".into()));
                }
                if receipts.first_seq > receipts.seq {
                    return Err(StartProtocolError::ParseError("fr.first_seq".into()));
                }
                data.extend_from_slice(&receipts.seq.to_be_bytes());
                data.extend_from_slice(&receipts.first_seq.to_be_bytes());
                data.extend_from_slice(&(receipts.tags.len() as u16).to_be_bytes());
                for tag in &receipts.tags {
                    data.extend_from_slice(&tag.to_be_bytes());
                }
                data.extend(serde_cbor_2::to_vec(&receipts.session_id)?);
            }
            StartProtocol::SsaCommit(commit) => {
                data.extend_from_slice(&commit.ssa_index.get().to_be_bytes());
                data.extend_from_slice(&commit.coefficient_index.to_be_bytes());

                let num_polys = commit.coefficient_commitments.len() as hopr_protocol_pix::PolynomialIndex;
                data.extend_from_slice(&num_polys.to_be_bytes());

                // The proof goes immediately after the fixed prefix, and only on constant-term
                // messages. Its presence is implied by `coefficient_index == 0` rather than by a
                // flag, so the two must agree — a mismatch would desynchronise the decoder.
                match (commit.coefficient_index, &commit.commitment_proof) {
                    (0, Some(proof)) => {
                        let proof = proof.as_ref();
                        if proof.len() != Self::PIX_COMMITMENT_PROOF_SIZE {
                            return Err(StartProtocolError::ParseError("commitment_proof_size".into()));
                        }
                        data.extend_from_slice(proof);
                    }
                    (0, None) => return Err(StartProtocolError::ParseError("missing commitment_proof".into())),
                    (_, Some(_)) => {
                        return Err(StartProtocolError::ParseError(
                            "commitment_proof on a non-constant term".into(),
                        ));
                    }
                    (_, None) => {}
                }

                let session_id = serde_cbor_2::to_vec(&commit.session_id)?;
                let total_coeff_commit_len = (size_of::<hopr_protocol_pix::PolynomialIndex>()
                    + Self::PIX_COEFF_COMMITMENT_REPR_SIZE)
                    * commit.coefficient_commitments.len();

                // Remaining payload budget: the final `out` buffer contains
                // version (1) + disc (1) + data_len (2) + data contents = 4 + data.len(),
                // which must fit within PAYLOAD_SIZE.  Check using explicit arithmetic
                // rather than Vec::spare_capacity_mut() which reflects pre-allocation.
                let avail_space = ApplicationData::PAYLOAD_SIZE.saturating_sub(4 + data.len() + session_id.len());
                if commit.coefficient_commitments.is_empty() || total_coeff_commit_len > avail_space {
                    return Err(StartProtocolError::NumberOfCommitments);
                }

                for (index, commitment) in commit.coefficient_commitments {
                    let commitment_repr = commitment.as_ref();
                    if commitment_repr.len() != Self::PIX_COEFF_COMMITMENT_REPR_SIZE {
                        return Err(StartProtocolError::ParseError("commitment_repr_size".into()));
                    }

                    // Prepending 16-bit representation of the polynomial index
                    // will possibly consume less space than putting an entire 1024-bit bitmap
                    // of polynomials present in each message (assuming 1024 polynomials per SSA).
                    data.extend_from_slice(&index.to_be_bytes());
                    data.extend_from_slice(commitment_repr);
                }

                data.extend(session_id);
            }
            StartProtocol::SsaRequest(req) => {
                // A request either asks for new SSAs or asks for pieces of ones already committed
                // to, never both and never neither. Refusing the other two combinations here is what
                // lets the recipient tell the two kinds apart by looking at one field, and stops a
                // retransmission request from carrying an index nothing asked for.
                //
                // Deposit data goes with SSAs being requested, so a retransmission carries none of
                // it either. Both rules are enforced on the way out as well as on the way in, so a
                // message this side is willing to build is one the peer is willing to read.
                let num_missing_runs = req.missing_run_count();
                if req.commitments.is_empty() == (num_missing_runs == 0) {
                    return Err(StartProtocolError::NumberOfCommitments);
                }
                if num_missing_runs > 0 && !req.deposit_data.is_empty() {
                    return Err(StartProtocolError::ParseError(
                        "deposit_data on a retransmission request".into(),
                    ));
                }

                data.extend_from_slice(&req.params.to_be_bytes());

                let deposit_data =
                    serde_cbor_2::to_vec(&req.deposit_data.iter().collect::<std::collections::BTreeMap<_, _>>())?;

                if deposit_data.len() > Self::MAX_DEPOSIT_DATA_SIZE {
                    return Err(StartProtocolError::DepositDataTooLarge {
                        size: deposit_data.len(),
                        max: Self::MAX_DEPOSIT_DATA_SIZE,
                    });
                }

                data.extend_from_slice(&deposit_data);

                let num_commitments = req.commitments.len() as u16;
                data.extend_from_slice(&num_commitments.to_be_bytes());

                let session_id = serde_cbor_2::to_vec(&req.session_id)?;

                let required_size = (size_of::<hopr_protocol_pix::SsaIndex>() + Self::PIX_COEFF_COMMITMENT_REPR_SIZE)
                    * req.commitments.len()
                    + size_of::<u16>()
                    + Self::MISSING_RUN_ENTRY_SIZE * num_missing_runs;

                // Remaining payload budget: the final `out` buffer contains
                // version (1) + disc (1) + data_len (2) + data contents = 4 + data.len(),
                // which must fit within PAYLOAD_SIZE.  Check using explicit arithmetic
                // rather than Vec::spare_capacity_mut() which reflects pre-allocation.
                //
                // `data` already holds the serialized deposit data, so a `D` that passed
                // `MAX_DEPOSIT_DATA_SIZE` above still narrows this budget: past a certain size it
                // is the commitment count that has to give way, which is what this reports.
                //
                // Covers the run table as well, which is also what makes the `as u16` cast below
                // safe: a count that could not be represented could not have fitted the payload.
                let avail_space = ApplicationData::PAYLOAD_SIZE.saturating_sub(4 + data.len() + session_id.len());
                if required_size > avail_space {
                    return Err(StartProtocolError::NumberOfCommitments);
                }

                for (ssa_index, commitment) in req.commitments {
                    let commitment_repr = commitment.as_ref();
                    if commitment_repr.len() != Self::PIX_COEFF_COMMITMENT_REPR_SIZE {
                        return Err(StartProtocolError::ParseError("commitment_repr_size".into()));
                    }

                    data.extend_from_slice(&ssa_index.get().to_be_bytes());
                    data.extend_from_slice(commitment_repr);
                }

                data.extend_from_slice(&(num_missing_runs as u16).to_be_bytes());
                for (ssa_index, runs) in req.missing {
                    for (first, last) in runs {
                        // Ascending and disjoint is the decoder's rule, and an inverted run names
                        // nothing at all, so an encoder must not be able to emit one.
                        if first > last {
                            return Err(StartProtocolError::ParseError("missing_run_is_inverted".into()));
                        }
                        data.extend_from_slice(&ssa_index.get().to_be_bytes());
                        data.extend_from_slice(&first.to_be_bytes());
                        data.extend_from_slice(&last.to_be_bytes());
                    }
                }

                data.extend(session_id);
            }
        }

        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend(data);

        Ok((Self::START_PROTOCOL_MESSAGE_TAG, out.into_boxed_slice()))
    }
}

/// Reads the per-SSA deposit data map, refusing one that announces more entries than a request can
/// carry.
fn decode_deposit_data<'de, D, De>(
    deserializer: De,
    max_entries: usize,
) -> Result<std::collections::HashMap<hopr_protocol_pix::SsaIndex, D>, De::Error>
where
    D: serde::Deserialize<'de>,
    De: serde::Deserializer<'de>,
{
    struct BoundedMap<D> {
        max_entries: usize,
        _deposit_data: std::marker::PhantomData<D>,
    }

    impl<'de, D: serde::Deserialize<'de>> serde::de::Visitor<'de> for BoundedMap<D> {
        type Value = std::collections::HashMap<hopr_protocol_pix::SsaIndex, D>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "at most {} per-SSA deposit data entries", self.max_entries)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            if let Some(declared) = map.size_hint()
                && declared > self.max_entries
            {
                return Err(serde::de::Error::invalid_length(declared, &self));
            }

            // Safe to trust now: whatever it says is at or below the bound.
            let mut out = std::collections::HashMap::with_capacity(map.size_hint().unwrap_or(0));
            // Counted as they arrive, not by what the map ends up holding: repeating one key
            // overwrites in place, so `out.len()` would sit at one however many entries followed.
            let mut entries = 0;
            while let Some((ssa_index, data)) = map.next_entry()? {
                entries += 1;
                if entries > self.max_entries {
                    return Err(serde::de::Error::invalid_length(entries, &self));
                }
                out.insert(ssa_index, data);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(BoundedMap {
        max_entries,
        _deposit_data: std::marker::PhantomData,
    })
}

impl<I, T, C, G, K, D> StartProtocol<I, T, C, G, K, D>
where
    I: for<'de> serde::Deserialize<'de>,
    T: for<'de> serde::Deserialize<'de>,
    C: TryFrom<u8>,
    G: for<'a> TryFrom<&'a [u8]>,
    K: for<'a> TryFrom<&'a [u8]>,
    D: for<'de> serde::Deserialize<'de>,
{
    /// Tries to decode the message from the binary representation and [`Tag`].
    ///
    /// The `tag` must be currently [`START_PROTOCOL_MESSAGE_TAG`](Self::START_PROTOCOL_MESSAGE_TAG)
    /// and version [`START_PROTOCOL_VERSION`](Self::START_PROTOCOL_VERSION).
    pub fn decode(tag: Tag, data: &[u8]) -> errors::Result<Self> {
        if tag != Self::START_PROTOCOL_MESSAGE_TAG {
            return Err(StartProtocolError::UnknownTag);
        }

        if data.len() < 5 {
            return Err(StartProtocolError::InvalidLength);
        }

        if data[0] != Self::START_PROTOCOL_VERSION {
            return Err(StartProtocolError::InvalidVersion);
        }

        let disc = data[1];
        let len = u16::from_be_bytes(
            data[2..4]
                .try_into()
                .map_err(|_| StartProtocolError::ParseError("len".into()))?,
        ) as usize;
        let data_offset = 2 + size_of::<u16>();

        if data.len() != data_offset + len {
            return Err(StartProtocolError::InvalidLength);
        }
        let body = &data[data_offset..data_offset + len];

        Ok(
            match StartProtocolDiscriminants::from_repr(disc).ok_or(StartProtocolError::UnknownMessage)? {
                StartProtocolDiscriminants::StartSession => {
                    if body.len() < size_of::<StartChallenge>() + 1 + size_of::<u128>() {
                        return Err(StartProtocolError::InvalidLength);
                    }

                    StartProtocol::StartSession(StartInitiation {
                        challenge: StartChallenge::from_be_bytes(
                            body[..size_of::<StartChallenge>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("init.challenge".into()))?,
                        ),
                        capabilities: body[size_of::<StartChallenge>()]
                            .try_into()
                            .map_err(|_| StartProtocolError::ParseError("init.capabilities".into()))?,
                        additional_data: u128::from_be_bytes(
                            body[size_of::<StartChallenge>() + 1..size_of::<StartChallenge>() + 1 + size_of::<u128>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("init.additional_data".into()))?,
                        ),
                        target: serde_cbor_2::from_slice(&body[size_of::<StartChallenge>() + 1 + size_of::<u128>()..])?,
                    })
                }
                StartProtocolDiscriminants::SessionEstablished => {
                    if body.len() < size_of::<StartChallenge>() {
                        return Err(StartProtocolError::InvalidLength);
                    }
                    StartProtocol::SessionEstablished(StartEstablished {
                        orig_challenge: StartChallenge::from_be_bytes(
                            body[..size_of::<StartChallenge>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("est.challenge".into()))?,
                        ),
                        session_id: serde_cbor_2::from_slice(&body[size_of::<StartChallenge>()..])?,
                    })
                }
                StartProtocolDiscriminants::SessionResumed => {
                    if body.len() < size_of::<StartChallenge>() + size_of::<u32>() {
                        return Err(StartProtocolError::InvalidLength);
                    }
                    let base_start = size_of::<StartChallenge>();
                    let id_start = base_start + size_of::<u32>();
                    StartProtocol::SessionResumed(StartResumed {
                        orig_challenge: StartChallenge::from_be_bytes(
                            body[..base_start]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("res.challenge".into()))?,
                        ),
                        stream_base: u32::from_be_bytes(
                            body[base_start..id_start]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("res.stream_base".into()))?,
                        ),
                        session_id: serde_cbor_2::from_slice(&body[id_start..])?,
                    })
                }
                StartProtocolDiscriminants::SessionError => {
                    if body.is_empty() {
                        return Err(StartProtocolError::InvalidLength);
                    }
                    let (identifier, reason_start) = match ErrorIdentifierDiscriminants::from_repr(body[0])
                        .ok_or(StartProtocolError::ParseError("err.identifier_tag".into()))?
                    {
                        ErrorIdentifierDiscriminants::Challenge => {
                            if body.len() < 1 + size_of::<StartChallenge>() + 1 {
                                return Err(StartProtocolError::InvalidLength);
                            }
                            let challenge = StartChallenge::from_be_bytes(
                                body[1..1 + size_of::<StartChallenge>()]
                                    .try_into()
                                    .map_err(|_| StartProtocolError::ParseError("err.challenge".into()))?,
                            );
                            (ErrorIdentifier::Challenge(challenge), 1 + size_of::<StartChallenge>())
                        }
                        ErrorIdentifierDiscriminants::SessionId => {
                            if body.len() < 2 {
                                return Err(StartProtocolError::InvalidLength);
                            }
                            // Reason byte is the last byte; CBOR session_id is everything
                            // between the tag byte and the reason.
                            let reason_start = body.len().saturating_sub(1);
                            let session_id: I = serde_cbor_2::from_slice(&body[1..reason_start])?;
                            (ErrorIdentifier::SessionId(session_id), reason_start)
                        }
                    };
                    StartProtocol::SessionError(StartErrorType {
                        identifier,
                        // An unrecognized reason is read as [`StartErrorReason::Unknown`] rather
                        // than failing the message, which is the whole purpose of that variant.
                        // The alternative loses the error entirely: a peer that added a reason this
                        // build predates would have its `SessionError` rejected as malformed, and
                        // the Session it was closing would die on a timeout instead of being
                        // reported. Refusing to parse tells this node *less* than reading the byte
                        // it does not recognize as "some reason", so a reason may be added without
                        // a protocol version bump.
                        reason: StartErrorReason::from_repr(body[reason_start]).unwrap_or(StartErrorReason::Unknown),
                    })
                }
                StartProtocolDiscriminants::ForwardReceipts => {
                    const PREFIX: usize = 2 * size_of::<u32>() + size_of::<u16>();
                    if body.len() < PREFIX {
                        return Err(StartProtocolError::InvalidLength);
                    }
                    let seq = u32::from_be_bytes(body[..4].try_into().map_err(|_| StartProtocolError::InvalidLength)?);
                    let first_seq =
                        u32::from_be_bytes(body[4..8].try_into().map_err(|_| StartProtocolError::InvalidLength)?);
                    if first_seq > seq {
                        return Err(StartProtocolError::ParseError("fr.first_seq".into()));
                    }
                    let count = u16::from_be_bytes(
                        body[8..PREFIX]
                            .try_into()
                            .map_err(|_| StartProtocolError::InvalidLength)?,
                    ) as usize;
                    if count > MAX_FORWARD_RECEIPT_TAGS {
                        return Err(StartProtocolError::ParseError("fr.too_many_tags".into()));
                    }
                    // One byte at least is left for the CBOR session id
                    let ids_end = PREFIX + count * size_of::<u32>();
                    if body.len() <= ids_end {
                        return Err(StartProtocolError::InvalidLength);
                    }
                    StartProtocol::ForwardReceipts(ForwardReceiptsMessage {
                        seq,
                        first_seq,
                        tags: body[PREFIX..ids_end]
                            .as_chunks::<{ size_of::<u32>() }>()
                            .0
                            .iter()
                            .map(|c| u32::from_be_bytes(*c))
                            .collect(),
                        session_id: serde_cbor_2::from_slice(&body[ids_end..])?,
                    })
                }
                StartProtocolDiscriminants::KeepAlive => {
                    if body.len() < 1 + size_of::<u64>() {
                        return Err(StartProtocolError::InvalidLength);
                    }

                    StartProtocol::KeepAlive(KeepAliveMessage {
                        // Unknown bits are dropped rather than failing the message, for the same
                        // reason [`StartErrorReason::Unknown`] exists above: a peer that sets a flag
                        // this build predates would otherwise have its whole keep-alive rejected as
                        // malformed, and a keep-alive is not a message a Session can afford to lose.
                        // It carries the Exit's SURB level to the Entry's balancer, it is what keeps
                        // an otherwise silent Session alive, and on a PIX Session it is one packet of
                        // the service the Entry's successor gate prices — the gate that decides
                        // whether the next deposit is admitted at all. Refusing to parse tells this
                        // node *less* than reading the bits it does recognize, so a flag may be added
                        // without a protocol version bump.
                        //
                        // Truncating is safe because the flags only ever *select* a meaning for
                        // `additional_data`, and every handler tests for the bit it acts on rather
                        // than matching the set as a whole. An unknown bit therefore selects no
                        // behaviour, which is what an older node should do with a meaning it has
                        // never heard of.
                        flags: KeepAliveFlags::new_truncated(body[0]),
                        additional_data: u64::from_be_bytes(
                            body[1..1 + size_of::<u64>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("ka.additional_data".into()))?,
                        ),
                        session_id: serde_cbor_2::from_slice(&body[1 + size_of::<u64>()..])?,
                    })
                }
                StartProtocolDiscriminants::SsaCommit => {
                    if body.len()
                        <= size_of::<hopr_protocol_pix::SsaIndex>()
                            + size_of::<hopr_protocol_pix::CoefficientIndex>()
                            + 2 * size_of::<hopr_protocol_pix::PolynomialIndex>()
                            + Self::PIX_COEFF_COMMITMENT_REPR_SIZE
                    {
                        return Err(StartProtocolError::InvalidLength);
                    }

                    let ssa: hopr_protocol_pix::SsaIndex = hopr_protocol_pix::RawSsaIndex::from_be_bytes(
                        body[..size_of::<hopr_protocol_pix::SsaIndex>()]
                            .try_into()
                            .map_err(|_| StartProtocolError::ParseError("ssa_index".into()))?,
                    )
                    .try_into()
                    .map_err(|_| StartProtocolError::ParseError("ssa_index is 0".into()))?;
                    let coefficient_index = hopr_protocol_pix::CoefficientIndex::from_be_bytes(
                        body[size_of::<hopr_protocol_pix::SsaIndex>()
                            ..size_of::<hopr_protocol_pix::SsaIndex>()
                                + size_of::<hopr_protocol_pix::CoefficientIndex>()]
                            .try_into()
                            .map_err(|_| StartProtocolError::ParseError("coefficient_index".into()))?,
                    );
                    let num_polys =
                        hopr_protocol_pix::PolynomialIndex::from_be_bytes(
                            body[size_of::<hopr_protocol_pix::SsaIndex>()
                                + size_of::<hopr_protocol_pix::CoefficientIndex>()
                                ..size_of::<hopr_protocol_pix::SsaIndex>()
                                    + size_of::<hopr_protocol_pix::CoefficientIndex>()
                                    + size_of::<hopr_protocol_pix::PolynomialIndex>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("polynomial_index".into()))?,
                        );
                    if num_polys == 0 || num_polys > MAX_POLYS_PER_SSA {
                        return Err(StartProtocolError::NumberOfCommitments);
                    }

                    let mut fixed_prefix_size = size_of::<hopr_protocol_pix::SsaIndex>()
                        + size_of::<hopr_protocol_pix::CoefficientIndex>()
                        + size_of::<hopr_protocol_pix::PolynomialIndex>();

                    // The proof sits right after the fixed prefix on constant-term messages only,
                    // with no presence flag — the coefficient index is what says whether it is
                    // there, so the encoder is required to keep the two in agreement.
                    let commitment_proof = if coefficient_index == 0 {
                        if body.len() <= fixed_prefix_size + Self::PIX_COMMITMENT_PROOF_SIZE {
                            return Err(StartProtocolError::InvalidLength);
                        }
                        let proof =
                            K::try_from(&body[fixed_prefix_size..fixed_prefix_size + Self::PIX_COMMITMENT_PROOF_SIZE])
                                .map_err(|_| StartProtocolError::ParseError("commitment_proof".into()))?;
                        fixed_prefix_size += Self::PIX_COMMITMENT_PROOF_SIZE;
                        Some(proof)
                    } else {
                        None
                    };

                    let mut coefficient_commitments = {
                        // Derive the maximum number of polynomial entries this packet
                        // can carry from the same per-entry constraints as the encoder
                        // (see `new_multiple`).  Enforce it before allocating, so
                        // unreasonably large `num_polys` values that pass the
                        // `MAX_POLYS_PER_SSA` guard are still caught by the wire limit.
                        let per_entry =
                            size_of::<hopr_protocol_pix::PolynomialIndex>() + Self::PIX_COEFF_COMMITMENT_REPR_SIZE;
                        // Availability: remaining body after the fixed prefix fields
                        // (ssa_index + coefficient_index + num_polys), reserving at
                        // least one byte for the trailing CBOR session_id.
                        let avail = body.len().saturating_sub(fixed_prefix_size);
                        let max_by_payload = avail.saturating_sub(1) / per_entry;
                        if num_polys as usize > max_by_payload {
                            return Err(StartProtocolError::NumberOfCommitments);
                        }
                        std::collections::HashMap::with_capacity(num_polys as usize)
                    };
                    let mut next_offset = fixed_prefix_size;
                    for _ in 0..num_polys {
                        // Still needs to be space left for Session ID at the end of commitments
                        if body.len()
                            <= next_offset
                                + size_of::<hopr_protocol_pix::PolynomialIndex>()
                                + Self::PIX_COEFF_COMMITMENT_REPR_SIZE
                        {
                            return Err(StartProtocolError::InvalidLength);
                        }

                        let index = hopr_protocol_pix::PolynomialIndex::from_be_bytes(
                            body[next_offset..next_offset + size_of::<hopr_protocol_pix::PolynomialIndex>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("polynomial_index".into()))?,
                        );
                        next_offset += size_of::<hopr_protocol_pix::PolynomialIndex>();

                        let commitment =
                            G::try_from(&body[next_offset..next_offset + Self::PIX_COEFF_COMMITMENT_REPR_SIZE])
                                .map_err(|_| StartProtocolError::ParseError("commitment".into()))?;
                        next_offset += Self::PIX_COEFF_COMMITMENT_REPR_SIZE;

                        if coefficient_commitments.insert(index, commitment).is_some() {
                            return Err(StartProtocolError::DuplicateCommitment);
                        }
                    }

                    StartProtocol::SsaCommit(SsaClientCommitmentMessage {
                        session_id: serde_cbor_2::from_slice(&body[next_offset..])?,
                        ssa_index: ssa,
                        coefficient_index,
                        commitment_proof,
                        coefficient_commitments,
                    })
                }
                StartProtocolDiscriminants::SsaRequest => {
                    if body.len() <= size_of::<u32>() + 1 {
                        return Err(StartProtocolError::InvalidLength);
                    }

                    let params = u32::from_be_bytes(
                        body[..size_of::<u32>()]
                            .try_into()
                            .map_err(|_| StartProtocolError::ParseError("params".into()))?,
                    );

                    // deposit_data is CBOR — decode using a deserializer that tracks its
                    // byte offset so we can skip only its size and leave the rest of the body
                    // (num_commitments + entries + session_id) untouched. This holds for the map
                    // just as it did for a single value: the offset is where the one CBOR item
                    // ended, whatever its shape.
                    //
                    // The `SsaIndex` keys are `NonZero`, so a peer sending index 0 is rejected here
                    // by serde rather than reaching the session layer — the same guard the
                    // commitment entries get below, for free.
                    let mut de = serde_cbor_2::Deserializer::from_slice(&body[size_of::<u32>()..]);
                    let deposit_data = decode_deposit_data::<D, _>(&mut de, Self::MAX_SSAS_PER_REQUEST as usize)
                        .map_err(|e| StartProtocolError::ParseError(format!("deposit_data: {e}")))?;
                    let deposit_data_len = de.byte_offset();
                    let mut next_offset = size_of::<u32>() + deposit_data_len;

                    if body.len() <= next_offset + size_of::<u16>() {
                        return Err(StartProtocolError::InvalidLength);
                    }

                    let num_commitments = u16::from_be_bytes(
                        body[next_offset..next_offset + size_of::<u16>()]
                            .try_into()
                            .map_err(|_| StartProtocolError::ParseError("num_commitments".into()))?,
                    );
                    if num_commitments > Self::MAX_SSAS_PER_REQUEST {
                        return Err(StartProtocolError::NumberOfCommitments);
                    }
                    next_offset += size_of::<u16>();

                    let mut commitments = std::collections::BTreeMap::new();
                    for _ in 0..num_commitments {
                        if body.len()
                            <= next_offset
                                + size_of::<hopr_protocol_pix::SsaIndex>()
                                + Self::PIX_COEFF_COMMITMENT_REPR_SIZE
                        {
                            return Err(StartProtocolError::InvalidLength);
                        }

                        let ssa_index: hopr_protocol_pix::SsaIndex = hopr_protocol_pix::RawSsaIndex::from_be_bytes(
                            body[next_offset..next_offset + size_of::<hopr_protocol_pix::SsaIndex>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("ssa_index".into()))?,
                        )
                        .try_into()
                        .map_err(|_| StartProtocolError::ParseError("ssa_index is 0".into()))?;
                        next_offset += size_of::<hopr_protocol_pix::SsaIndex>();

                        let commitment =
                            G::try_from(&body[next_offset..next_offset + Self::PIX_COEFF_COMMITMENT_REPR_SIZE])
                                .map_err(|_| StartProtocolError::ParseError("commitment".into()))?;
                        next_offset += Self::PIX_COEFF_COMMITMENT_REPR_SIZE;

                        if commitments.insert(ssa_index, commitment).is_some() {
                            return Err(StartProtocolError::DuplicateCommitment);
                        }
                    }

                    if body.len() <= next_offset + size_of::<u16>() {
                        return Err(StartProtocolError::InvalidLength);
                    }
                    let num_missing_runs = u16::from_be_bytes(
                        body[next_offset..next_offset + size_of::<u16>()]
                            .try_into()
                            .map_err(|_| StartProtocolError::ParseError("num_missing_runs".into()))?,
                    );
                    next_offset += size_of::<u16>();

                    // A request asks for new SSAs or for pieces of ones already committed to, never
                    // both and never neither — see [`SsaServerCommitmentMessage`]. Enforced before
                    // the runs are walked, so a message that is neither is reported as the malformed
                    // request it is rather than as a length error further in.
                    if (num_commitments == 0) == (num_missing_runs == 0) {
                        return Err(StartProtocolError::NumberOfCommitments);
                    }

                    // The count is the peer's word for what follows, so it is bounded by what the
                    // body can actually hold before it is used to size anything — reserving at least
                    // one byte for the trailing CBOR session id, as the table above is.
                    let max_by_payload = body.len().saturating_sub(next_offset + 1) / Self::MISSING_RUN_ENTRY_SIZE;
                    if num_missing_runs as usize > max_by_payload {
                        return Err(StartProtocolError::NumberOfCommitments);
                    }

                    let mut missing: std::collections::BTreeMap<hopr_protocol_pix::SsaIndex, Vec<PolynomialRun>> =
                        std::collections::BTreeMap::new();
                    for _ in 0..num_missing_runs {
                        let ssa_index: hopr_protocol_pix::SsaIndex = hopr_protocol_pix::RawSsaIndex::from_be_bytes(
                            body[next_offset..next_offset + size_of::<hopr_protocol_pix::SsaIndex>()]
                                .try_into()
                                .map_err(|_| StartProtocolError::ParseError("ssa_index".into()))?,
                        )
                        .try_into()
                        .map_err(|_| StartProtocolError::ParseError("ssa_index is 0".into()))?;
                        let polynomial_index_at = |offset: usize| {
                            Ok::<_, StartProtocolError>(hopr_protocol_pix::PolynomialIndex::from_be_bytes(
                                body[offset..offset + size_of::<hopr_protocol_pix::PolynomialIndex>()]
                                    .try_into()
                                    .map_err(|_| StartProtocolError::ParseError("missing_run".into()))?,
                            ))
                        };
                        let run_offset = next_offset + size_of::<hopr_protocol_pix::SsaIndex>();
                        let first = polynomial_index_at(run_offset)?;
                        let last = polynomial_index_at(run_offset + size_of::<hopr_protocol_pix::PolynomialIndex>())?;
                        next_offset += Self::MISSING_RUN_ENTRY_SIZE;

                        // An inverted run names nothing, and one past the largest cycle the protocol
                        // admits names nothing that can exist.
                        if first > last || last >= MAX_POLYS_PER_SSA {
                            return Err(StartProtocolError::ParseError("missing_run_out_of_range".into()));
                        }

                        // Ascending and disjoint within one SSA. This is what bounds the polynomials
                        // one request can name by the cycle's own polynomial count rather than by
                        // `runs × count`, and what lets the answer be assembled without
                        // deduplicating.
                        let runs = missing.entry(ssa_index).or_default();
                        if runs.last().is_some_and(|(_, previous_last)| first <= *previous_last) {
                            return Err(StartProtocolError::ParseError("missing_runs_not_ascending".into()));
                        }
                        runs.push((first, last));
                    }

                    // Deposit data belongs to SSAs being requested, and a retransmission requests
                    // none. Checked so that every message which decodes really is exactly one of the
                    // two kinds, and a recipient branching on `missing` need not re-establish it.
                    if !missing.is_empty() && !deposit_data.is_empty() {
                        return Err(StartProtocolError::ParseError(
                            "deposit_data on a retransmission request".into(),
                        ));
                    }

                    StartProtocol::SsaRequest(SsaServerCommitmentMessage {
                        session_id: serde_cbor_2::from_slice(&body[next_offset..])?,
                        params,
                        deposit_data,
                        commitments,
                        missing,
                    })
                }
            },
        )
    }
}

impl<I, T, C, G, K, D> TryFrom<StartProtocol<I, T, C, G, K, D>> for ApplicationData
where
    I: serde::Serialize + for<'de> serde::Deserialize<'de>,
    T: serde::Serialize + for<'de> serde::Deserialize<'de>,
    C: Into<u8> + TryFrom<u8>,
    G: AsRef<[u8]> + for<'a> TryFrom<&'a [u8]>,
    K: AsRef<[u8]> + for<'a> TryFrom<&'a [u8]>,
    D: serde::Serialize + for<'de> serde::Deserialize<'de>,
{
    type Error = StartProtocolError;

    fn try_from(value: StartProtocol<I, T, C, G, K, D>) -> Result<Self, Self::Error> {
        let (application_tag, plain_text) = value.encode()?;
        Ok(ApplicationData::new(application_tag, plain_text.into_vec())?)
    }
}

impl<I, T, C, G, K, D> TryFrom<ApplicationData> for StartProtocol<I, T, C, G, K, D>
where
    I: serde::Serialize + for<'de> serde::Deserialize<'de>,
    T: serde::Serialize + for<'de> serde::Deserialize<'de>,
    C: Into<u8> + TryFrom<u8>,
    G: AsRef<[u8]> + for<'a> TryFrom<&'a [u8]>,
    K: AsRef<[u8]> + for<'a> TryFrom<&'a [u8]>,
    D: serde::Serialize + for<'de> serde::Deserialize<'de>,
{
    type Error = StartProtocolError;

    fn try_from(value: ApplicationData) -> Result<Self, Self::Error> {
        Self::decode(value.application_tag, &value.plain_text)
    }
}

#[cfg(test)]
mod tests {
    use hopr_crypto_packet::{
        HoprPixSpec,
        prelude::{HoprPacket, HoprPixCommitmentProof, HoprPixGroupElement},
    };
    use hopr_protocol_app::prelude::Tag;
    use hopr_protocol_pix::{EntryShareGenerator, PolynomialIndex, SsaGeneratorConfig, SsaIndex, SsaShareGenerator};
    use hopr_types::{crypto::prelude::SimplePseudonym, crypto_random::Randomizable};

    use super::*;

    /// A minimal deposit data *value* type for tests: `()` CBOR-encodes as a single byte, so a map of
    /// them costs only its keys, and an empty one costs a single byte in total.
    type MinimalDeposit = ();

    #[test]
    fn session_resumed_message_should_encode_and_decode() -> anyhow::Result<()> {
        let msg =
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::SessionResumed(StartResumed {
                orig_challenge: 0x0102_0304_0506_0708,
                session_id: "session".to_string(),
                stream_base: 0x0001_0000,
            });
        let (tag, data) = msg.clone().encode()?;
        assert_eq!(7, data[1]);
        assert_eq!(StartProtocolDiscriminants::SessionResumed as u8, data[1]);
        assert_eq!(&0x0102_0304_0506_0708u64.to_be_bytes(), &data[4..12]);
        assert_eq!(&0x0001_0000u32.to_be_bytes(), &data[12..16]);
        assert_eq!(msg, StartProtocol::decode(tag, &data)?);

        // A truncated message is rejected
        assert!(matches!(
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &data[..15]),
            Err(StartProtocolError::InvalidLength)
        ));
        Ok(())
    }

    #[test]
    fn unassigned_tag_8_should_decode_as_unknown_message() {
        let data = [
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::START_PROTOCOL_VERSION,
            8,
            0,
            1,
            0,
        ];
        assert!(matches!(
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(
                StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG,
                &data
            ),
            Err(StartProtocolError::UnknownMessage)
        ));
    }

    #[test]
    fn start_protocol_discriminants_should_stay_stable_and_resumed_should_be_last() -> anyhow::Result<()> {
        assert_eq!(0, StartProtocolDiscriminants::StartSession as u8);
        assert_eq!(1, StartProtocolDiscriminants::SessionEstablished as u8);
        assert_eq!(2, StartProtocolDiscriminants::SsaCommit as u8);
        assert_eq!(3, StartProtocolDiscriminants::SsaRequest as u8);
        assert_eq!(4, StartProtocolDiscriminants::SessionError as u8);
        assert_eq!(5, StartProtocolDiscriminants::KeepAlive as u8);
        assert_eq!(6, StartProtocolDiscriminants::ForwardReceipts as u8);
        assert_eq!(7, StartProtocolDiscriminants::SessionResumed as u8);
        assert_eq!(8, <StartProtocolDiscriminants as strum::EnumCount>::COUNT);
        assert!(StartProtocolDiscriminants::from_repr(8).is_none());

        // A message of an existing kind, as an old peer encodes it, still decodes
        let old = StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::SessionEstablished(
            StartEstablished {
                orig_challenge: 7,
                session_id: "session".to_string(),
            },
        );
        let (tag, data) = old.clone().encode()?;
        assert_eq!(1, data[1]);
        assert_eq!(old, StartProtocol::decode(tag, &data)?);
        Ok(())
    }

    #[test]
    fn start_protocol_start_session_message_should_encode_and_decode() -> anyhow::Result<()> {
        let msg_1 = StartProtocol::StartSession(StartInitiation {
            challenge: 0,
            target: "127.0.0.1:1234".to_string(),
            capabilities: Default::default(),
            additional_data: 0x1234_5678_9abc_def0_0000_0000_0000_0000,
        });

        let (tag, msg) = msg_1.clone().encode()?;
        let expected: Tag = StartProtocol::<(), (), (), (), (), MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
        assert_eq!(tag, expected);

        let msg_2 = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;

        assert_eq!(msg_1, msg_2);
        Ok(())
    }

    #[test]
    fn start_protocol_message_start_session_message_should_allow_for_at_least_two_surbs() -> anyhow::Result<()> {
        let msg =
            StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::StartSession(StartInitiation {
                challenge: 0,
                target: "127.0.0.1:1234".to_string(),
                capabilities: 0xff,
                additional_data: (u64::MAX as u128) << u64::BITS,
            });

        // Two SURBs are needed because if the server wants to establish PIX, it needs to send an additional
        // SsaRequest message next to the SessionEstablished message.
        let len = msg.encode()?.1.len();
        assert!(
            HoprPacket::max_surbs_with_message(len) >= 2,
            "StartSession message size ({len}) must allow for at least 2 SURBs in packet",
        );

        Ok(())
    }

    #[test]
    fn start_protocol_session_established_message_should_encode_and_decode() -> anyhow::Result<()> {
        let msg_1 = StartProtocol::SessionEstablished(StartEstablished {
            orig_challenge: 0,
            session_id: 10_i32,
        });

        let (tag, msg) = msg_1.clone().encode()?;
        let expected: Tag = StartProtocol::<(), (), (), (), (), MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
        assert_eq!(tag, expected);

        let msg_2 = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;

        assert_eq!(msg_1, msg_2);
        Ok(())
    }

    #[test]
    fn start_protocol_session_error_message_should_encode_and_decode() -> anyhow::Result<()> {
        let msg_1 = StartProtocol::SessionError(StartErrorType {
            identifier: ErrorIdentifier::Challenge(10),
            reason: StartErrorReason::NoSlotsAvailable,
        });

        let (tag, msg) = msg_1.clone().encode()?;
        let expected: Tag = StartProtocol::<(), (), (), (), (), MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
        assert_eq!(tag, expected);

        let msg_2 = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;

        assert_eq!(msg_1, msg_2);

        // Also test SessionId variant
        let msg_3 = StartProtocol::SessionError(StartErrorType {
            identifier: ErrorIdentifier::SessionId(42_i32),
            reason: StartErrorReason::UnacceptablePixParams,
        });

        let (tag, msg) = msg_3.clone().encode()?;
        let msg_4 = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;
        assert_eq!(msg_3, msg_4);

        Ok(())
    }

    /// The reason travels as a single byte read back through `from_repr`, so a variant that does not
    /// survive the round trip is one a peer cannot be told about at all.
    #[test]
    fn every_session_error_reason_survives_the_round_trip() -> anyhow::Result<()> {
        for reason in [
            StartErrorReason::Unknown,
            StartErrorReason::NoSlotsAvailable,
            StartErrorReason::Busy,
            StartErrorReason::UnacceptablePixParams,
            StartErrorReason::TargetNotAdmitted,
            StartErrorReason::NotResumable,
        ] {
            let sent = StartProtocol::SessionError(StartErrorType {
                identifier: ErrorIdentifier::Challenge(10),
                reason,
            });

            let (tag, msg) = sent.clone().encode()?;
            let received = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;

            assert_eq!(sent, received, "round trip of {reason}");
        }

        Ok(())
    }

    #[test]
    fn not_resumable_has_a_stable_wire_value_and_is_permanent() {
        assert_eq!(StartErrorReason::NotResumable as u8, 5);
        assert_eq!(StartErrorReason::from_repr(5), Some(StartErrorReason::NotResumable));
        for reason in [
            StartErrorReason::NotResumable,
            StartErrorReason::UnacceptablePixParams,
            StartErrorReason::TargetNotAdmitted,
        ] {
            assert!(reason.is_permanent(), "{reason}");
        }
        for reason in [
            StartErrorReason::Unknown,
            StartErrorReason::NoSlotsAvailable,
            StartErrorReason::Busy,
        ] {
            assert!(!reason.is_permanent(), "{reason}");
        }
    }

    /// A reason byte this build does not know must still decode, as `Unknown`.
    ///
    /// Otherwise adding a reason is a protocol break in one direction: the older peer rejects the
    /// whole `SessionError` as malformed and loses the close it was being told about, so the
    /// Session dies on a timeout instead. Reading the byte as "some reason" tells it strictly more.
    #[test]
    fn a_session_error_reason_this_build_does_not_know_decodes_as_unknown() -> anyhow::Result<()> {
        let sent =
            StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::SessionError(StartErrorType {
                identifier: ErrorIdentifier::Challenge(10),
                reason: StartErrorReason::TargetNotAdmitted,
            });
        let (tag, msg) = sent.encode()?;

        // Stand in for a reason added after this build: the last byte is the reason.
        let mut msg = msg.into_vec();
        let reason_byte = msg.len() - 1;
        msg[reason_byte] = u8::MAX;

        let received = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;

        assert!(
            matches!(
                received,
                StartProtocol::SessionError(StartErrorType {
                    identifier: ErrorIdentifier::Challenge(10),
                    reason: StartErrorReason::Unknown,
                })
            ),
            "an unknown reason must survive as Unknown, got {received:?}"
        );

        Ok(())
    }

    #[test]
    fn start_protocol_session_ssa_request_message_should_encode_and_decode() -> anyhow::Result<()> {
        let mut commitments = std::collections::BTreeMap::new();
        for i in 1..=10 {
            commitments.insert(i.try_into()?, [0u8; 33]);
        }

        // One deposit entry per commitment, which is the shape a real batch has.
        let deposit_data = commitments
            .keys()
            .map(|&ssa_index| (ssa_index, MinimalDeposit::default()))
            .collect();

        let msg_1 = StartProtocol::SsaRequest(SsaServerCommitmentMessage {
            session_id: 0xfeedbeef,
            params: 0xfeedbeef,
            deposit_data,
            commitments,
            missing: Default::default(),
        });

        let (tag, msg) = msg_1.clone().encode()?;
        let expected: Tag = StartProtocol::<(), (), (), [u8; 33], [u8; 65], MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
        assert_eq!(tag, expected);

        let msg_2 = StartProtocol::<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::decode(tag, &msg)?;
        assert_eq!(msg_1, msg_2);
        Ok(())
    }

    /// A retransmission request round-trips, and carries the scope rather than any new SSA.
    #[test]
    fn start_protocol_ssa_recommit_request_should_encode_and_decode() -> anyhow::Result<()> {
        type Spec = StartProtocol<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>;

        let params = hopr_protocol_pix::PixParams::try_new(8192, 64, 32, hopr_protocol_pix::PixSuite::Secp256k1)?;
        // Two cycles at once, several runs each: the wire form is a flat table keyed by SSA index, so
        // one request can scope a whole batch.
        let msg_1 = Spec::SsaRequest(SsaServerCommitmentMessage::recommit(
            0xfeedbeef_u32,
            params,
            [
                (1.try_into()?, vec![(0, 25), (104, 129), (8191, 8191)]),
                (2.try_into()?, vec![(52, 77)]),
            ],
        ));

        let (tag, encoded) = msg_1.clone().encode()?;
        let msg_2 = Spec::decode(tag, &encoded)?;
        assert_eq!(msg_1, msg_2);

        let Spec::SsaRequest(decoded) = msg_2 else {
            anyhow::bail!("expected an SsaRequest");
        };
        assert_eq!(params, decoded.dimensions()?);
        assert_eq!(4, decoded.missing_run_count());
        assert!(
            decoded.commitments.is_empty() && decoded.deposit_data.is_empty(),
            "a retransmission request asks for nothing new"
        );
        assert!(
            encoded.len() <= HoprPacket::PAYLOAD_SIZE,
            "a retransmission request must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        Ok(())
    }

    /// Exactly one of the two tables is populated, so the recipient can tell the two request kinds
    /// apart by looking at one field — and a retransmission can never smuggle in a new SSA or the
    /// deposit data that would go with one.
    #[test]
    fn start_protocol_ssa_request_must_ask_for_exactly_one_of_the_two_things() -> anyhow::Result<()> {
        type Spec = StartProtocol<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>;

        let neither = Spec::SsaRequest(SsaServerCommitmentMessage {
            session_id: 0xfeedbeef,
            params: 0,
            deposit_data: Default::default(),
            commitments: Default::default(),
            missing: Default::default(),
        });
        assert!(matches!(neither.encode(), Err(StartProtocolError::NumberOfCommitments)));

        let both = Spec::SsaRequest(SsaServerCommitmentMessage {
            session_id: 0xfeedbeef,
            params: 0,
            deposit_data: Default::default(),
            commitments: [(SsaIndex::MIN, [0u8; 33])].into_iter().collect(),
            missing: [(SsaIndex::MIN, vec![(0, 0)])].into_iter().collect(),
        });
        assert!(matches!(both.encode(), Err(StartProtocolError::NumberOfCommitments)));

        // Decode refuses both combinations too, so nothing hand-built gets past it either.
        for (declared_commitments, entries, declared_runs, runs) in [
            (0u16, &[][..], 0u16, &[][..]),
            (1, &[(1u32, [0u8; 33])][..], 1, &[(1u32, 0u16, 0u16)][..]),
        ] {
            let body = ssa_request_body_with(&[0xa0], declared_commitments, entries, declared_runs, runs);
            assert!(
                matches!(
                    decode_framed(StartProtocolDiscriminants::SsaRequest, &body),
                    Err(StartProtocolError::NumberOfCommitments)
                ),
                "commitments={declared_commitments} runs={declared_runs} must be refused"
            );
        }

        // Deposit data belongs to SSAs being requested, and a retransmission requests none. Refused
        // on the way out as well as on the way in, so `encode` never builds what `decode` rejects.
        let deposit_data = serde_cbor_2::to_vec(
            &[(1u32, MinimalDeposit::default())]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        )?;
        let body = ssa_request_body_with(&deposit_data, 0, &[], 1, &[(1, 0, 0)]);
        assert!(
            matches!(decode_framed(StartProtocolDiscriminants::SsaRequest, &body), Err(ref e) if is_parse_error(e, "deposit_data on a retransmission request")),
            "deposit data on a retransmission request must be refused: {:?}",
            decode_framed(StartProtocolDiscriminants::SsaRequest, &body)
        );

        let with_deposit_data = Spec::SsaRequest(SsaServerCommitmentMessage {
            session_id: 0xfeedbeef,
            params: 0,
            deposit_data: [(SsaIndex::MIN, MinimalDeposit::default())].into_iter().collect(),
            commitments: Default::default(),
            missing: [(SsaIndex::MIN, vec![(0, 0)])].into_iter().collect(),
        });
        assert!(
            matches!(with_deposit_data.encode(), Err(ref e) if is_parse_error(e, "deposit_data on a retransmission request")),
        );

        // An inverted run names nothing, so the encoder must not be able to emit one either.
        let inverted = Spec::SsaRequest(SsaServerCommitmentMessage::recommit(
            0xfeedbeef_u32,
            hopr_protocol_pix::PixParams::try_new(8192, 64, 32, hopr_protocol_pix::PixSuite::Secp256k1)?,
            [(SsaIndex::MIN, vec![(7, 6)])],
        ));
        assert!(matches!(inverted.encode(), Err(ref e) if is_parse_error(e, "missing_run_is_inverted")));

        Ok(())
    }

    /// The scope has to be canonical: ascending, disjoint and inside the polynomial range. That is
    /// what bounds the polynomials one request can name by the cycle's own count rather than by
    /// `runs × count`, and what lets the answer be assembled without deduplicating.
    #[test]
    fn start_protocol_decode_should_reject_a_malformed_missing_scope() {
        let refused = |runs: &[(u32, u16, u16)], what: &str| {
            let body = ssa_request_body_with(&[0xa0], 0, &[], runs.len() as u16, runs);
            let decoded = decode_framed(StartProtocolDiscriminants::SsaRequest, &body);
            assert!(
                matches!(&decoded, Err(e) if is_parse_error(e, what)),
                "{runs:?} must be refused as {what}, got {decoded:?}"
            );
        };

        refused(&[(1, 7, 6)], "missing_run_out_of_range");
        refused(&[(1, 0, MAX_POLYS_PER_SSA)], "missing_run_out_of_range");
        // Overlapping, and merely repeated, both break the disjointness the answer relies on.
        refused(&[(1, 0, 10), (1, 5, 20)], "missing_runs_not_ascending");
        refused(&[(1, 0, 10), (1, 0, 10)], "missing_runs_not_ascending");
        // Descending across two runs of one SSA. Two runs of *different* SSAs are unrelated, which
        // the accepted case below pins.
        refused(&[(1, 20, 30), (1, 0, 10)], "missing_runs_not_ascending");

        let interleaved = [(2u32, 20u16, 30u16), (1, 0, 10), (2, 40, 50)];
        let body = ssa_request_body_with(&[0xa0], 0, &[], interleaved.len() as u16, &interleaved);
        let decoded = decode_framed(StartProtocolDiscriminants::SsaRequest, &body);
        assert!(
            matches!(&decoded, Ok(StartProtocol::SsaRequest(req)) if req.missing_run_count() == 3),
            "the ordering rule is per SSA, so interleaved SSAs must decode: {decoded:?}"
        );

        // A count the body cannot possibly satisfy is refused on the count, before it sizes anything.
        let body = ssa_request_body_with(&[0xa0], 0, &[], u16::MAX, &[(1, 0, 0)]);
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaRequest, &body),
            Err(StartProtocolError::NumberOfCommitments)
        ));

        // And a zero SSA index has no representation, in this table as in the other one.
        let body = ssa_request_body_with(&[0xa0], 0, &[], 1, &[(0, 0, 0)]);
        assert!(
            matches!(decode_framed(StartProtocolDiscriminants::SsaRequest, &body), Err(ref e) if is_parse_error(e, "ssa_index is 0")),
        );
    }

    /// Pins [`StartProtocol::max_missing_runs`] against the encoder it exists to predict.
    ///
    /// The Exit sizes its scope from this and cannot see the layout, so a bound that drifted either
    /// overflows a packet or silently under-reports what is missing.
    #[test]
    fn max_missing_runs_should_match_the_encode_layout() -> anyhow::Result<()> {
        type Spec = StartProtocol<(), String, u8, [u8; 33], [u8; 65], MinimalDeposit>;

        // PAYLOAD_SIZE(3238) - header(4) - params(4) - empty CBOR map(1) - num_commitments(2)
        // - num_missing_runs(2) - CBOR null session_id(1), over 8 bytes per run.
        let max_runs = Spec::max_missing_runs(&())?;
        assert_eq!(403, max_runs);

        let scope = |runs: usize| {
            // One run per SSA index, which is the worst case for the flat table: every entry pays
            // for its own key.
            (1..=runs as u32)
                .map(|index| {
                    (
                        hopr_protocol_pix::SsaIndex::new(index).expect("index must be non-zero"),
                        vec![(0u16, 0u16)],
                    )
                })
                .collect::<Vec<_>>()
        };

        let at_the_bound = Spec::SsaRequest(SsaServerCommitmentMessage::recommit(
            (),
            hopr_protocol_pix::PixParams::try_new(8192, 64, 32, hopr_protocol_pix::PixSuite::Secp256k1)?,
            scope(max_runs),
        ));
        let (tag, encoded) = at_the_bound.clone().encode()?;
        assert!(encoded.len() <= ApplicationData::PAYLOAD_SIZE);
        assert_eq!(at_the_bound, Spec::decode(tag, &encoded)?);

        let over_the_bound = Spec::SsaRequest(SsaServerCommitmentMessage::recommit(
            (),
            hopr_protocol_pix::PixParams::try_new(8192, 64, 32, hopr_protocol_pix::PixSuite::Secp256k1)?,
            scope(max_runs + 1),
        ));
        assert!(
            matches!(over_the_bound.encode(), Err(StartProtocolError::NumberOfCommitments)),
            "one run past the bound must not encode"
        );

        Ok(())
    }

    /// The round-trip test above deliberately uses an out-of-range sentinel to prove the codec is
    /// total. This one goes through the constructor and the accessor, which is what production uses
    /// and what actually pins the packed layout across `encode`/`decode`.
    #[test]
    fn start_protocol_session_ssa_request_message_should_preserve_pix_params() -> anyhow::Result<()> {
        let params = hopr_protocol_pix::PixParams::try_new(8192, 64, 32, hopr_protocol_pix::PixSuite::BabyJubJub)?;
        let msg_1 = StartProtocol::<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaRequest(
            SsaServerCommitmentMessage::new(
                0xfeedbeef_u32,
                params,
                [(1.try_into()?, [0u8; 33]), (2.try_into()?, [1u8; 33])],
                [
                    (1.try_into()?, MinimalDeposit::default()),
                    (2.try_into()?, MinimalDeposit::default()),
                ],
            ),
        );

        let (tag, msg) = msg_1.clone().encode()?;
        let msg_2 = StartProtocol::<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::decode(tag, &msg)?;
        assert_eq!(msg_1, msg_2);

        let StartProtocol::SsaRequest(decoded) = msg_2 else {
            anyhow::bail!("expected an SsaRequest");
        };
        assert_eq!(params, decoded.dimensions()?);
        Ok(())
    }

    /// A peer can put anything in the `params` word, so reading it must fail rather than silently
    /// yield nonsense dimensions.
    #[test]
    fn start_protocol_ssa_request_dimensions_should_reject_out_of_range_params() {
        let msg: SsaServerCommitmentMessage<u32, [u8; 33], MinimalDeposit> = SsaServerCommitmentMessage {
            session_id: 0xfeedbeef,
            params: 0xfeedbeef,
            deposit_data: Default::default(),
            commitments: Default::default(),
            missing: Default::default(),
        };
        assert!(matches!(msg.dimensions(), Err(StartProtocolError::ParseError(_))));
    }

    #[test]
    fn start_protocol_session_ssa_request_message_should_fail_on_too_many_commitments() -> anyhow::Result<()> {
        let mut commitments = std::collections::BTreeMap::new();
        // A single commitment is 4 + 33 = 37 bytes.
        // Payload size is 432 bytes.
        // Header + params + num_commitments + session_id will take some space.
        // Let's add many commitments to exceed the limit.
        for i in 1..=100 {
            commitments.insert(i.try_into()?, [0u8; 33]);
        }

        let msg =
            StartProtocol::<u32, (), u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaRequest(SsaServerCommitmentMessage {
                session_id: 0xfeedbeef,
                params: 0xfeedbeef,
                // Empty: this test is about the commitment count exhausting the payload, and an
                // empty map keeps the deposit data out of that arithmetic entirely.
                deposit_data: Default::default(),
                commitments,
                missing: Default::default(),
            });

        assert!(matches!(msg.encode(), Err(StartProtocolError::NumberOfCommitments)));
        Ok(())
    }

    /// A single-entry deposit map whose CBOR encoding is exactly `target` bytes long.
    ///
    /// The bound is on the *serialized* size of the whole map, which is what the encoder budgets
    /// against, so the two tests below must not have to know how wide a length prefix CBOR spends on
    /// the payload they ask for. Searching for the overhead keeps them correct across a prefix
    /// boundary. One entry keyed by [`SsaIndex::MIN`] — the cheapest key there is — so what the tests
    /// vary is the size of the deposit map and not of its keys.
    fn deposit_data_of_cbor_size(target: usize) -> anyhow::Result<std::collections::HashMap<SsaIndex, Vec<u8>>> {
        for overhead in 1..=8 {
            let candidate: std::collections::HashMap<_, _> =
                [(SsaIndex::MIN, vec![0u8; target.saturating_sub(overhead)])]
                    .into_iter()
                    .collect();
            if serde_cbor_2::to_vec(&candidate)?.len() == target {
                return Ok(candidate);
            }
        }
        anyhow::bail!("no single-entry deposit map CBOR-encodes to exactly {target} bytes")
    }

    /// The per-SSA values must survive the round trip *individually*.
    ///
    /// A codec that kept only one value, or paired values with the wrong indices, would still satisfy
    /// a check on the encoded length — so this compares the map itself. One deposit index is
    /// deliberately outside the commitment range: the codec does not require the two key sets to
    /// agree, and must not quietly normalise them either.
    #[test]
    fn start_protocol_ssa_request_should_round_trip_per_ssa_deposit_data() -> anyhow::Result<()> {
        type Spec = StartProtocol<u32, String, u8, [u8; 33], [u8; 65], Vec<u8>>;

        let deposit_data: std::collections::HashMap<SsaIndex, Vec<u8>> = [
            (SsaIndex::MIN, vec![1u8, 2, 3]),
            (2u32.try_into()?, vec![4u8]),
            (0xdead_u32.try_into()?, vec![5u8; 20]),
        ]
        .into_iter()
        .collect();

        let msg = Spec::SsaRequest(SsaServerCommitmentMessage {
            session_id: 0xfeedbeef,
            params: 0xfeedbeef,
            deposit_data: deposit_data.clone(),
            commitments: [(SsaIndex::MIN, [0u8; 33]), (2u32.try_into()?, [1u8; 33])]
                .into_iter()
                .collect(),
            missing: Default::default(),
        });

        let (tag, encoded) = msg.clone().encode()?;
        let decoded = Spec::decode(tag, &encoded)?;
        assert_eq!(msg, decoded);

        let StartProtocol::SsaRequest(req) = decoded else {
            anyhow::bail!("expected an SsaRequest");
        };
        assert_eq!(deposit_data, req.deposit_data);

        Ok(())
    }

    /// The encoding is a function of the message, not of the hasher.
    ///
    /// `deposit_data` is a `HashMap`, and two maps holding equal entries iterate in different orders —
    /// `RandomState` varies its seed per instance. Handing that order to CBOR would make the bytes of
    /// two equal messages differ, which is why `encode` sorts the map first. Two independently built
    /// maps, filled in opposite orders, is what catches its removal.
    #[test]
    fn start_protocol_ssa_request_encoding_should_not_depend_on_deposit_map_order() -> anyhow::Result<()> {
        type Spec = StartProtocol<u32, String, u8, [u8; 33], [u8; 65], Vec<u8>>;

        // Twelve entries rather than a handful: two independent maps can coincide on an iteration
        // order by luck, and at this width the odds of that (1 in 12!) put the test past the point
        // where a passing run means anything other than the sort being there.
        let entries = (1u32..=12)
            .map(|i| Ok((i.try_into()?, vec![i as u8; 2])))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let build = |deposit_data: std::collections::HashMap<SsaIndex, Vec<u8>>| {
            Spec::SsaRequest(SsaServerCommitmentMessage {
                session_id: 0xfeedbeef,
                params: 0xfeedbeef,
                deposit_data,
                commitments: [(SsaIndex::MIN, [0u8; 33])].into_iter().collect(),
                missing: Default::default(),
            })
        };

        let forward = build(entries.iter().cloned().collect());
        let reverse = build(entries.iter().rev().cloned().collect());

        assert_eq!(forward, reverse);
        assert_eq!(forward.encode()?.1, reverse.encode()?.1);

        Ok(())
    }

    /// An oversized `D` must be named as such, and not reported as a commitment-count problem.
    ///
    /// The distinction is what the caller can act on: below this bound the deposit data and the
    /// batch size compete for one budget and dropping commitments is a fix, whereas above it no
    /// commitment count would have made the message fit.
    #[test]
    fn start_protocol_ssa_request_should_reject_oversized_deposit_data() -> anyhow::Result<()> {
        type Spec = StartProtocol<(), String, u8, [u8; 33], [u8; 65], Vec<u8>>;

        let too_large = Spec::MAX_DEPOSIT_DATA_SIZE + 1;
        let msg = Spec::SsaRequest(SsaServerCommitmentMessage {
            session_id: (),
            params: 0xfeedbeef,
            deposit_data: deposit_data_of_cbor_size(too_large)?,
            commitments: [(SsaIndex::MIN, [0u8; 33])].into_iter().collect(),
            missing: Default::default(),
        });

        assert!(matches!(
            msg.encode(),
            Err(StartProtocolError::DepositDataTooLarge { size, max })
                if size == too_large && max == Spec::MAX_DEPOSIT_DATA_SIZE
        ));
        Ok(())
    }

    /// Pins [`StartProtocol::MAX_DEPOSIT_DATA_SIZE`] as *achievable*, not merely safe.
    ///
    /// A bound a few bytes too conservative would pass a "the message still fits" assertion just as
    /// well, so this asserts equality instead: the smallest legal `SsaRequest` built around a
    /// maximal `deposit_data` — one commitment, a one-byte CBOR session_id — must fill the payload
    /// exactly, and still round-trip.
    #[test]
    fn max_deposit_data_size_should_match_the_encode_layout() -> anyhow::Result<()> {
        type Spec = StartProtocol<(), String, u8, [u8; 33], [u8; 65], Vec<u8>>;

        // PAYLOAD_SIZE(3238) - header(4) - params(4) - num_commitments(2) - one entry(4 + 33)
        // - num_missing_runs(2) - CBOR null session_id(1). Stated as a literal so a layout change
        // has to come through here.
        assert_eq!(3188, Spec::MAX_DEPOSIT_DATA_SIZE);

        let msg = Spec::SsaRequest(SsaServerCommitmentMessage {
            session_id: (),
            params: 0xfeedbeef,
            deposit_data: deposit_data_of_cbor_size(Spec::MAX_DEPOSIT_DATA_SIZE)?,
            commitments: [(SsaIndex::MIN, [0u8; 33])].into_iter().collect(),
            missing: Default::default(),
        });

        let (tag, encoded) = msg.clone().encode()?;
        assert_eq!(ApplicationData::PAYLOAD_SIZE, encoded.len());
        assert_eq!(msg, Spec::decode(tag, &encoded)?);

        Ok(())
    }

    /// Pins [`StartProtocol::ssa_commit_chunking`] against a fully determined instantiation.
    ///
    /// The bound's only other consumers ask *it* how many messages to expect, so nothing else can
    /// catch a change in the arithmetic. Here every input is fixed, so the outputs can be stated
    /// outright: a change to the layout has to come through this test.
    #[test]
    fn ssa_commit_chunking_should_match_the_encode_layout() -> anyhow::Result<()> {
        type Spec = StartProtocol<i32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>;

        // header(4) + ssa_index(4) + coeff_index(2) + num_polys(2) = 12, plus the CBOR session id:
        // 0xfeedeef exceeds u16, so CBOR spends a 1-byte prefix and 4 bytes of payload on it.
        let budget = ApplicationData::PAYLOAD_SIZE - 12 - 5;
        // `PolynomialIndex` is a `u16` — an `SsaIndex` prefix belongs to `SsaRequest`, not here.
        let per_entry = size_of::<PolynomialIndex>() + Spec::PIX_COEFF_COMMITMENT_REPR_SIZE;

        let chunking = Spec::ssa_commit_chunking(&0xfeedeef)?;

        assert_eq!(budget / per_entry, chunking.max_commitments_per_message);
        assert_eq!(
            (budget - Spec::PIX_COMMITMENT_PROOF_SIZE) / per_entry,
            chunking.max_constant_terms_per_message
        );
        // Stated as literals too, so that a change reaching *both* the encoder and the derivation
        // above still has to be acknowledged here.
        assert_eq!(92, chunking.max_commitments_per_message);
        assert_eq!(90, chunking.max_constant_terms_per_message);

        // The proof is carried by constant-term messages only, so phase 1 must never fit more
        // entries than phase 2 — the invariant `new_multiple`'s two loops rely on.
        assert!(chunking.max_constant_terms_per_message < chunking.max_commitments_per_message);

        Ok(())
    }

    #[test]
    fn start_protocol_session_ssa_commit_message_should_encode_and_decode() -> anyhow::Result<()> {
        assert_eq!(
            33,
            StartProtocol::<i32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::PIX_COEFF_COMMITMENT_REPR_SIZE
        );
        // MAX_SSAS_PER_REQUEST must never drop below 25, which is the number of SSA commitments
        // `start_protocol_messages_must_fit_within_hopr_packet` packs into an `SsaRequest`.
        let ssas_per_request =
            StartProtocol::<i32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::MAX_SSAS_PER_REQUEST;
        assert!(
            ssas_per_request >= 25,
            "MAX_SSAS_PER_REQUEST={ssas_per_request} is too small to encode 25 SSA commitments",
        );

        // An `SsaCommit` entry is `(PolynomialIndex, commitment)`, and `PolynomialIndex` is a `u16`
        // — the encoder writes `index.to_be_bytes()` and the decoder consumes
        // `size_of::<PolynomialIndex>()`. The four-byte prefix belongs to `SsaRequest`, whose
        // entries carry an `SsaIndex`; using it here under-fills the message by two bytes an entry,
        // so this would stop being the maximum-size encode it is written to be.
        let max_coeffs = (ApplicationData::PAYLOAD_SIZE
            - StartProtocol::<i32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::START_HEADER_SIZE)
            / (size_of::<PolynomialIndex>()
                + StartProtocol::<i32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::PIX_COEFF_COMMITMENT_REPR_SIZE);

        // A non-zero coefficient index, so this message carries no proof and the entry budget is
        // the full one.
        let msg_1 = StartProtocol::SsaCommit(SsaClientCommitmentMessage {
            session_id: 0xfeedeef,
            ssa_index: hopr_protocol_pix::SsaIndex::MAX,
            coefficient_index: hopr_protocol_pix::CoefficientIndex::MAX,
            commitment_proof: None::<[u8; 65]>,
            coefficient_commitments: (0..max_coeffs).map(|i| (i as PolynomialIndex, [0u8; 33])).collect(),
        });

        let (tag, msg) = msg_1.clone().encode()?;
        let expected: Tag = StartProtocol::<(), (), (), [u8; 33], [u8; 65], MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
        assert_eq!(tag, expected);

        let msg_2 = StartProtocol::<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::decode(tag, &msg)?;
        assert_eq!(msg_1, msg_2);

        Ok(())
    }

    #[test]
    fn start_protocol_keep_alive_message_should_encode_and_decode() -> anyhow::Result<()> {
        let msg_1 = StartProtocol::KeepAlive(KeepAliveMessage {
            session_id: 10_i32,
            flags: None.into(),
            additional_data: 0xffffffff,
        });

        let (tag, msg) = msg_1.clone().encode()?;
        let expected: Tag = StartProtocol::<(), (), (), (), (), MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
        assert_eq!(tag, expected);

        let msg_2 = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;

        assert_eq!(msg_1, msg_2);

        let msg_1 = StartProtocol::KeepAlive(KeepAliveMessage {
            session_id: 10_i32,
            flags: KeepAliveFlag::BalancerTarget.into(),
            additional_data: 0xffffffff,
        });

        let (tag, msg) = msg_1.clone().encode()?;
        let expected: Tag = StartProtocol::<(), (), (), (), (), MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
        assert_eq!(tag, expected);

        let msg_2 = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &msg)?;

        assert_eq!(msg_1, msg_2);
        Ok(())
    }

    /// A keep-alive marked as a manual ping keeps the mark across the wire, and costs the same to send.
    ///
    /// The mark is what tells a recipient that the sender did not send it as a SURB balancer, and it
    /// has to be told from the keep-alives a balancer sends without a flag. It uses a bit of the flag
    /// byte the message already has, so it must neither be taken for a balancer flag nor change how many
    /// SURBs fit beside the message.
    #[test]
    fn a_manual_ping_keep_alive_round_trips_with_its_flag() -> anyhow::Result<()> {
        type Protocol = StartProtocol<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>;

        let ping = KeepAliveMessage {
            session_id: 10_i32,
            flags: KeepAliveFlag::ManualPing.into(),
            additional_data: 0,
        };
        let unflagged = KeepAliveMessage::from(10_i32);
        assert_eq!(
            unflagged.max_surbs()?,
            ping.max_surbs()?,
            "the flag lives in a byte that is already sent"
        );
        assert_eq!(
            Protocol::KeepAlive(unflagged.clone()).encode()?.1.len(),
            Protocol::KeepAlive(ping.clone()).encode()?.1.len(),
            "the marked ping is no longer on the wire"
        );

        let (tag, encoded) = Protocol::KeepAlive(ping.clone()).encode()?;
        match Protocol::decode(tag, &encoded)? {
            StartProtocol::KeepAlive(decoded) => {
                assert_eq!(ping, decoded);
                assert!(decoded.flags.contains(KeepAliveFlag::ManualPing));
                assert!(
                    !decoded.flags.contains(KeepAliveFlag::BalancerTarget)
                        && !decoded.flags.contains(KeepAliveFlag::BalancerState),
                    "a manual ping is neither of the balancer's messages"
                );
            }
            other => anyhow::bail!("expected KeepAlive, got {other:?}"),
        }

        let (tag, encoded) = Protocol::KeepAlive(unflagged.clone()).encode()?;
        match Protocol::decode(tag, &encoded)? {
            StartProtocol::KeepAlive(decoded) => {
                assert!(
                    !decoded.flags.contains(KeepAliveFlag::ManualPing),
                    "an unflagged keep-alive must not read as a manual ping"
                );
            }
            other => anyhow::bail!("expected KeepAlive, got {other:?}"),
        }
        Ok(())
    }

    /// A set-aside notice survives the wire for one relayer and for two, in the order given, and costs the size of
    /// any keep-alive. Beside a figure flag the figure owns the field and the notice reads as none.
    #[test]
    fn a_set_aside_notice_round_trips_with_its_relayers() -> anyhow::Result<()> {
        type Protocol = StartProtocol<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>;

        let plain = KeepAliveMessage::from(10_i32);
        for (first, second, expected) in [
            (7_u32, 7_u32, [7_u32, 7_u32]),
            (0xdead_beef, 1, [0xdead_beef, 1]),
            (0, u32::MAX, [0, u32::MAX]),
        ] {
            let notice = KeepAliveMessage::set_aside_notice(10_i32, first, second);
            assert_eq!(
                plain.max_surbs()?,
                notice.max_surbs()?,
                "the flag lives in a byte already sent"
            );
            let (tag, encoded) = Protocol::KeepAlive(notice.clone()).encode()?;
            match Protocol::decode(tag, &encoded)? {
                StartProtocol::KeepAlive(decoded) => {
                    assert_eq!(notice, decoded);
                    assert_eq!(Some(expected), decoded.set_aside_relayers());
                    assert_eq!(KeepAliveFlags::from(KeepAliveFlag::SettingRelayersAside), decoded.flags);
                }
                other => anyhow::bail!("expected KeepAlive, got {other:?}"),
            }
        }

        assert_eq!(None, plain.set_aside_relayers(), "a plain keep-alive names nobody");
        Ok(())
    }

    /// The figure of a balancer keep-alive owns `additional_data`: with the set-aside bit beside it the figure is
    /// read and no relayer is named. Beside `BalancerState` the bit is the capability mark, and beside `BalancerTarget`
    /// it is nothing.
    #[test]
    fn the_figure_of_a_balancer_keep_alive_wins_over_the_set_aside_bit() -> anyhow::Result<()> {
        type Protocol = StartProtocol<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>;

        for (figure, capability) in [
            (KeepAliveFlag::BalancerState, true),
            (KeepAliveFlag::BalancerTarget, false),
        ] {
            let ka = KeepAliveMessage {
                session_id: 10_i32,
                flags: figure | KeepAliveFlag::SettingRelayersAside,
                additional_data: (1_u64 << 32) | 2,
            };
            let (tag, encoded) = Protocol::KeepAlive(ka.clone()).encode()?;
            match Protocol::decode(tag, &encoded)? {
                StartProtocol::KeepAlive(decoded) => {
                    assert_eq!(ka, decoded, "the figure is untouched");
                    assert!(decoded.flags.contains(figure), "the figure flag is kept");
                    assert_eq!(None, decoded.set_aside_relayers(), "the figure owns the field");
                    assert_eq!(capability, decoded.shows_set_aside_capability());
                }
                other => anyhow::bail!("expected KeepAlive, got {other:?}"),
            }
        }
        assert!(
            !KeepAliveMessage::set_aside_notice(10_i32, 1, 2).shows_set_aside_capability(),
            "a notice is not the capability mark"
        );
        Ok(())
    }

    /// A keep-alive carrying a flag this build does not know must still decode.
    ///
    /// The flags are the one field of this message that a later protocol version can extend without
    /// changing its layout, so strict decoding here is a forward-compatibility trap rather than a
    /// safety property: an Exit that sets a new bit would have every keep-alive rejected by an older
    /// Entry as malformed. That Entry then loses the SURB level the message reports, the liveness it
    /// provides on an otherwise silent Session, and — on a PIX Session — the credit for one packet of
    /// service against its successor gate, which is what decides whether the next deposit is made.
    ///
    /// The unknown bit itself must not survive: it selects no behaviour on this node, and letting it
    /// through would make `flags.contains(..)` answer for a meaning this build cannot implement.
    #[test]
    fn a_keep_alive_with_an_unknown_flag_decodes_without_the_unknown_bit() -> anyhow::Result<()> {
        use anyhow::Context;

        let known: KeepAliveFlags = KeepAliveFlag::BalancerState.into();
        let msg = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::KeepAlive(KeepAliveMessage {
            session_id: 10_i32,
            flags: known,
            additional_data: 0xffffffff,
        });

        let (tag, mut encoded) = msg.encode()?;

        // The flag byte is the first byte of the body, which starts after the version, the
        // discriminant and the two-byte length. `0x80` is the highest bit and no flag this build
        // knows about, so it stands in for one a later protocol version adds.
        const FLAGS_AT: usize = 4;
        assert_eq!(
            known.bits(),
            encoded[FLAGS_AT],
            "the flag byte must be where this test patches it"
        );
        encoded[FLAGS_AT] |= 0x80;

        let decoded = StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(tag, &encoded)
            .context("a keep-alive carrying an unknown flag bit must still decode")?;

        match decoded {
            StartProtocol::KeepAlive(ka) => {
                assert_eq!(10_i32, ka.session_id);
                assert_eq!(0xffffffff, ka.additional_data);
                assert!(
                    ka.flags.contains(KeepAliveFlag::BalancerState),
                    "the known flag must survive the unknown one"
                );
                assert_eq!(
                    known.bits(),
                    ka.flags.bits(),
                    "the unknown bit must be dropped, not carried into a flag test"
                );
            }
            other => anyhow::bail!("expected KeepAlive, got {other:?}"),
        }

        Ok(())
    }

    #[test]
    fn start_protocol_messages_must_fit_within_hopr_packet() -> anyhow::Result<()> {
        let msg =
            StartProtocol::<i32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::StartSession(StartInitiation {
                challenge: StartChallenge::MAX,
                target: "example-of-a-very-very-long-second-level-name.on-a-very-very-long-domain-name.info:65530"
                    .to_string(),
                capabilities: 0x80,
                additional_data: 0xffffffff,
            });

        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "StartSession must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        let msg = StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::SessionEstablished(
            StartEstablished {
                orig_challenge: StartChallenge::MAX,
                session_id: "example-of-a-very-very-long-session-id-that-should-still-fit-the-packet".to_string(),
            },
        );

        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "SessionEstablished must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        let msg =
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::SessionError(StartErrorType {
                identifier: ErrorIdentifier::Challenge(StartChallenge::MAX),
                reason: StartErrorReason::NoSlotsAvailable,
            });

        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "SessionError(Challenge) must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        let msg =
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::SessionError(StartErrorType {
                identifier: ErrorIdentifier::SessionId(
                    "example-of-a-very-very-long-session-id-that-should-still-fit-the-packet".to_string(),
                ),
                reason: StartErrorReason::UnacceptablePixParams,
            });

        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "SessionError(SessionId) must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        // The deposit_data map costs a key per SSA on top of the commitments, so 23 of them must
        // still fit alongside a realistic long session-id — with a deposit entry for each, which is
        // the shape a real batch has.
        let mut commitments = std::collections::BTreeMap::new();
        for i in 1..24 {
            commitments.insert(i.try_into()?, [0u8; 33]);
        }

        let msg = StartProtocol::<String, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaRequest(
            SsaServerCommitmentMessage {
                session_id: "example-of-a-very-very-long-session-id-that-should-still-fit-the-packet".to_string(),
                params: 0xfeedbeef,
                deposit_data: commitments
                    .keys()
                    .map(|&ssa_index| (ssa_index, MinimalDeposit::default()))
                    .collect(),
                commitments,
                missing: Default::default(),
            },
        );
        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "SsaRequest must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        let msg = StartProtocol::<String, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaCommit(
            SsaClientCommitmentMessage {
                session_id: "example-of-a-very-very-long-session-id-that-should-still-fit-the-packet".to_string(),
                ssa_index: SsaIndex::MAX,
                coefficient_index: hopr_protocol_pix::CoefficientIndex::MAX,
                commitment_proof: None,
                coefficient_commitments: (0..24).map(|i| (i as PolynomialIndex, [0u8; 33])).collect(),
            },
        );
        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "SsaRequest must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        // The same message as a constant-term one: it additionally carries the proof, so it must
        // still fit with fewer entries.
        let msg = StartProtocol::<String, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaCommit(
            SsaClientCommitmentMessage {
                session_id: "example-of-a-very-very-long-session-id-that-should-still-fit-the-packet".to_string(),
                ssa_index: SsaIndex::MAX,
                coefficient_index: 0,
                commitment_proof: Some([0u8; 65]),
                coefficient_commitments: (0..22).map(|i| (i as PolynomialIndex, [0u8; 33])).collect(),
            },
        );
        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "SsaCommit carrying a proof must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        let msg =
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::KeepAlive(KeepAliveMessage {
                session_id: "example-of-a-very-very-long-session-id-that-should-still-fit-the-packet".to_string(),
                flags: None.into(),
                additional_data: 0,
            });
        assert!(
            msg.encode()?.1.len() <= HoprPacket::PAYLOAD_SIZE,
            "KeepAlive must fit within {}",
            HoprPacket::PAYLOAD_SIZE
        );

        Ok(())
    }

    #[test]
    fn start_protocol_message_keep_alive_surb_capacity_should_include_all_headers() -> anyhow::Result<()> {
        for id_len in [0, 9, 20, 500] {
            let keep_alive = KeepAliveMessage::from("x".repeat(id_len));
            let capacity = keep_alive.max_surbs()?;
            let msg = StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::KeepAlive(keep_alive);
            let data = ApplicationData::try_from(msg)?;
            assert_eq!(capacity, HoprPacket::max_surbs_with_message(data.total_len()));
        }

        Ok(())
    }

    /// Session ID used by the hand-framed malformed-message tests below. Its concrete type is
    /// `u32`, matching the `I` parameter those tests decode with.
    const MALFORMED_SESSION_ID: u32 = 0xfeedbeef;

    /// Type the hand-framed bodies are decoded as: 33-byte commitments and a 65-byte proof, the
    /// same shape the production instantiation uses.
    type Decoder = StartProtocol<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>;

    /// Wraps a raw body in the Start protocol envelope (version, discriminant, 16-bit body length)
    /// exactly as `encode` does. Malformed-input tests need bodies the encoder would refuse to
    /// produce, so they frame them by hand.
    fn frame(disc: StartProtocolDiscriminants, body: &[u8]) -> Vec<u8> {
        let mut out = vec![Decoder::START_PROTOCOL_VERSION, disc as u8];
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    /// Builds an `SsaCommit` body: fixed prefix, optional proof, entries, trailing CBOR session id.
    /// `declared_polys` is written to the wire as-is, so it can disagree with `entries` — which is
    /// the whole point of the tests that use it.
    fn ssa_commit_body(
        coefficient_index: u16,
        declared_polys: u16,
        proof: Option<&[u8]>,
        entries: &[(u16, [u8; 33])],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend_from_slice(&coefficient_index.to_be_bytes());
        body.extend_from_slice(&declared_polys.to_be_bytes());
        if let Some(proof) = proof {
            body.extend_from_slice(proof);
        }
        for (index, commitment) in entries {
            body.extend_from_slice(&index.to_be_bytes());
            body.extend_from_slice(commitment);
        }
        body.extend(serde_cbor_2::to_vec(&MALFORMED_SESSION_ID).expect("session id must serialize"));
        body
    }

    /// The `SsaRequest` counterpart of [`ssa_commit_body`], whose entries are keyed by SSA index.
    fn ssa_request_body(declared_commitments: u16, entries: &[(u32, [u8; 33])]) -> Vec<u8> {
        // An empty CBOR map, which is the single byte 0xA0 — the smallest `deposit_data` there is,
        // so these bodies stay about the commitment entries that follow it.
        ssa_request_body_with_deposit_data(&[0xa0], declared_commitments, entries)
    }

    /// [`ssa_request_body`] with the `deposit_data` bytes written out by the caller, for the tests
    /// that are about that map rather than about what follows it.
    fn ssa_request_body_with_deposit_data(
        deposit_data: &[u8],
        declared_commitments: u16,
        entries: &[(u32, [u8; 33])],
    ) -> Vec<u8> {
        ssa_request_body_with(deposit_data, declared_commitments, entries, 0, &[])
    }

    /// The most general `SsaRequest` body: both tables written out as the caller asks, counts and
    /// all, so a count is free to disagree with the entries that follow it.
    fn ssa_request_body_with(
        deposit_data: &[u8],
        declared_commitments: u16,
        entries: &[(u32, [u8; 33])],
        declared_runs: u16,
        runs: &[(u32, u16, u16)],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(deposit_data);
        body.extend_from_slice(&declared_commitments.to_be_bytes());
        for (ssa_index, commitment) in entries {
            body.extend_from_slice(&ssa_index.to_be_bytes());
            body.extend_from_slice(commitment);
        }
        body.extend_from_slice(&declared_runs.to_be_bytes());
        for (ssa_index, first, last) in runs {
            body.extend_from_slice(&ssa_index.to_be_bytes());
            body.extend_from_slice(&first.to_be_bytes());
            body.extend_from_slice(&last.to_be_bytes());
        }
        body.extend(serde_cbor_2::to_vec(&MALFORMED_SESSION_ID).expect("session id must serialize"));
        body
    }

    fn decode_framed(disc: StartProtocolDiscriminants, body: &[u8]) -> errors::Result<Decoder> {
        Decoder::decode(Decoder::START_PROTOCOL_MESSAGE_TAG, &frame(disc, body))
    }

    /// A commitment or proof whose byte length is free to disagree with `size_of`, which is what
    /// the encoder's size guards compare against. A fixed-size array can never be the wrong length,
    /// so those guards are unreachable without a type like this.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct VarLenBytes(Vec<u8>);

    impl AsRef<[u8]> for VarLenBytes {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }

    fn is_parse_error(error: &StartProtocolError, what: &str) -> bool {
        matches!(error, StartProtocolError::ParseError(context) if context == what)
    }

    /// The discriminants are wire values: each keeps its tag.
    #[test]
    fn start_protocol_discriminants_should_be_pinned() {
        use StartProtocolDiscriminants as D;
        assert_eq!(
            [
                D::StartSession as u8,
                D::SessionEstablished as u8,
                D::SsaCommit as u8,
                D::SsaRequest as u8,
                D::SessionError as u8,
                D::KeepAlive as u8,
                D::ForwardReceipts as u8,
            ],
            [0, 1, 2, 3, 4, 5, 6]
        );
    }

    #[test]
    fn start_protocol_forward_receipts_should_round_trip() -> anyhow::Result<()> {
        type Msg = StartProtocol<SimplePseudonym, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>;
        for count in [0, 1, MAX_FORWARD_RECEIPT_TAGS] {
            let msg_1 = Msg::ForwardReceipts(ForwardReceiptsMessage {
                session_id: SimplePseudonym::random(),
                seq: 7,
                first_seq: 3,
                tags: (0..count as u32).map(|i| i.wrapping_mul(0x9e37_79b9)).collect(),
            });
            let (tag, msg) = msg_1.clone().encode()?;
            assert!(msg.len() <= ApplicationData::PAYLOAD_SIZE, "must fit within a packet");
            assert_eq!(msg_1, Msg::decode(tag, &msg)?);
        }
        Ok(())
    }

    #[test]
    fn start_protocol_forward_receipts_should_refuse_too_many_tags() -> anyhow::Result<()> {
        let msg = StartProtocol::<u32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::ForwardReceipts(
            ForwardReceiptsMessage {
                session_id: 10_u32,
                seq: 1,
                first_seq: 1,
                tags: vec![0; MAX_FORWARD_RECEIPT_TAGS + 1],
            },
        );
        let error = msg
            .encode()
            .err()
            .ok_or_else(|| anyhow::anyhow!("too many tags must not encode"))?;
        assert!(is_parse_error(&error, "fr.too_many_tags"));
        Ok(())
    }

    #[test]
    fn start_protocol_forward_receipts_should_refuse_a_first_seq_after_its_seq() -> anyhow::Result<()> {
        let receipts = |first_seq| {
            StartProtocol::<u32, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::ForwardReceipts(
                ForwardReceiptsMessage {
                    session_id: 10_u32,
                    seq: 3,
                    first_seq,
                    tags: vec![],
                },
            )
        };
        let error = receipts(4)
            .encode()
            .err()
            .ok_or_else(|| anyhow::anyhow!("a first_seq after its seq must not encode"))?;
        assert!(is_parse_error(&error, "fr.first_seq"));
        receipts(3).encode()?;
        Ok(())
    }

    #[test]
    fn start_protocol_decode_should_reject_a_truncated_forward_receipts_list() {
        let mut body = 1_u32.to_be_bytes().to_vec();
        body.extend_from_slice(&1_u32.to_be_bytes());
        body.extend_from_slice(&3_u16.to_be_bytes());
        body.extend_from_slice(&[0; 8]);
        body.push(0x0a);
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::ForwardReceipts, &body),
            Err(StartProtocolError::InvalidLength)
        ));
    }

    /// The fixed part of a receipt body: `seq`, `first_seq` and the number of tags.
    fn receipts_prefix(count: u16) -> Vec<u8> {
        let mut body = 1_u32.to_be_bytes().to_vec();
        body.extend_from_slice(&1_u32.to_be_bytes());
        body.extend_from_slice(&count.to_be_bytes());
        body
    }

    #[test]
    fn start_protocol_decode_should_reject_a_forward_receipts_count_above_the_maximum() {
        let count = MAX_FORWARD_RECEIPT_TAGS + 1;
        let mut body = receipts_prefix(count as u16);
        body.extend(std::iter::repeat_n(0, count * size_of::<u32>()));
        body.push(0x0a);
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::ForwardReceipts, &body),
            Err(error) if is_parse_error(&error, "fr.too_many_tags")
        ));
    }

    #[test]
    fn start_protocol_decode_should_reject_a_forward_receipts_body_ending_after_the_tags() {
        let mut body = receipts_prefix(2);
        body.extend_from_slice(&[0; 8]);
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::ForwardReceipts, &body),
            Err(StartProtocolError::InvalidLength)
        ));
    }

    #[test]
    fn start_protocol_decode_should_reject_trailing_bytes_after_the_forward_receipts_session_id() {
        let mut body = receipts_prefix(1);
        body.extend_from_slice(&[0; 4]);
        body.push(0x0a);
        assert!(decode_framed(StartProtocolDiscriminants::ForwardReceipts, &body).is_ok());
        body.push(0x0a);
        assert!(decode_framed(StartProtocolDiscriminants::ForwardReceipts, &body).is_err());
    }

    #[test]
    fn start_protocol_decode_should_reject_a_forward_receipts_first_seq_after_its_seq() {
        let mut body = 3_u32.to_be_bytes().to_vec();
        body.extend_from_slice(&4_u32.to_be_bytes());
        body.extend_from_slice(&0_u16.to_be_bytes());
        body.push(0x0a);
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::ForwardReceipts, &body),
            Err(error) if is_parse_error(&error, "fr.first_seq")
        ));
    }

    #[test]
    fn start_protocol_decode_should_reject_an_unknown_discriminant() {
        assert!(matches!(
            Decoder::decode(
                Decoder::START_PROTOCOL_MESSAGE_TAG,
                &[Decoder::START_PROTOCOL_VERSION, 8, 0, 1, 0]
            ),
            Err(StartProtocolError::UnknownMessage)
        ));
    }

    /// The proof rides on constant-term messages only, and its presence is implied by the
    /// coefficient index rather than by a flag. An encoder that let the two disagree would
    /// desynchronise the decoder, so all three disagreements must be refused.
    #[test]
    fn start_protocol_encode_should_refuse_a_proof_that_disagrees_with_the_coefficient_index() {
        let missing = StartProtocol::<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaCommit(
            SsaClientCommitmentMessage {
                session_id: MALFORMED_SESSION_ID,
                ssa_index: SsaIndex::MIN,
                coefficient_index: 0,
                commitment_proof: None,
                coefficient_commitments: [(0u16, [0u8; 33])].into_iter().collect(),
            },
        );
        assert!(
            matches!(missing.encode(), Err(ref e) if is_parse_error(e, "missing commitment_proof")),
            "a constant-term message without a proof must be refused"
        );

        let unexpected = StartProtocol::<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaCommit(
            SsaClientCommitmentMessage {
                session_id: MALFORMED_SESSION_ID,
                ssa_index: SsaIndex::MIN,
                coefficient_index: 1,
                commitment_proof: Some([0u8; 65]),
                coefficient_commitments: [(0u16, [0u8; 33])].into_iter().collect(),
            },
        );
        assert!(
            matches!(unexpected.encode(), Err(ref e) if is_parse_error(e, "commitment_proof on a non-constant term")),
            "a proof on a non-constant term must be refused"
        );

        let wrong_size = StartProtocol::<u32, String, u8, VarLenBytes, VarLenBytes, MinimalDeposit>::SsaCommit(
            SsaClientCommitmentMessage {
                session_id: MALFORMED_SESSION_ID,
                ssa_index: SsaIndex::MIN,
                coefficient_index: 0,
                commitment_proof: Some(VarLenBytes(vec![0u8; 7])),
                coefficient_commitments: [(
                    0u16,
                    VarLenBytes(vec![
                        0u8;
                        StartProtocol::<
                            u32,
                            String,
                            u8,
                            VarLenBytes,
                            VarLenBytes,
                            MinimalDeposit,
                        >::PIX_COEFF_COMMITMENT_REPR_SIZE
                    ]),
                )]
                .into_iter()
                .collect(),
            },
        );
        assert!(
            matches!(wrong_size.encode(), Err(ref e) if is_parse_error(e, "commitment_proof_size")),
            "a proof of the wrong length must be refused"
        );
    }

    /// Entries are read back at a fixed stride, so a commitment of the wrong length would shift
    /// every field after it. Both message kinds carry entries and both must reject it.
    #[test]
    fn start_protocol_encode_should_refuse_wrongly_sized_commitments() -> anyhow::Result<()> {
        let commit = StartProtocol::<u32, String, u8, VarLenBytes, VarLenBytes, MinimalDeposit>::SsaCommit(
            SsaClientCommitmentMessage {
                session_id: MALFORMED_SESSION_ID,
                ssa_index: SsaIndex::MIN,
                coefficient_index: 1,
                commitment_proof: None,
                coefficient_commitments: [(0u16, VarLenBytes(vec![0u8; 7]))].into_iter().collect(),
            },
        );
        assert!(
            matches!(commit.encode(), Err(ref e) if is_parse_error(e, "commitment_repr_size")),
            "SsaCommit must refuse a commitment of the wrong length"
        );

        let request = StartProtocol::<u32, String, u8, VarLenBytes, VarLenBytes, MinimalDeposit>::SsaRequest(
            SsaServerCommitmentMessage {
                session_id: MALFORMED_SESSION_ID,
                params: 0,
                deposit_data: [(SsaIndex::MIN, MinimalDeposit::default())].into_iter().collect(),
                commitments: [(SsaIndex::MIN, VarLenBytes(vec![0u8; 7]))].into_iter().collect(),
                missing: Default::default(),
            },
        );
        assert!(
            matches!(request.encode(), Err(ref e) if is_parse_error(e, "commitment_repr_size")),
            "SsaRequest must refuse a commitment of the wrong length"
        );

        Ok(())
    }

    /// A commitment message with nothing to commit to is a wasted packet, and the decoder rejects
    /// `num_polys == 0` in any case — so the encoder must not emit one.
    #[test]
    fn start_protocol_encode_should_refuse_an_ssa_commit_without_commitments() {
        let msg = StartProtocol::<u32, String, u8, [u8; 33], [u8; 65], MinimalDeposit>::SsaCommit(
            SsaClientCommitmentMessage {
                session_id: MALFORMED_SESSION_ID,
                ssa_index: SsaIndex::MIN,
                coefficient_index: 1,
                commitment_proof: None,
                coefficient_commitments: Default::default(),
            },
        );

        assert!(matches!(msg.encode(), Err(StartProtocolError::NumberOfCommitments)));
    }

    /// Everything below decodes bodies a peer could send but the encoder would never produce. The
    /// codec has to stay total: each one is answered with an error, never a panic or a silent
    /// misparse of the fields that follow.
    #[test]
    fn start_protocol_decode_should_reject_truncated_session_errors() {
        // A `Challenge` identifier without room for the trailing reason byte.
        let mut body = vec![ErrorIdentifierDiscriminants::Challenge as u8];
        body.extend_from_slice(&[0u8; size_of::<StartChallenge>()]);
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SessionError, &body),
            Err(StartProtocolError::InvalidLength)
        ));

        // A `SessionId` identifier with nothing at all after the tag byte.
        assert!(matches!(
            decode_framed(
                StartProtocolDiscriminants::SessionError,
                &[ErrorIdentifierDiscriminants::SessionId as u8]
            ),
            Err(StartProtocolError::InvalidLength)
        ));
    }

    #[test]
    fn start_protocol_decode_should_reject_an_ssa_commit_shorter_than_its_fixed_prefix() {
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaCommit, &[0u8; 10]),
            Err(StartProtocolError::InvalidLength)
        ));
    }

    /// `num_polys` is attacker-controlled and sizes an allocation, so it is bounded before it is
    /// used — both at zero and at `MAX_POLYS_PER_SSA`.
    #[test]
    fn start_protocol_decode_should_reject_an_out_of_range_polynomial_count() {
        for declared in [0, MAX_POLYS_PER_SSA + 1] {
            let body = ssa_commit_body(1, declared, None, &[(0, [0u8; 33])]);
            assert!(
                matches!(
                    decode_framed(StartProtocolDiscriminants::SsaCommit, &body),
                    Err(StartProtocolError::NumberOfCommitments)
                ),
                "num_polys={declared} must be rejected"
            );
        }
    }

    /// A count that survives the `MAX_POLYS_PER_SSA` bound can still be more than the packet can
    /// physically hold; the wire limit is what catches it before the allocation.
    #[test]
    fn start_protocol_decode_should_reject_more_polynomials_than_the_body_can_hold() {
        let body = ssa_commit_body(1, 100, None, &[(0, [0u8; 33]), (1, [1u8; 33])]);

        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaCommit, &body),
            Err(StartProtocolError::NumberOfCommitments)
        ));
    }

    /// A constant-term message declares its proof by its coefficient index alone, so a body with no
    /// room for one after the fixed prefix is malformed rather than proof-less.
    #[test]
    fn start_protocol_decode_should_reject_a_constant_term_without_room_for_its_proof() {
        // Fixed prefix plus exactly the proof: nothing left for entries or the session id.
        let body = ssa_commit_body(0, 1, Some(&[0u8; 65]), &[]);

        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaCommit, &body[..8 + 65]),
            Err(StartProtocolError::InvalidLength)
        ));
    }

    /// Repeating a polynomial index would silently overwrite the earlier commitment, so the decoder
    /// refuses the message instead of picking a winner.
    #[test]
    fn start_protocol_decode_should_reject_duplicate_polynomial_commitments() {
        let body = ssa_commit_body(1, 2, None, &[(7, [0u8; 33]), (7, [1u8; 33])]);

        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaCommit, &body),
            Err(StartProtocolError::DuplicateCommitment)
        ));
    }

    #[test]
    fn start_protocol_decode_should_reject_an_ssa_request_shorter_than_its_fixed_prefix() {
        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaRequest, &[0u8; 5]),
            Err(StartProtocolError::InvalidLength)
        ));
    }

    #[test]
    fn start_protocol_decode_should_reject_an_out_of_range_commitment_count() {
        for declared in [0, Decoder::MAX_SSAS_PER_REQUEST + 1] {
            let body = ssa_request_body(declared, &[(1, [0u8; 33])]);
            assert!(
                matches!(
                    decode_framed(StartProtocolDiscriminants::SsaRequest, &body),
                    Err(StartProtocolError::NumberOfCommitments)
                ),
                "num_commitments={declared} must be rejected"
            );
        }
    }

    /// `SsaRequest` has no payload-derived bound on its count, so a body that promises more entries
    /// than it carries must be caught while walking them.
    #[test]
    fn start_protocol_decode_should_reject_an_ssa_request_that_promises_more_than_it_carries() {
        let body = ssa_request_body(3, &[(1, [0u8; 33])]);

        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaRequest, &body),
            Err(StartProtocolError::InvalidLength)
        ));
    }

    /// A map header is the peer's word for how many entries follow, and a packet of a few dozen
    /// bytes is free to claim billions. Sizing an allocation from that claim is the whole problem:
    /// the count a request can carry is bounded by its commitments, and a header above that bound is
    /// refused on the header, before it has been used to size anything.
    #[test]
    fn start_protocol_decode_should_reject_a_deposit_data_map_larger_than_a_request_can_carry() {
        let over_the_bound = |context: &str| context.starts_with("deposit_data") && context.contains("at most");

        // A definite-length CBOR map (0xBB) announcing every entry the address space can hold, in a
        // body that carries none of them.
        let mut announced = vec![0xbb];
        announced.extend_from_slice(&u64::MAX.to_be_bytes());
        let body = ssa_request_body_with_deposit_data(&announced, 1, &[(1, [0u8; 33])]);
        assert!(
            matches!(decode_framed(StartProtocolDiscriminants::SsaRequest, &body), Err(StartProtocolError::ParseError(ref c)) if over_the_bound(c)),
            "a map header claiming {} entries must be refused on the claim: {:?}",
            u64::MAX,
            decode_framed(StartProtocolDiscriminants::SsaRequest, &body)
        );

        // Complete and well-formed, one entry over the bound — the case a header check alone would
        // let through, and the only difference from the accepted body below.
        let cbor_map = |entries: u16| {
            serde_cbor_2::to_vec(
                &(1..=entries as u32)
                    .map(|i| (i, ()))
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )
            .expect("deposit data map must serialize")
        };

        let body =
            ssa_request_body_with_deposit_data(&cbor_map(Decoder::MAX_SSAS_PER_REQUEST + 1), 1, &[(1, [0u8; 33])]);
        assert!(
            matches!(decode_framed(StartProtocolDiscriminants::SsaRequest, &body), Err(StartProtocolError::ParseError(ref c)) if over_the_bound(c)),
            "a complete map one entry over the bound must be refused: {:?}",
            decode_framed(StartProtocolDiscriminants::SsaRequest, &body)
        );

        // An indefinite-length map (0xbf … 0xff) announces no count at all, so the header check has
        // nothing to refuse and the per-entry one is the only bound left. Repeating a single key
        // makes the map's own size useless as a counter: every entry overwrites the last, so the
        // decoder holds one pair no matter how many went past it. Only the entries themselves are
        // hand-framed; the pairs come from the serializer.
        let mut repeated_key = vec![0xbf];
        for _ in 0..=Decoder::MAX_SSAS_PER_REQUEST {
            repeated_key.extend(serde_cbor_2::to_vec(&1u32).expect("an ssa index must serialize"));
            repeated_key.extend(serde_cbor_2::to_vec(&MinimalDeposit::default()).expect("deposit data must serialize"));
        }
        repeated_key.push(0xff);

        let body = ssa_request_body_with_deposit_data(&repeated_key, 1, &[(1, [0u8; 33])]);
        assert!(
            matches!(decode_framed(StartProtocolDiscriminants::SsaRequest, &body), Err(StartProtocolError::ParseError(ref c)) if over_the_bound(c)),
            "an indefinite map must be bounded by the entries it carries, not the keys it keeps: {:?}",
            decode_framed(StartProtocolDiscriminants::SsaRequest, &body)
        );

        // And the bound itself still parses, entries and all.
        let body = ssa_request_body_with_deposit_data(&cbor_map(Decoder::MAX_SSAS_PER_REQUEST), 1, &[(1, [0u8; 33])]);
        let decoded = decode_framed(StartProtocolDiscriminants::SsaRequest, &body);
        assert!(
            matches!(decoded, Ok(StartProtocol::SsaRequest(ref req)) if req.deposit_data.len() == Decoder::MAX_SSAS_PER_REQUEST as usize),
            "a map at the bound must decode with all of its entries: {decoded:?}"
        );
    }

    #[test]
    fn start_protocol_decode_should_reject_duplicate_ssa_commitments() {
        let body = ssa_request_body(2, &[(1, [0u8; 33]), (1, [1u8; 33])]);

        assert!(matches!(
            decode_framed(StartProtocolDiscriminants::SsaRequest, &body),
            Err(StartProtocolError::DuplicateCommitment)
        ));
    }

    /// An SSA index of zero has no representation in `SsaIndex`, and it reaches the decoder as a
    /// plain `u32` — so both message kinds must turn it into an error rather than unwrap it.
    #[test]
    fn start_protocol_decode_should_reject_a_zero_ssa_index() {
        let mut body = ssa_commit_body(1, 1, None, &[(0, [0u8; 33])]);
        body[..4].copy_from_slice(&0u32.to_be_bytes());
        assert!(
            matches!(decode_framed(StartProtocolDiscriminants::SsaCommit, &body), Err(ref e) if is_parse_error(e, "ssa_index is 0")),
        );

        let body = ssa_request_body(1, &[(0, [0u8; 33])]);
        assert!(
            matches!(decode_framed(StartProtocolDiscriminants::SsaRequest, &body), Err(ref e) if is_parse_error(e, "ssa_index is 0")),
        );
    }

    #[test]
    fn start_protocol_new_multiple_messages_should_encode_and_decode() -> anyhow::Result<()> {
        // Generate a real SSA commitment using the same setup as the PIX
        // `test_generator_reconstructor`, but with 2048 polynomials per SSA and threshold 64.
        let generator = SsaShareGenerator::<HoprPixSpec>::new(SsaGeneratorConfig {
            polynomials_per_ssa: 2048,
            threshold: 64,
            surplus_shares: 0,
        });

        let pseudonym = SimplePseudonym::random();
        let commitment = generator.new_ssa_commitment(&pseudonym, SsaIndex::MIN)?;

        type DummySessionId = [u8; 20];

        let session_id: DummySessionId = Default::default();
        let messages: Vec<SsaClientCommitmentMessage<DummySessionId, HoprPixGroupElement, HoprPixCommitmentProof>> =
            SsaClientCommitmentMessage::new_multiple::<HoprPixSpec>(session_id, commitment)?;

        // PIX commits to constant terms only, so every message carries coefficient index 0 — the
        // wire format still admits others, nothing produces them. 2048 commitments do not fit in
        // one packet, so the pass spans many messages.
        assert!(messages.len() > 1);
        assert!(
            messages.iter().all(|m| m.coefficient_index == 0),
            "only constant-term commitments are ever emitted"
        );

        // Between them they must carry exactly one commitment per polynomial.
        let total: usize = messages.iter().map(|m| m.coefficient_commitments.len()).sum();
        assert_eq!(2048, total);
        let distinct: std::collections::BTreeSet<_> = messages
            .iter()
            .flat_map(|m| m.coefficient_commitments.keys().copied())
            .collect();
        assert_eq!(2048, distinct.len(), "each polynomial must be committed exactly once");

        // The proof of knowledge rides on every constant-term message: presence is implied by the
        // coefficient index rather than a flag, so the two must never disagree.
        assert!(
            messages.iter().all(|m| m.commitment_proof.is_some()),
            "the proof must accompany every constant-term message"
        );

        let mut max_encoded_size = 0;

        for message in messages {
            let msg_1 = StartProtocol::<
                DummySessionId,
                String,
                u8,
                HoprPixGroupElement,
                HoprPixCommitmentProof,
                MinimalDeposit,
            >::SsaCommit(message);

            let (tag, encoded) = msg_1.clone().encode()?;
            let expected: Tag =
                StartProtocol::<(), (), (), HoprPixGroupElement, HoprPixCommitmentProof, MinimalDeposit>::START_PROTOCOL_MESSAGE_TAG;
            assert_eq!(tag, expected);

            assert!(
                encoded.len() <= ApplicationData::PAYLOAD_SIZE,
                "encoded SsaCommit message ({} bytes) exceeds PAYLOAD_SIZE ({})",
                encoded.len(),
                ApplicationData::PAYLOAD_SIZE
            );
            max_encoded_size = max_encoded_size.max(encoded.len());

            let msg_2 = StartProtocol::<
                DummySessionId,
                String,
                u8,
                HoprPixGroupElement,
                HoprPixCommitmentProof,
                MinimalDeposit,
            >::decode(tag, &encoded)?;
            assert_eq!(msg_1, msg_2);
        }

        // The packing must be tight: the largest encoded message must leave less than one entry's
        // worth of headroom, or `new_multiple` is under-filling packets and emitting more of them
        // than the cycle needs.
        let per_entry = size_of::<hopr_protocol_pix::PolynomialIndex>()
            + StartProtocol::<DummySessionId, (), (), HoprPixGroupElement, HoprPixCommitmentProof, MinimalDeposit>::PIX_COEFF_COMMITMENT_REPR_SIZE;
        let headroom = ApplicationData::PAYLOAD_SIZE - max_encoded_size;
        assert!(
            headroom < per_entry,
            "largest encoded SsaCommit ({max_encoded_size} bytes) leaves {headroom} bytes of headroom, enough for \
             another {per_entry}-byte entry"
        );

        Ok(())
    }

    /// The whole commitment is `polys` constant terms, so the message count is decided purely by
    /// how many fit in a packet alongside the proof of knowledge. That bound is what
    /// `MIN_COMMITMENTS_PER_SSA_COMMIT_MSG` in `transport/session/src/manager.rs` mirrors to size
    /// the Start ingress channel, where an overflow silently kills a cycle — so it is worth
    /// pinning here rather than leaving it an implementation detail of `new_multiple`.
    #[test]
    fn start_protocol_ssa_commit_messages_should_cover_every_polynomial_exactly_once() -> anyhow::Result<()> {
        const POLYS: u16 = 2048;
        const THRESHOLD: u8 = 64;

        let generator = SsaShareGenerator::<HoprPixSpec>::new(SsaGeneratorConfig {
            polynomials_per_ssa: POLYS,
            threshold: THRESHOLD,
            surplus_shares: 0,
        });
        let pseudonym = SimplePseudonym::random();
        let commitment = generator.new_ssa_commitment(&pseudonym, SsaIndex::MIN)?;

        type DummySessionId = [u8; 20];
        let session_id: DummySessionId = Default::default();
        let messages: Vec<SsaClientCommitmentMessage<DummySessionId, HoprPixGroupElement, HoprPixCommitmentProof>> =
            SsaClientCommitmentMessage::new_multiple::<HoprPixSpec>(session_id, commitment)?;

        // Every polynomial committed exactly once, no duplicates and no omissions.
        let mut seen = std::collections::BTreeMap::<hopr_protocol_pix::PolynomialIndex, usize>::new();
        for message in &messages {
            for poly_index in message.coefficient_commitments.keys() {
                *seen.entry(*poly_index).or_default() += 1;
            }
        }
        assert_eq!(POLYS as usize, seen.len(), "every polynomial must be committed");
        assert!(
            seen.values().all(|&count| count == 1),
            "no polynomial may be committed twice — the Exit rejects the second as a duplicate"
        );

        // Every message but the last must be packed to the same width, and that width is the
        // per-message figure the channel sizing is derived from.
        let widths: Vec<usize> = messages.iter().map(|m| m.coefficient_commitments.len()).collect();
        let full = widths[0];
        assert!(
            widths[..widths.len() - 1].iter().all(|&w| w == full),
            "all but the trailing message must be full, got {widths:?}"
        );
        assert_eq!(
            messages.len(),
            (POLYS as usize).div_ceil(full),
            "the message count must be exactly what the packing implies"
        );

        Ok(())
    }

    #[test]
    fn start_protocol_keep_alive_truncated_lengths_should_not_panic() {
        let msg =
            StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::KeepAlive(KeepAliveMessage {
                session_id: "test-session".to_string(),
                flags: None.into(),
                additional_data: 0,
            });
        let (tag, encoded) = msg.encode().expect("encode must succeed");
        let full_len = encoded.len();

        for trunc_len in 4..full_len {
            let result = StartProtocol::<String, String, u8, Box<[u8]>, Box<[u8]>, MinimalDeposit>::decode(
                tag,
                &encoded[..trunc_len],
            );
            assert!(
                result.is_err(),
                "truncated keep-alive at length {trunc_len}/{full_len} should return error, got {result:?}"
            );
        }
    }
}
