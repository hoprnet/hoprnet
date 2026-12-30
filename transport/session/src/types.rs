use std::{
    convert::Into,
    fmt::Debug,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use futures::{SinkExt, StreamExt, TryStreamExt};
use hopr_api::{
    OffchainPublicKey,
    node::PixDepositData,
    types::{
        internal::{prelude::HoprPseudonym, routing::DestinationRouting},
        primitive::errors::GeneralError,
    },
};
use hopr_crypto_packet::{
    HoprPixSpec,
    prelude::{HoprPixCommitmentProof, HoprPixGroupElement},
};
use hopr_protocol_app::prelude::{ApplicationData, ApplicationDataIn, ApplicationDataOut, ReservedTag, Tag};
use hopr_protocol_pix::{PixParams, PixSpec, SsaId, SsaRecoveryProgress};
#[cfg(feature = "telemetry")]
use hopr_protocol_session::NoopTracker;
use hopr_protocol_session::{
    AcknowledgementMode, AcknowledgementState, AcknowledgementStateConfig, FrameLossSignal, ReliableSocket,
    SegmentRequest, SeqIndicator, SessionSocketConfig, StreamProgress, UnreliableSocket,
    flow_control::{DeliveryClock, DeliveryMeter, DeliveryTap, FlowControlConfig},
    session_frame_size,
};
use hopr_protocol_start::{StartErrorReason, StartProtocol};
use hopr_utils::network_types::utils::{AsyncWriteSink, DuplexIO};
use tracing::{debug, warn};

use crate::{
    Capabilities, Capability, SESSION_MTU,
    balancer::BalancerStateValues,
    errors::{SessionManagerError, TransportSessionError},
    flow_control::{PacedWriter, SurbSupply},
};

/// Wrapper for [`Capabilities`] that makes conversion to/from `u8` possible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HoprSessionCapabilities(pub Capabilities);

impl HoprSessionCapabilities {
    pub fn empty() -> Self {
        Self(Capabilities::empty())
    }
}

/// Bits that no known [`Capability`] uses are ignored, but a malformed combination of known flags is still rejected.
impl TryFrom<u8> for HoprSessionCapabilities {
    type Error = GeneralError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        let known = value & Capabilities::full().bits();
        if known != value {
            debug!(
                dropped_bits = format!("{:#010b}", value & !known),
                "ignoring unknown session capabilities"
            );
        }
        Capabilities::new(known)
            .map(Self)
            .map_err(|_| GeneralError::ParseError("capabilities".into()))
    }
}

impl From<HoprSessionCapabilities> for u8 {
    fn from(value: HoprSessionCapabilities) -> Self {
        *value.0.as_ref()
    }
}

impl From<HoprSessionCapabilities> for Capabilities {
    fn from(value: HoprSessionCapabilities) -> Self {
        value.0
    }
}

impl From<Capabilities> for HoprSessionCapabilities {
    fn from(value: Capabilities) -> Self {
        Self(value)
    }
}

impl AsRef<Capabilities> for HoprSessionCapabilities {
    fn as_ref(&self) -> &Capabilities {
        &self.0
    }
}

/// Start protocol instantiation for HOPR.
pub type HoprStartProtocol = StartProtocol<
    SessionId,
    SessionTarget,
    HoprSessionCapabilities,
    HoprPixGroupElement,
    HoprPixCommitmentProof,
    HoprPixDepositPayload,
>;

/// The deposit data a [deposit pool](hopr_api::chain::DepositPool) produced for one batch of SSAs.
///
/// This is what the Exit *collects*, not what it sends: the pool answers a
/// [`PixDepositDataRequest`](hopr_api::node::PixDepositDataRequest) with one
/// [`PixDepositData`] per requested [`PixAddressId`](hopr_api::node::PixAddressId), delivered one at
/// a time over the `deposit_data_created` channel, so a batch arrives as a flat list rather than as
/// anything keyed. [`deposit_data_for_batch`] turns it into the per-SSA map an `SsaRequest` carries.
pub type HoprPixDepositData = Vec<PixDepositData>;

/// The deposit data for a *single* SSA, as it travels inside an `SsaRequest`.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct HoprPixDepositPayload(#[serde(with = "serde_bytes")] pub Box<[u8]>);

/// Turns the deposit data a pool produced for a batch into the per-SSA map an `SsaRequest` carries.
///
/// Every SSA in the batch must come out of this with an entry, and the absence of one is fatal — see
/// [`MissingDepositData`](crate::errors::SessionManagerError::MissingDepositData) for why the batch
/// cannot simply travel short. An *empty* entry is not an absent one: a pool with nothing to attach
/// says so by answering with empty data, which is a value
/// ([`PixDepositData::is_empty`]) and travels fine.
///
/// Entries the batch has no place for — another Session's, an SSA outside this batch, a second answer
/// for an index already answered — are dropped and reported. They are not themselves fatal: what they
/// are evidence of is, and the gap they leave behind is what fails.
pub(crate) fn deposit_data_for_batch(
    session_id: &SessionId,
    batch: &[hopr_protocol_pix::SsaIndex],
    deposit_data: HoprPixDepositData,
) -> Result<std::collections::HashMap<hopr_protocol_pix::SsaIndex, HoprPixDepositPayload>, SessionManagerError> {
    let mut out = std::collections::HashMap::with_capacity(batch.len());
    let (mut foreign, mut duplicate) = (0usize, 0usize);

    for entry in deposit_data {
        let ssa_index = entry.id.ssa_index();
        if &entry.id.session_id() != session_id || !batch.contains(&ssa_index) {
            foreign += 1;
            continue;
        }
        if out.insert(ssa_index, HoprPixDepositPayload(entry.data)).is_some() {
            duplicate += 1;
        }
    }

    if foreign > 0 || duplicate > 0 {
        warn!(
            %session_id,
            requested = batch.len(),
            usable = out.len(),
            foreign,
            duplicate,
            "deposit pool answered with entries this batch has no place for"
        );
    }

    let missing = batch.iter().filter(|i| !out.contains_key(i)).collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(SessionManagerError::MissingDepositData(format!(
            "session {session_id} is missing deposit data for {} of {} SSAs in the batch: {missing:?} ({foreign} \
             entries were for other SSAs, {duplicate} were repeats)",
            missing.len(),
            batch.len(),
        )));
    }

    Ok(out)
}

/// Quota per single SSA in bytes.
///
/// The quota in bytes has only informative value for the user - the volume of Exit -> Entry data
/// one SSA cycle carries, which is what a single deposit pays for.
///
/// Not the volume at which the Exit *recovers* the SSA private key: recovery needs
/// `polys × threshold` useful shares, and so happens before the cycle drains. The quota covers the
/// whole cycle, surplus included — see [`pix_params_to_quota`].
///
/// The SessionManager always counts in packets, not in bytes, when it comes to quota management.
/// [`PIX_QUOTA_BYTES_PER_SHARE`] is the one conversion between the two.
pub type SsaQuota = u64;

/// Bytes of quota one PIX share is priced at: the Session data the packet it rides on can carry.
///
/// [`SESSION_MTU`] rather than `HoprPacket::PAYLOAD_SIZE`, because a Session packet carries one
/// segment and the rest of the HOPR payload is SURBs or padding. Every conversion between a quota
/// and a packet count goes through this, so the two stay in step.
pub const PIX_QUOTA_BYTES_PER_SHARE: SsaQuota = SESSION_MTU as SsaQuota;

/// What a single SSA deposit buys: every Exit → Entry Session byte the cycle can carry.
///
/// Counts [`PixParams::emitted_shares_per_poly`], i.e. `threshold + surplus`, and not the threshold
/// alone. A polynomial leaves the generator's queue only once it has emitted `threshold + surplus`
/// shares (`SsaShareGenerator::next_share`), whether or not any were lost, and each share rides back
/// on one Exit → Entry data packet — so this is exactly the traffic the Exit serves per cycle.
/// Charging the threshold alone left the surplus unpaid, which at the deployed 3.47× factor is 71 %
/// of all Exit → Entry traffic.
///
/// The surplus is insurance the Entry buys against share loss, and it is billed like insurance: on
/// purchase, not on claim. One deposit per cycle at this rate is what makes paid-for equal served.
///
/// The other half of that equality lives in the generator's own tests
/// (`drain_shares_by_polynomial` in `hopr-protocol-pix`), which pin a cycle's emission at
/// `polys × (threshold + surplus)`. Change either expression and the other has to move with it.
pub(crate) const fn pix_params_to_quota(params: &PixParams) -> SsaQuota {
    params.polys_per_ssa() as SsaQuota * params.emitted_shares_per_poly() as SsaQuota * PIX_QUOTA_BYTES_PER_SHARE
}

/// Default number of polynomials ("SSA parts") a single SSA is split into.
///
/// This is the single source of truth for the Entry-side generator dimension
/// (`PixGlobalConfig::num_ssa_parts`) and for the Exit-side acceptance policy
/// ([`IncomingSessionPixConfig::quota_range`](crate::IncomingSessionPixConfig::quota_range)).
/// Both must be derived from it so the two cannot drift apart: the Exit computes the
/// offered quota as `polys × (shares + surplus) × SESSION_MTU` and rejects the Session if neither
/// it nor an allowed dynamic batch brings the total inside the configured range. At the default
/// batch ceiling of one, a hard-coded range that no longer matches the dimension defaults makes
/// every PIX Session fail to establish.
///
/// ## Choosing the split
///
/// For a fixed useful-share count `U = polys × threshold` the *product* is pinned, so the split
/// between the two is free — but the costs scale differently, and dropping the non-constant
/// coefficient commitments (see [`hopr_protocol_pix::SsaPartCommitment`]) changed which way they
/// pull:
///
/// * Commitment wire volume and Exit ingest are one commitment per polynomial — **linear in `polys`**, and formerly
///   `polys × threshold`. Ingest is dominated by point decompression plus the cofactor-8 subgroup check.
/// * Reconstructor commitment memory is likewise `polys`, no longer `U`.
/// * Share verification is one scalar multiplication per *polynomial*, not `O(threshold)` per share. It used to be `U ×
///   threshold` and is now simply `polys`.
/// * Interpolating a polynomial is `O(threshold²)` field operations, and there are `polys` of them — `U × threshold`,
///   **linear in `threshold`**, and it is field arithmetic rather than curve arithmetic.
/// * Detection of a dishonest Entry takes `threshold` return packets, since a share set is only checked once it
///   interpolates.
/// * On the **Entry**, `SsaShareGenerator::next_share` evaluates a `threshold`-wide polynomial by Horner for every
///   share it emits — `U × threshold` again. This is much the smaller of the two per-share terms, but it is not zero,
///   and describing the Entry as threshold-free (as this list once did) is wrong.
///
/// So raising `threshold` (and lowering `polys`) buys a proportionally smaller commitment phase at
/// the cost of more interpolation, later fault detection and more Entry evaluation.
///
/// Both sides have since been measured — see [`hopr_protocol_pix::DEFAULT_POLY_THRESHOLD`] for the
/// tables. The objective is **Exit reconstruction capacity**, because the Exit serves 10–30 clients
/// while an Entry serves only itself, and on that measure the Exit-only optimum sits around 54 and
/// is flat within 0.5 % from 48 to 64. The deployed split has since moved below that, to 32, for a
/// reason the cost model does not weigh: the surplus is a *ratio* of the threshold, so a lower
/// threshold makes the 50 %-loss configuration cheaper in absolute quota even though it costs the
/// Exit more per share. The tables there carry that reading.
///
/// The quota is fixed by `polys × (threshold + surplus)`, so the split can be re-tuned without
/// touching session negotiation as long as that product holds.
///
/// ## Why this is an alias
///
/// The generator that produces the shares lives in `hopr-protocol-pix` and carries its own
/// defaults, so the split existed as two independent literals — and they drifted: this side was
/// re-tuned to `8192 × 64` while the pix crate stayed at a threshold of 128, which made
/// [`hopr_protocol_pix::SsaGeneratorConfig::default`] imply a 1.01 GiB quota, outside the very
/// range derived below. Four benchmarks had grown comments explaining which of the two to
/// believe. Aliasing removes the choice.
pub const DEFAULT_PIX_POLYS_PER_SSA: u16 = hopr_protocol_pix::DEFAULT_POLYS_PER_SSA;

/// Default number of shares required to reconstruct a single SSA part.
///
/// See [`DEFAULT_PIX_POLYS_PER_SSA`] for why this is shared between both sides, why it is kept
/// small relative to the polynomial count, and why it is an alias rather than a literal.
pub const DEFAULT_PIX_SHARES_PER_POLY: u8 = hopr_protocol_pix::DEFAULT_POLY_THRESHOLD;

/// Default number of shares emitted per SSA part beyond [`DEFAULT_PIX_SHARES_PER_POLY`].
///
/// An alias for the same reason as its two siblings, and with more riding on it than they have: the
/// surplus is part of [`DEFAULT_PIX_SSA_QUOTA`], so a second, disagreeing default would not merely
/// mis-describe a cycle — it would price one.
pub const DEFAULT_PIX_SURPLUS_SHARES: u8 = hopr_protocol_pix::DEFAULT_SURPLUS_SHARES;

/// The elliptic curve suite this build instantiates PIX over, as announced to peers.
///
/// A property of how the node was compiled — `pix-bjj` or `pix-secp256k1` on `hopr-crypto-packet`
/// — not of its configuration, so it is read off the spec rather than named again here. Peers that
/// disagree about it cannot exchange PIX commitments at all, because every curve-sized field on the
/// wire changes width with it; announcing it is what turns that into a refused Session instead of
/// undecodable traffic.
pub const LOCAL_PIX_SUITE: hopr_protocol_pix::PixSuite = <HoprPixSpec as PixSpec>::PIX_SUITE;

/// The three defaults and the local curve suite, as the single set both nodes must agree on.
///
/// The `match` is a compile-time range check: defaults that fall outside what
/// [`PixParams::try_new`] accepts fail the build rather than every Session.
pub(crate) const DEFAULT_PIX_PARAMS: PixParams = match PixParams::try_new(
    DEFAULT_PIX_POLYS_PER_SSA,
    DEFAULT_PIX_SHARES_PER_POLY,
    DEFAULT_PIX_SURPLUS_SHARES,
    LOCAL_PIX_SUITE,
) {
    Ok(params) => params,
    Err(_) => panic!("default PIX dimensions must be within the protocol ranges"),
};

/// Nominal per-SSA data quota implied by the default PIX dimensions.
///
/// This is the amount of Exit → Entry data covered by a single SSA deposit when both
/// nodes run the default PIX configuration.
pub const DEFAULT_PIX_SSA_QUOTA: SsaQuota = pix_params_to_quota(&DEFAULT_PIX_PARAMS);

/// Divisor applied to [`DEFAULT_PIX_SSA_QUOTA`] to obtain the lower bound of the default
/// [`quota_range`](crate::IncomingSessionPixConfig::quota_range).
///
/// Preserves the 4× span the range had when its bounds were hard-coded.
pub(crate) const DEFAULT_PIX_QUOTA_RANGE_SPAN: SsaQuota = 4;

/// Representation of a data quota per SSA agreed upon during the Session establishment.
///
/// No longer `Copy`: [`deposit_data`](Self::deposit_data) owns its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgreedSsaQuota {
    /// ID of the SSA.
    pub ssa_id: SsaId<HoprPseudonym>,
    /// Deposit address of the SSA.
    pub deposit_address: <HoprPixSpec as PixSpec>::DepositAddress,
    /// Quota of the SSA in bytes.
    pub quota_per_ssa: SsaQuota,
    /// Deposit data the pool produced for this SSA.
    ///
    /// Both nodes end up holding the same value by different routes: the Entry rebuilds it from the
    /// `SsaRequest` it just decoded, the Exit recalls what it sent for this index. Empty when the pool
    /// produced nothing for this SSA — the field is not optional, because a pool that has no deposit
    /// data to attach and one that failed to attach it are the same thing to a reader, and
    /// [`PixDepositData::is_empty`] already says which it is.
    pub deposit_data: PixDepositData,
}

/// Events raised by the [`crate::manager::SessionManager`] in response to received PIX messages.
#[derive(Debug)]
pub enum HoprSessionOutPixEvent {
    /// Event raised by the [`crate::manager::SessionManager`] of an Entry node can deposit funds to an SSA for the
    /// agreed data quota.
    ReadyToDeposit(AgreedSsaQuota),
    /// Event raised by the [`crate::manager::SessionManager`] of an Exit node, whenever it knows a new SSA and expects
    /// funds to be deposited.
    ///
    /// The attached sender is used to deliver updates once the deposit is completed.
    DepositNeeded(AgreedSsaQuota, hopr_api::node::DepositUpdated),
    /// Event raised by the [`crate::manager::SessionManager`] of an Exit node before it requests
    /// commitments for a batch of SSAs, asking the deposit pool for the data to attach to them.
    ///
    /// The Exit waits [`DEPOSIT_DATA_REQUEST_TIMEOUT`](crate::DEPOSIT_DATA_REQUEST_TIMEOUT) for one
    /// answer per requested id, and a shortfall is *fatal*: the SSA request fails and the Session
    /// is closed, with [`ClosureReason::DepositPoolTooSlow`] for a missed deadline and
    /// [`ClosureReason::MissingDepositData`] for the other causes. A pool with nothing to attach must
    /// therefore answer with *empty* data rather than stay silent — empty is a value, silence is not.
    ///
    /// A listener that cannot answer at all should drop the attached sender: that ends the wait
    /// immediately and fails the request now, whereas holding it costs every SSA request the full
    /// timeout before failing anyway. A sender dropped before every id was answered is read as a fault
    /// of this node, so the Entry is told with a permanent reason and does not retry.
    DepositDataRequest(hopr_api::node::PixDepositDataRequest),
}

/// Events received by the [`crate::manager::SessionManager`] in reaction to received shares from the packet pipeline.
#[derive(Debug, Clone)]
pub enum HoprSessionInPixEvent {
    /// Informs the [`crate::manager::SessionManager`] that an SSA was fully recovered.
    SsaRecovered(SsaId<HoprPseudonym>),
    /// Informs the [`crate::manager::SessionManager`] that the early recovery threshold was reached
    /// for an SSA — the next SSA request can be made.
    SsaAlmostRecovered(SsaId<HoprPseudonym>),
    /// Informs the [`crate::manager::SessionManager`] that unverifiable shares were encountered.
    ///
    /// Carries the reconstructor's running total for the SSA rather than a delta: shares for one
    /// cycle reach the Exit over whichever return path is available, so no single relayer's count is
    /// the whole story, and an absolute total makes a duplicated or reordered report harmless.
    UnverifiableShares {
        ssa_id: SsaId<HoprPseudonym>,
        observed_total: u64,
        /// Relayer that carried the offending share, for attribution in the close log.
        peer: OffchainPublicKey,
    },
    /// Reports how far an SSA has got towards recovery.
    ///
    /// Unlike the others this is paced by traffic rather than by lifecycle transitions, and it is
    /// what keeps a funded Session's egress flowing — the gate stops serving a cycle that shows no
    /// progress. Delivered without backpressure for that reason; see
    /// `SessionPixSupervisorHandle::try_send_progress`.
    RecoveryProgress(SsaRecoveryProgress<HoprPseudonym>),
}

impl HoprSessionInPixEvent {
    /// Extracts the pseudonym of the SSA that might map to an existing Session.
    pub fn pseudonym(&self) -> &HoprPseudonym {
        match self {
            HoprSessionInPixEvent::SsaRecovered(ssa_id) => ssa_id.pseudonym(),
            HoprSessionInPixEvent::SsaAlmostRecovered(ssa_id) => ssa_id.pseudonym(),
            HoprSessionInPixEvent::UnverifiableShares { ssa_id, .. } => ssa_id.pseudonym(),
            HoprSessionInPixEvent::RecoveryProgress(progress) => progress.ssa_id.pseudonym(),
        }
    }
}

/// Constant application tag used for all sessions.
/// Previously tags were dynamically allocated per session.
pub const SESSION_APPLICATION_TAG: Tag = Tag::Reserved(ReservedTag::Session as u64);

/// [`SessionId`], [`ServiceId`], and [`SessionTarget`] are provided by `hopr-types` and
/// re-exported here via `hopr-utils`, so they match the published `hopr-api` session types.
///
/// - `SessionId` is a type alias for `HoprPseudonym` (a constant application tag is used for all sessions instead
///   of dynamically allocating tags).
/// - `ServiceId` identifies a service local to the Exit node (e.g. Cover Traffic).
/// - `SessionTarget` describes where data received over the session is forwarded.
pub use hopr_utils::network_types::types::{ServiceId, SessionId, SessionTarget};

pub(crate) fn caps_to_ack_mode(caps: Capabilities) -> AcknowledgementMode {
    if caps.contains(Capability::RetransmissionAck | Capability::RetransmissionNack) {
        AcknowledgementMode::Both
    } else if caps.contains(Capability::RetransmissionAck) {
        AcknowledgementMode::Full
    } else {
        AcknowledgementMode::Partial
    }
}

/// Indicates the closure reason of a [`HoprSession`].
///
/// Delivered to the `on_close` callback a Session is constructed with — see
/// [`HoprSession::new`] — and to the `SessionManager`'s closure notifier, so a caller has to be able
/// to name this type to write either.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::Display)]
pub enum ClosureReason {
    /// Write-half of the Session has been closed.
    WriteClosed,
    /// Read-part of the Session has been closed (encountered empty read).
    EmptyRead,
    /// Session has been evicted from the cache due to inactivity or capacity reasons.
    Eviction,
    /// Deposit to an SSA has not been made on-time on a PIX-enabled Session.
    UnrealizedDeposit,
    /// The local deposit pool cannot supply the deposit data an SSA batch needs: nothing listens for the
    /// request, the pool closed its replies before answering everything, or it answered for other SSAs.
    ///
    /// Exit-side and locally caused, unlike [`UnrealizedDeposit`](Self::UnrealizedDeposit) which is
    /// the Entry failing to pay. Kept apart from it for exactly that reason: the two look alike from
    /// the outside — a PIX Session that stopped — and point at opposite nodes.
    MissingDepositData,
    /// The local deposit pool was too slow for the SSA batch, so the request was not sent: its request
    /// queue was full, it missed the deadline, or it answered after the commitment registrations had lapsed.
    ///
    /// Exit-side like [`MissingDepositData`](Self::MissingDepositData), but transient: the peer is not at
    /// fault and is told to retry.
    DepositPoolTooSlow,
    /// The PIX supervisor ended the Session — a recovery deadline elapsed, too many shares failed
    /// verification, or the supervisor itself became unavailable.
    ///
    /// Distinct from [`UnrealizedDeposit`](Self::UnrealizedDeposit) and
    /// [`MissingDepositData`](Self::MissingDepositData), which name the two PIX failures an operator
    /// can act on directly; the rest are collapsed here and distinguished in telemetry by the
    /// supervisor's own close reason. The exception is the Exit's close on an unproven SSA commitment,
    /// which does not come from the supervisor, so `hopr_pix_closures_total` does not count it.
    PixFailure,
}

/// Helper trait to allow Box aliasing
trait AsyncReadWrite: futures::AsyncWrite + futures::AsyncRead + Send + Unpin {}
impl<T: futures::AsyncWrite + futures::AsyncRead + Send + Unpin> AsyncReadWrite for T {}

/// Wrapper for an incoming [`HoprSession`] carrying the [`SessionId`] and [`SessionTarget`]
/// extracted from the Start protocol during session establishment.
///
/// This is the published generic [`hopr_api::node::IncomingSession`] specialized to the
/// concrete [`HoprSession`] byte-stream.
pub type IncomingSession = hopr_api::node::IncomingSession<HoprSession>;

/// Where a [`SessionAdmissionRequest`](hopr_api::node::SessionAdmissionRequest)'s answer is delivered.
///
/// The error is a string rather than the session server's own type because that type is chosen by
/// whoever installs the server and is unnameable from here — the same erasure the session-server
/// wiring already performs when it logs a processing failure. The message is for the Exit's own
/// operator; the peer is told only [`StartErrorReason::TargetNotAdmitted`].
///
/// [`StartErrorReason::TargetNotAdmitted`]: hopr_protocol_start::StartErrorReason::TargetNotAdmitted
pub type SessionAdmissionReply =
    futures::channel::oneshot::Sender<Result<hopr_api::node::SessionAdmissionDecision, String>>;

/// How the [`SessionManager`](crate::SessionManager) reaches whoever decides admission.
///
/// Bounded, and deliberately so: an unanswered request is a refused Session rather than an
/// unbounded queue of peers waiting on a session server that has stopped keeping up.
pub type SessionAdmissionSink =
    futures::channel::mpsc::Sender<(hopr_api::node::SessionAdmissionRequest, SessionAdmissionReply)>;

/// Names one admission of a pseudonym into the SURB store's admitted class.
///
/// A pseudonym is client-chosen and freely reusable, so successive Sessions can be established on
/// the same one, and the store's admitted class holds at most one ring per pseudonym. The token is
/// what lets a [`retire`](SurbAdmissionControl::retire) be matched to the admission it belongs to:
/// [`admit`](SurbAdmissionControl::admit) returns a fresh token each time it is called, and a
/// retire whose token no longer names the pseudonym's current admission is a no-op. Without that
/// match, a teardown that deferred its retire past the packet pipeline's SURB-resolution window
/// could invalidate a *successor* Session's already-admitted ring, silently degrading its return
/// path (hoprnet#8515).
///
/// The value is opaque on purpose: callers thread it from `admit` to `retire` without reading it,
/// so the store is free to change how admissions are numbered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct AdmissionToken(u64);

impl AdmissionToken {
    /// The token of an admission that never happened.
    ///
    /// Stores must never issue this value, so a retire carrying it matches nothing: it is what a
    /// teardown of a Session that was never committed — hence never admitted — passes through the
    /// seam, keeping every teardown wired to the same path without inventing a retire that could
    /// match a live admission.
    pub const NONE: Self = Self(0);

    /// Wraps the store's raw admission number back into a token.
    ///
    /// For the composition root bridging the two trait families: the store side deals in raw
    /// numbers, this crate in opaque tokens.
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    /// The store's raw admission number this token wraps.
    pub const fn into_raw(self) -> u64 {
        self.0
    }
}

/// Hands a [`SessionId`] in and out of the SURB store's admission classes.
///
/// Without it every SURB that arrives for a `Final` packet — including the ones an established
/// Session legitimately depends on — lands in the un-admitted quarantine class, which caps
/// pseudonyms at a few SURBs each and expires them quickly (hoprnet#8515). The manager calls
/// [`admit`](SurbAdmissionControl::admit) at the point a Session becomes established — the slot
/// guard's `commit`, not slot allocation, so that no peer is admitted before the Start handshake has
/// authenticated it — and [`retire`](SurbAdmissionControl::retire) at every teardown point.
///
/// Declared here rather than in the SURB store's own crate because the two crates depend on each
/// other the wrong way round: the store cannot name the session crate, and this crate cannot name
/// `hopr-protocol-hopr`. `hopr-transport` is the only crate that sees both, so it supplies the
/// implementation bridging the two. Both methods are expected to be cheap and non-blocking; the
/// store side is idempotent, so a retire for a pseudonym that was never admitted is a no-op.
///
/// [`retire`](SurbAdmissionControl::retire) may run some time after the teardown that asked for it
/// — the closing Session's own return-routed notification still needs its ring while the packet
/// pipeline resolves the route — and is therefore matched against the token `admit` returned: it
/// must be a no-op once `token` no longer names the pseudonym's current admission, because a
/// successor Session can have been admitted on the same pseudonym in the meantime.
pub trait SurbAdmissionControl: Send + Sync + 'static {
    /// Admits `pseudonym` into the store's admitted class, sized for `expected_surbs`, and returns
    /// the token naming this admission.
    ///
    /// `expected_surbs` is the Session's announced SURB buffer target, or the largest the node allows
    /// when the Entry announced none; the store owns the headroom arithmetic and the floor, so a value
    /// of `0` (target unknown) still yields a usable ring.
    /// Calling this twice for the same pseudonym must not discard what the admitted ring already
    /// holds, and invalidates the token the earlier admission returned.
    fn admit(&self, pseudonym: &SessionId, expected_surbs: usize) -> AdmissionToken;
    /// Returns `pseudonym` to the un-admitted class, on behalf of the admission `token` names.
    ///
    /// A no-op when `token` no longer names `pseudonym`'s current admission — a successor Session
    /// was admitted in the meantime, and its ring is not this retire's to release. Idempotent.
    fn retire(&self, pseudonym: &SessionId, token: AdmissionToken);

    /// Widens the ring of the admission `token` names to fit a target `expected_surbs` announced
    /// *after* establishment.
    ///
    /// The counterpart of [`admit`](Self::admit) for a target that changes mid-Session. A peer may
    /// raise its SURB balancer target and say so in a keep-alive; the gnosis_vpn client ramps from a
    /// ping tier to a main tier seconds after the Session opens (gnosis/gnosis_vpn#739). Without
    /// this, the ring keeps the target the Session was admitted with, and every SURB minted toward
    /// the larger one is evicted on arrival — under PIX, together with the share it carried.
    ///
    /// Like [`retire`](Self::retire), a `token` that no longer names the pseudonym's current
    /// admission is a no-op: a successor Session's ring is not this announcement's to widen. Widening
    /// must keep the resident SURBs and the admission number, so that the token the Session holds
    /// still names its admission and its teardown still releases it.
    ///
    /// Defaults to a no-op, for implementations that do not size a per-Session ring.
    fn raise_target(&self, _pseudonym: &SessionId, _token: AdmissionToken, _expected_surbs: usize) {}

    /// Starts a new SURB generation for `pseudonym`, so the counterparty drops the SURBs it holds for it.
    ///
    /// Called by an Entry before it repeats a `StartSession`. Defaults to a no-op.
    fn advance_generation(&self, _pseudonym: &SessionId) {}

    /// Pins `pseudonym`'s generation serial for as long as an outgoing Session uses it. Each call
    /// needs a matching [`release_generation`](Self::release_generation). Defaults to a no-op.
    fn hold_generation(&self, _pseudonym: &SessionId) {}

    /// Undoes one [`hold_generation`](Self::hold_generation). Defaults to a no-op.
    fn release_generation(&self, _pseudonym: &SessionId) {}
}

/// Receives the forward receipts an Exit sent for an outgoing Session.
///
/// Implemented by `hopr-transport`, which matches the tags against the packets it sent. Called from the
/// packet dispatch, so it must return quickly and may take only brief locks.
pub trait ForwardReceiptSink: Send + Sync + 'static {
    /// A receipt from the Exit of the Session `pseudonym`, with the `tags` it received in the intervals
    /// `first_seq..=seq`.
    fn receipts(&self, pseudonym: HoprPseudonym, seq: u32, first_seq: u32, tags: &[u32]);

    /// A Session under `pseudonym` that asked its Exit for receipts is established, as the Session instance
    /// `instance`: its packets are to be recorded, and whatever an earlier Session under the same pseudonym left is
    /// to be forgotten.
    fn session_started(&self, _pseudonym: HoprPseudonym, _instance: u64) {}

    /// The Session instance `instance` under `pseudonym` has ended: its packets are no longer recorded, unless a
    /// later instance has started under the pseudonym since.
    fn session_ended(&self, _pseudonym: HoprPseudonym, _instance: u64) {}
}

/// Configures the Session protocol socket over HOPR.
#[derive(Copy, Clone, Debug, PartialEq, Eq, smart_default::SmartDefault, serde::Serialize)]
pub struct HoprSessionConfig {
    /// Capabilities of the Session protocol socket.
    ///
    /// Default is no capabilities.
    #[default(Capabilities::empty())]
    pub capabilities: Capabilities,
    /// Expected frame size of the Session protocol socket.
    ///
    /// Clamped to the socket's supported frame size range — see
    /// [`session_frame_size`].
    ///
    /// Default is [`SESSION_MTU`], i.e. exactly one segment per frame.
    #[default(SESSION_MTU)]
    pub frame_mtu: usize,
    /// Maximum amount of time an incomplete frame can be kept in the buffer.
    ///
    /// Default is 800 ms
    #[default(Duration::from_millis(800))]
    #[serde(with = "humantime_serde")]
    pub frame_timeout: Duration,
    /// Maximum number of segments to buffer in the downstream transport.
    /// If 0 is given, the transport is unbuffered.
    ///
    /// Default is 0.
    #[default(0)]
    pub max_buffered_segments: usize,
    /// Maximum age of a data-path frame before it is discarded rather than delivered or
    /// retransmitted late.
    ///
    /// Distinct from [`Self::frame_timeout`]: `frame_timeout` bounds how long a missing frame is
    /// waited for, while `max_frame_age` bounds how stale a present frame can be. On the receive
    /// sequencer, positive values are clamped to at least [`Self::frame_timeout`] so buffered
    /// frames are not dropped before their gap wait expires. Requires [`Capability::Segmentation`];
    /// `None` and `Some(Duration::ZERO)` disable the bound.
    #[serde(default, with = "humantime_serde")]
    pub max_frame_age: Option<Duration>,
    /// Abandon the frame due next once this many later frames are waiting behind it.
    ///
    /// Head-of-line bound, distinct from [`Self::frame_timeout`]: that one waits for a frame that
    /// may still arrive, this bounds how much already-received data is held while it waits. `None`
    /// keeps the timeout as the only rule.
    pub max_frames_behind_gap: Option<usize>,
    /// First frame ID of the stream in both directions, set when this Session takes over a predecessor's;
    /// see [`SessionSocketConfig::stream_base`].
    ///
    /// Only the stateless socket supports a base; the manager does not set one on a stateful Session.
    /// Default is `None`: the stream starts at 1. Not serialised: it is wiring set by the manager from the
    /// Exit's `SessionResumed` message, not a Session property.
    #[serde(skip_serializing)]
    pub stream_base: Option<u32>,
}

/// Validates that session options are supported by the requested `capabilities`.
///
/// Called both in [`SessionManager::new_session`](crate::SessionManager::new_session) (before
/// starting a network handshake) and in [`HoprSession::new_with_surb_state`] (for direct socket
/// construction).
pub(crate) fn validate_session_options(
    capabilities: Capabilities,
    max_frame_age: Option<Duration>,
    flow_control: Option<&FlowControlConfig>,
) -> crate::errors::Result<()> {
    if flow_control.is_some() && !capabilities.contains(Capability::Segmentation | Capability::RetransmissionAck) {
        return Err(TransportSessionError::InvalidConfig(
            "flow_control requires Segmentation and RetransmissionAck capabilities".into(),
        ));
    }
    if max_frame_age.is_some_and(|age| !age.is_zero()) && !capabilities.contains(Capability::Segmentation) {
        return Err(TransportSessionError::InvalidConfig(
            "max_frame_age requires Segmentation capability".into(),
        ));
    }
    Ok(())
}

/// Converts a transport sink error into an [`std::io::Error`], keeping an `io::Error` (and its kind) as is.
fn into_io_error<E: std::error::Error + Send + Sync + 'static>(error: E) -> std::io::Error {
    let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(error);
    match boxed.downcast::<std::io::Error>() {
        Ok(io) => *io,
        Err(other) => std::io::Error::other(other),
    }
}

/// A write sink that stays failed once it has failed.
///
/// futures-util's `SinkExt::with` (`With::poll`, 0.3.34) drives its pending future with
/// `ready!(fut.poll(cx))?` and clears it only afterwards. When the closure's future resolves to `Err`,
/// the `?` returns early and the completed future stays in place, so the next `poll_ready` /
/// `poll_flush` / `poll_close` polls it again and panics (`Ready polled after completion`). The
/// Session's write path has several `.with` closures that rightly fail a cut write, so the outermost
/// sink is wrapped in this adapter: after the first error it never polls the inner sink again and
/// repeats the same error kind and message.
#[pin_project::pin_project]
pub(crate) struct FailedStaysFailed<S> {
    #[pin]
    inner: S,
    failed: Option<(std::io::ErrorKind, String)>,
}

impl<S> FailedStaysFailed<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self { inner, failed: None }
    }
}

impl<S, T> futures::Sink<T> for FailedStaysFailed<S>
where
    S: futures::Sink<T, Error = std::io::Error>,
{
    type Error = std::io::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.project();
        if let Some((kind, msg)) = this.failed {
            return Poll::Ready(Err(std::io::Error::new(*kind, msg.clone())));
        }
        let res = this.inner.poll_ready(cx);
        if let Poll::Ready(Err(e)) = &res {
            *this.failed = Some((e.kind(), e.to_string()));
        }
        res
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        let this = self.project();
        if let Some((kind, msg)) = this.failed {
            return Err(std::io::Error::new(*kind, msg.clone()));
        }
        let res = this.inner.start_send(item);
        if let Err(e) = &res {
            *this.failed = Some((e.kind(), e.to_string()));
        }
        res
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.project();
        if let Some((kind, msg)) = this.failed {
            return Poll::Ready(Err(std::io::Error::new(*kind, msg.clone())));
        }
        let res = this.inner.poll_flush(cx);
        if let Poll::Ready(Err(e)) = &res {
            *this.failed = Some((e.kind(), e.to_string()));
        }
        res
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.project();
        // Nothing more can be flushed after a failure; dropping the inner sink releases it.
        if this.failed.is_some() {
            return Poll::Ready(Ok(()));
        }
        let res = this.inner.poll_close(cx);
        if let Poll::Ready(Err(e)) = &res {
            *this.failed = Some((e.kind(), e.to_string()));
        }
        res
    }
}

/// Represents the Session protocol socket over HOPR.
///
/// This is essentially a HOPR-specific wrapper for [`ReliableSocket`] and [`UnreliableSocket`]
/// Session protocol sockets.
#[pin_project::pin_project]
pub struct HoprSession {
    id: SessionId,
    span: tracing::Span,
    #[pin]
    inner: Box<dyn AsyncReadWrite>,
    /// The progress of the stream on the stateless socket, see [`HoprSession::stream_progress`].
    stream_progress: Option<StreamProgress>,
    routing: DestinationRouting,
    cfg: HoprSessionConfig,
    on_close: Option<Box<dyn FnOnce(SessionId, ClosureReason) + Send + Sync>>,
    /// The slot instance the manager built this Session for; see [`HoprSession::slot_instance`].
    slot_instance: Option<u64>,
    /// The Exit's reason for closing this Session once established; see [`HoprSession::refusal`].
    refusal: Option<Arc<OnceLock<StartErrorReason>>>,
}

pub(crate) const SESSION_SOCKET_CAPACITY: usize = 16384;

impl HoprSession {
    /// Creates a new HOPR Session.
    ///
    /// It builds an [`futures::io::AsyncRead`] + [`futures::io::AsyncWrite`] transport
    /// from the given `hopr` interface and passing it to the appropriate [`UnreliableSocket`] or [`ReliableSocket`]
    /// based on the given `capabilities`.
    ///
    /// The `on_close` closure can be optionally called when the Session has been closed via `poll_close`.
    pub fn new<Tx, Rx>(
        id: SessionId,
        routing: DestinationRouting,
        cfg: HoprSessionConfig,
        hopr: (Tx, Rx),
        on_close: Option<Box<dyn FnOnce(SessionId, ClosureReason) + Send + Sync>>,
    ) -> Result<Self, TransportSessionError>
    where
        Tx: futures::Sink<(DestinationRouting, ApplicationDataOut)> + Send + Unpin + 'static,
        Rx: futures::Stream<Item = ApplicationDataIn> + Send + Unpin + 'static,
        Tx::Error: std::error::Error + Send + Sync + 'static,
    {
        Self::new_with_surb_state(id, routing, cfg, hopr, on_close, None, None, None)
    }

    /// Like [`new`](Self::new) but threads the SURB balancer state and the opt-in client-side
    /// flow-control config. `flow_control` = the client's [`FlowControlConfig`] for this session
    /// (`None` leaves it unpaced); `surb_mgmt` gives the window its anti-grief down-only SURB ceiling.
    /// The entry (sending) side passes `Some(..)` for it; sites without them pass `None`.
    ///
    /// `loss_signal` is the Exit's handle on the frames its socket fails to reassemble: the socket
    /// stamps it at every loss, so the Exit can react within seconds. It reaches only the sockets of
    /// Sessions with [`Capability::Segmentation`] (a raw Session has no frames to lose); `None`
    /// records nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_surb_state<Tx, Rx>(
        id: SessionId,
        routing: DestinationRouting,
        mut cfg: HoprSessionConfig,
        hopr: (Tx, Rx),
        on_close: Option<Box<dyn FnOnce(SessionId, ClosureReason) + Send + Sync>>,
        surb_mgmt: Option<Arc<BalancerStateValues>>,
        flow_control: Option<FlowControlConfig>,
        loss_signal: Option<Arc<FrameLossSignal>>,
    ) -> Result<Self, TransportSessionError>
    where
        Tx: futures::Sink<(DestinationRouting, ApplicationDataOut)> + Send + Unpin + 'static,
        Rx: futures::Stream<Item = ApplicationDataIn> + Send + Unpin + 'static,
        Tx::Error: std::error::Error + Send + Sync + 'static,
    {
        // Keep the same parent for socket workers and every later IO poll.
        let span = tracing::debug_span!("session", session_id = %id);
        let _entered = span.enter();
        if cfg.capabilities.contains(Capability::Segmentation) {
            let mut max_segments = (SeqIndicator::MAX + 1) as usize;
            if cfg.capabilities.contains(Capability::RetransmissionAck)
                || cfg.capabilities.contains(Capability::RetransmissionNack)
            {
                max_segments = max_segments
                    .min(SegmentRequest::<{ ApplicationData::PAYLOAD_SIZE }>::MAX_MISSING_SEGMENTS_PER_FRAME);
            }
            // Use the same effective frame size for the socket and its delivery accounting.
            cfg.frame_mtu = session_frame_size::<{ ApplicationData::PAYLOAD_SIZE }>(cfg.frame_mtu, max_segments);
        }
        let routing_clone = routing.clone();

        #[cfg(feature = "telemetry")]
        let (session_id_write, session_id_read) = (id, id);

        // Wrap the HOPR transport so that it appears as regular transport to the SessionSocket
        let transport = DuplexIO(
            AsyncWriteSink::<{ ApplicationData::PAYLOAD_SIZE }, _>(FailedStaysFailed::new(
                hopr.0.sink_map_err(into_io_error).with(move |buf: Box<[u8]>| {
                    #[cfg(feature = "telemetry")]
                    crate::telemetry::record_session_write(&session_id_write, buf.len());
                    // The Session protocol does not set any packet info on outgoing packets.
                    // However, the SessionManager on top usually overrides this.
                    futures::future::ready(
                        ApplicationData::new(SESSION_APPLICATION_TAG, buf.into_vec())
                            .map(|data| (routing_clone.clone(), ApplicationDataOut::with_no_packet_info(data)))
                            .map_err(std::io::Error::other),
                    )
                }),
            )),
            // The Session protocol ignores the packet info on incoming packets.
            // It is typically SessionManager's job to interpret those.
            hopr.1
                .map(move |data| {
                    #[cfg(feature = "telemetry")]
                    crate::telemetry::record_session_read(&session_id_read, data.data.plain_text.len());
                    Ok::<_, std::io::Error>(data.data.plain_text)
                })
                .into_async_read(),
        );

        // Reject unsupported combinations rather than silently ignoring options.
        validate_session_options(cfg.capabilities, cfg.max_frame_age, flow_control.as_ref())?;
        let can_retransmit = cfg.capabilities.contains(Capability::RetransmissionAck)
            || cfg.capabilities.contains(Capability::RetransmissionNack);

        // Based on the requested capabilities, see if we should use the Session protocol
        let mut stream_progress = None;
        let max_frame_age = cfg.max_frame_age.filter(|age| !age.is_zero());
        let inner: Box<dyn AsyncReadWrite> = if cfg.capabilities.contains(Capability::Segmentation) {
            let socket_cfg = SessionSocketConfig {
                frame_size: cfg.frame_mtu,
                frame_timeout: cfg.frame_timeout,
                capacity: SESSION_SOCKET_CAPACITY,
                flush_immediately: cfg.capabilities.contains(Capability::NoDelay),
                // Datagram-boundary preservation is stateless-only: the stateless branch below turns
                // it on for `NoDelay` sessions. The reliable socket must never run in datagram mode
                // (its NACK missing-segment bitmap cannot address the segments of an oversized
                // datagram frame), so it keeps `NoDelay`'s buffering behavior only.
                datagram: false,
                max_buffered_segments: cfg.max_buffered_segments,
                // Anti-bufferbloat staleness bound; applies to both stateless and reliable sockets.
                max_frame_age,
                // Head-of-line bound for stateless sessions.
                max_frames_behind_gap: cfg.max_frames_behind_gap,
                stream_base: cfg.stream_base,
                ..Default::default()
            };

            // Need to test the capabilities separately, because any Retransmission capability
            // implies Segmentation, and therefore `is_disjoint` would fail
            if can_retransmit {
                let fc = flow_control;

                // TODO: update config values
                let ack_cfg = AcknowledgementStateConfig {
                    // This is a very coarse assumption, that a single 3-hop packet
                    // takes on average 200 ms to deliver.
                    // We can no longer base this timeout on the number of hops because
                    // it is not known for SURB-based routing.
                    expected_packet_latency: Duration::from_millis(200),
                    mode: caps_to_ack_mode(cfg.capabilities),
                    backoff_base: 0.2,
                    max_incoming_frame_retries: 1,
                    // Under flow control the sender is paced to the SURB drain rate, so an un-acked
                    // frame is usually just a *delayed* ack on a temporarily-starved return path, not
                    // a genuine loss. The retry budget is a flow-control config knob (`frame_retries`,
                    // default 2 = original); a robust profile raises it so delayed frames recover
                    // instead of being abandoned (an abandoned frame leaves a gap → stream corruption).
                    // `.max(1)`: never drop the retry budget to 0 — an abandoned frame under
                    // reliable-mode flow control leaves a gap and corrupts the stream.
                    max_outgoing_frame_retries: fc.map(|c| c.frame_retries.max(1) as usize).unwrap_or(2),
                    // Retire an outgoing frame that is already too stale to be worth delivering,
                    // rather than spending the remaining retry budget on it.
                    max_frame_age,
                    ..Default::default()
                };

                debug!(
                    ?socket_cfg,
                    ?ack_cfg,
                    flow_control = fc.is_some(),
                    "opening new stateful session socket"
                );

                // Opt-in client-side flow control: when enabled, install the honest-clock tap on the
                // ack state and keep the paired clock to drive the paced writer.
                let (ack_state, flow_control) = match fc {
                    Some(fc_cfg) => {
                        let meter = DeliveryMeter::default();
                        let ack_state = AcknowledgementState::<{ ApplicationData::PAYLOAD_SIZE }>::new(id, ack_cfg)
                            .with_delivery_tap(DeliveryTap::new(meter.clone(), cfg.frame_mtu));
                        let clock = DeliveryClock::new(meter, Some(ack_cfg.expected_packet_latency));
                        (ack_state, Some((fc_cfg, clock)))
                    }
                    None => (
                        AcknowledgementState::<{ ApplicationData::PAYLOAD_SIZE }>::new(id, ack_cfg),
                        None,
                    ),
                };

                let socket = ReliableSocket::new(
                    transport,
                    ack_state,
                    socket_cfg,
                    loss_signal,
                    #[cfg(feature = "telemetry")]
                    NoopTracker,
                )?;

                match flow_control {
                    Some((fc_cfg, clock)) => {
                        let surb_state = surb_mgmt
                            .clone()
                            .unwrap_or_else(|| Arc::new(BalancerStateValues::default()));
                        let supply = SurbSupply::new(surb_state, cfg.frame_mtu);
                        debug!(?fc_cfg, "wrapping session socket with paced flow-control writer");
                        Box::new(PacedWriter::new(socket, fc_cfg, clock, supply))
                    }
                    None => Box::new(socket),
                }
            } else {
                // Stateless (unreliable) sockets support datagram-boundary preservation, driven by
                // `NoDelay` (UDP-like framing). See `Capability::NoDelay`.
                let socket_cfg = SessionSocketConfig {
                    datagram: cfg.capabilities.contains(Capability::NoDelay),
                    ..socket_cfg
                };
                debug!(?socket_cfg, "opening new stateless session socket");

                // Seeded from the stream base, so that a successor's base is never below this stream's own.
                let progress = socket_cfg
                    .stream_base
                    .map_or_else(StreamProgress::default, |base| StreamProgress::starting_at(base, base));
                stream_progress = Some(progress.clone());
                Box::new(
                    UnreliableSocket::<{ ApplicationData::PAYLOAD_SIZE }>::new_stateless_tracked(
                        id,
                        transport,
                        socket_cfg,
                        loss_signal,
                        Some(progress),
                        #[cfg(feature = "telemetry")]
                        NoopTracker,
                    )?,
                )
            }
        } else {
            debug!("opening raw session socket");
            Box::new(transport)
        };

        drop(_entered);
        Ok(Self {
            id,
            span,
            inner,
            stream_progress,
            routing,
            cfg,
            on_close,
            slot_instance: None,
            refusal: None,
        })
    }

    /// Binds this Session to the manager's slot instance it was built for, and to the cell the instance
    /// records the Exit's refusal in.
    pub(crate) fn with_slot_instance(mut self, instance_id: u64, refusal: Arc<OnceLock<StartErrorReason>>) -> Self {
        self.slot_instance = Some(instance_id);
        self.refusal = Some(refusal);
        self
    }

    /// Identifies the establishment of the manager's slot this Session object belongs to.
    ///
    /// A pseudonym ([`SessionId`]) can be taken by a successor Session while this object still exists.
    /// Handing this to [`SessionManager::close_session_instance`] closes only this Session, never a
    /// successor's. `None` for a Session not built by a [`SessionManager`].
    ///
    /// [`SessionManager`]: crate::SessionManager
    /// [`SessionManager::close_session_instance`]: crate::SessionManager::close_session_instance
    pub fn slot_instance(&self) -> Option<u64> {
        self.slot_instance
    }

    /// The reason the Exit gave when it closed this Session after it was established, e.g.
    /// [`StartErrorReason::Busy`].
    ///
    /// Meant to be read once a read returns 0 bytes, which is all the Session itself shows of the close.
    /// `None` when the Session ended without a reason from the Exit, and for a Session not built by a
    /// [`SessionManager`].
    ///
    /// Only meaningful on the Entry: nothing sets it on an Exit-side Session, where it is always `None`.
    /// For a Session the Exit names by Session ID (one that is not resumable), a late error about an earlier
    /// Session under the same pseudonym can close this one, and its reason is then reported here, because the
    /// wire format cannot name the instance.
    ///
    /// [`SessionManager`]: crate::SessionManager
    pub fn refusal(&self) -> Option<StartErrorReason> {
        self.refusal.as_ref().and_then(|cell| cell.get().copied())
    }

    /// The progress of this Session's stream, for a Session on the stateless frame-based socket.
    ///
    /// `None` for a raw Session (no [`Capability::Segmentation`]), which has no frames, and for a Session on the
    /// stateful socket. The handle stays valid, and keeps reading the last values, after the Session is gone.
    pub fn stream_progress(&self) -> Option<StreamProgress> {
        self.stream_progress.clone()
    }

    /// ID of this Session.
    pub fn id(&self) -> &SessionId {
        &self.id
    }

    /// Routing options used to deliver data.
    pub fn routing(&self) -> &DestinationRouting {
        &self.routing
    }

    /// Configuration of this Session.
    pub fn config(&self) -> &HoprSessionConfig {
        &self.cfg
    }
}

impl std::fmt::Debug for HoprSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("routing", &self.routing)
            .finish_non_exhaustive()
    }
}

impl futures::AsyncRead for HoprSession {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("Session::poll_read").entered();
        let read = futures::ready!(this.inner.poll_read(cx, buf))?;
        if read == 0 {
            tracing::trace!("hopr session empty read");
            // Empty read signals end of the socket, notify if needed
            if let Some(notifier) = this.on_close.take() {
                tracing::trace!("notifying read half closure of session");
                notifier(*this.id, ClosureReason::EmptyRead);
            }
        }
        Poll::Ready(Ok(read))
    }
}

impl futures::AsyncWrite for HoprSession {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("Session::poll_write").entered();
        this.inner.poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("Session::poll_flush").entered();
        this.inner.poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.project();
        let _entered = this.span.enter();
        let _poll = tracing::trace_span!("Session::poll_close").entered();
        futures::ready!(this.inner.poll_close(cx))?;
        tracing::trace!("hopr session closed");

        // The `Closing` telemetry state is not set here: this object may outlive its slot, and the
        // state is keyed by pseudonym, which a successor can hold. The manager sets it when it handles
        // the notification below, and only for the instance that sent it.

        if let Some(notifier) = this.on_close.take() {
            tracing::trace!("notifying write half closure of session");
            notifier(*this.id, ClosureReason::WriteClosed);
        }

        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "runtime-tokio")]
impl tokio::io::AsyncRead for HoprSession {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let slice = buf.initialize_unfilled();
        let n = std::task::ready!(futures::AsyncRead::poll_read(self.as_mut(), cx, slice))?;
        buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "runtime-tokio")]
impl tokio::io::AsyncWrite for HoprSession {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize, std::io::Error>> {
        futures::AsyncWrite::poll_write(self.as_mut(), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        futures::AsyncWrite::poll_flush(self.as_mut(), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        futures::AsyncWrite::poll_close(self.as_mut(), cx)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use futures::{AsyncReadExt, AsyncWriteExt, FutureExt};
    use hopr_api::types::{
        crypto::prelude::*,
        crypto_random::Randomizable,
        internal::{prelude::HoprPseudonym, routing::RoutingOptions},
        primitive::prelude::*,
    };
    use hopr_utils::network_types::prelude::SealedHost;

    use super::*;

    #[test]
    fn a_failed_sink_stays_failed_instead_of_repolling_its_with_future() {
        let inner = futures::sink::drain()
            .sink_map_err(|e: std::convert::Infallible| -> std::io::Error { match e {} })
            .with(|_: u8| {
                futures::future::err::<(), std::io::Error>(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "cut"))
            });
        let mut sink = Box::pin(FailedStaysFailed::new(inner));

        for _ in 0..2 {
            let err = sink
                .send(1u8)
                .now_or_never()
                .expect("ready")
                .expect_err("the write must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(err.to_string(), "cut");
            let err = sink
                .flush()
                .now_or_never()
                .expect("ready")
                .expect_err("the flush must fail");
            assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        }
        sink.close()
            .now_or_never()
            .expect("ready")
            .expect("close after a failure is Ok");
    }

    fn deposit_entry(session_id: &SessionId, ssa_index: u32, data: &[u8]) -> PixDepositData {
        PixDepositData::new(
            hopr_api::node::PixPoolId::ORIGINAL,
            hopr_api::node::PixAddressId::new(
                session_id,
                hopr_protocol_pix::SsaIndex::new(ssa_index).expect("non-zero"),
            ),
            data,
        )
    }

    /// The pool answers a batch as a flat list, in whatever order it produced the entries, so the
    /// transform has to key them itself — and pair each payload with the index its own `id` names,
    /// not with the position it arrived in.
    #[test]
    fn deposit_data_for_batch_should_key_payloads_by_their_own_ssa_index() -> anyhow::Result<()> {
        let session_id: SessionId = HoprPseudonym::random();
        let batch = [
            hopr_protocol_pix::SsaIndex::new(7).expect("non-zero"),
            hopr_protocol_pix::SsaIndex::new(8).expect("non-zero"),
        ];

        // Deliberately not in batch order: nothing promises the channel delivers them sorted.
        let out = deposit_data_for_batch(
            &session_id,
            &batch,
            vec![
                deposit_entry(&session_id, 8, b"eight"),
                deposit_entry(&session_id, 7, b"seven"),
            ],
        )?;

        assert_eq!(2, out.len());
        assert_eq!(
            Some(&HoprPixDepositPayload(b"seven".as_slice().into())),
            out.get(&batch[0])
        );
        assert_eq!(
            Some(&HoprPixDepositPayload(b"eight".as_slice().into())),
            out.get(&batch[1])
        );

        Ok(())
    }

    /// An answer must not be credited to an SSA it does not name, even when the index alone matches:
    /// a `PixAddressId` is the pseudonym *and* the index, and only both together identify the SSA.
    #[test]
    fn deposit_data_for_batch_should_drop_entries_outside_the_batch() -> anyhow::Result<()> {
        let session_id: SessionId = HoprPseudonym::random();
        let other_session: SessionId = HoprPseudonym::random();
        let batch = [hopr_protocol_pix::SsaIndex::new(7).expect("non-zero")];

        let out = deposit_data_for_batch(
            &session_id,
            &batch,
            vec![
                // Right Session, index the batch does not contain.
                deposit_entry(&session_id, 9, b"not in batch"),
                // Right index, but belonging to another Session.
                deposit_entry(&other_session, 7, b"wrong session"),
                deposit_entry(&session_id, 7, b"good"),
            ],
        )?;

        assert_eq!(1, out.len());
        assert_eq!(
            Some(&HoprPixDepositPayload(b"good".as_slice().into())),
            out.get(&batch[0])
        );

        Ok(())
    }

    /// An SSA with no answer fails the batch: the data only ever travels in the `SsaRequest` that
    /// carries the commitments, so an Entry that needed it would have no way to obtain it later.
    #[test]
    fn deposit_data_for_batch_should_reject_a_short_answer() -> anyhow::Result<()> {
        let session_id: SessionId = HoprPseudonym::random();
        let batch = [
            hopr_protocol_pix::SsaIndex::new(1).expect("non-zero"),
            hopr_protocol_pix::SsaIndex::new(2).expect("non-zero"),
        ];

        // One of two answered.
        assert!(matches!(
            deposit_data_for_batch(&session_id, &batch, vec![deposit_entry(&session_id, 2, b"only one")]),
            Err(SessionManagerError::MissingDepositData(_))
        ));

        // Nothing answered at all — the no-pool case.
        assert!(matches!(
            deposit_data_for_batch(&session_id, &batch, Vec::new()),
            Err(SessionManagerError::MissingDepositData(_))
        ));

        // An entry that is present but *empty* is an answer, not an absence: a pool with nothing to
        // attach says so this way, and the batch travels.
        let out = deposit_data_for_batch(
            &session_id,
            &batch,
            vec![deposit_entry(&session_id, 1, b""), deposit_entry(&session_id, 2, b"")],
        )?;
        assert_eq!(2, out.len());
        assert!(out.values().all(|payload| payload.0.is_empty()));

        Ok(())
    }

    // --- PIX quota tests ---

    /// The quota must count what the generator emits, not what the Exit needs to recover.
    ///
    /// This is one half of "paid-for equals served". The other half is
    /// `drain_shares_by_polynomial` in `hopr-protocol-pix`, which pins a cycle's emission at
    /// `polys × (threshold + surplus)` — the same expression. If one moves without the other, the
    /// Exit is either serving unpaid traffic or charging for traffic it never sends.
    #[test]
    fn quota_must_price_every_share_a_cycle_emits() -> anyhow::Result<()> {
        for (polys, threshold, surplus) in [(1u16, 2u8, 0u8), (8, 2, 2), (8192, 64, 32), (16192, 255, 255)] {
            let params = PixParams::try_new(polys, threshold, surplus, LOCAL_PIX_SUITE)?;
            assert_eq!(
                polys as u64 * (threshold as u64 + surplus as u64) * SESSION_MTU as u64,
                pix_params_to_quota(&params),
                "the quota must cover every share the cycle emits"
            );
        }
        Ok(())
    }

    /// A non-zero surplus must cost something. Before it was priced, these two were equal — which
    /// is exactly the state this guards against returning to.
    #[test]
    fn a_surplus_must_raise_the_quota_above_the_threshold_alone() -> anyhow::Result<()> {
        let threshold_only = pix_params_to_quota(&PixParams::try_new(8192, 64, 0, LOCAL_PIX_SUITE)?);
        let with_surplus = pix_params_to_quota(&PixParams::try_new(8192, 64, 32, LOCAL_PIX_SUITE)?);

        assert!(
            with_surplus > threshold_only,
            "a surplus of 32 must be charged for, got {with_surplus} against {threshold_only}"
        );
        assert_eq!(
            threshold_only * 3 / 2,
            with_surplus,
            "a surplus of half the threshold must cost half the threshold's quota again"
        );

        // And the same, at the surplus this node actually defaults to — sized for a 50 % share loss
        // rather than the `threshold / 4` it used to be; see `hopr_protocol_pix::default_surplus_for`.
        let deployed = pix_params_to_quota(&DEFAULT_PIX_PARAMS);
        let deployed_factor = (DEFAULT_PIX_SHARES_PER_POLY as u64 + DEFAULT_PIX_SURPLUS_SHARES as u64) as f64
            / DEFAULT_PIX_SHARES_PER_POLY as f64;
        assert!(
            (deployed_factor - 3.46875).abs() < 1e-9,
            "the deployed surplus factor is {deployed_factor}x, expected 3.46875x"
        );
        // Compared against the same dimensions with no surplus, which is the property that matters:
        // the deployed surplus is charged for. The absolute figure moves with the deployed split, so
        // this cannot be stated against the 8192 x 64 literals above.
        let deployed_threshold_only = pix_params_to_quota(&PixParams::try_new(
            DEFAULT_PIX_POLYS_PER_SSA,
            DEFAULT_PIX_SHARES_PER_POLY,
            0,
            LOCAL_PIX_SUITE,
        )?);
        assert!(
            deployed > deployed_threshold_only,
            "the deployed quota {deployed} must exceed the surplus-free quota {deployed_threshold_only} at the same \
             dimensions"
        );
        Ok(())
    }

    /// The defaults the Exit's `quota_range` is anchored on are the ones an Entry actually runs.
    #[test]
    fn default_quota_must_follow_the_default_dimensions() {
        assert_eq!(
            DEFAULT_PIX_POLYS_PER_SSA as u64
                * (DEFAULT_PIX_SHARES_PER_POLY as u64 + DEFAULT_PIX_SURPLUS_SHARES as u64)
                * SESSION_MTU as u64,
            DEFAULT_PIX_SSA_QUOTA
        );
        // Anchored on the derivation rather than on a restatement of it: the surplus depends on both
        // dimensions, so it is the derivation at *these* two that the quota must price.
        assert_eq!(
            DEFAULT_PIX_SURPLUS_SHARES,
            hopr_protocol_pix::default_surplus_for(DEFAULT_PIX_POLYS_PER_SSA, DEFAULT_PIX_SHARES_PER_POLY)
        );
    }

    // --- ByteCapabilities tests ---

    #[test]
    fn byte_capabilities_roundtrip_via_u8() -> anyhow::Result<()> {
        let flags: Capabilities = Capability::Segmentation.into();
        let caps = HoprSessionCapabilities::from(flags);
        let byte_val: u8 = caps.into();
        let restored = HoprSessionCapabilities::try_from(byte_val)?;
        assert_eq!(caps, restored);
        Ok(())
    }

    /// Bits of the capability byte that no known flag uses. Non-zero while the byte has spare bits.
    fn unknown_capability_bits() -> u8 {
        let unknown = !Capabilities::full().bits();
        assert_ne!(
            unknown, 0,
            "all capability bits are now in use; revisit the unknown-bit tests"
        );
        unknown
    }

    #[test]
    fn byte_capabilities_unknown_bits_alone_are_empty() -> anyhow::Result<()> {
        let unknown = unknown_capability_bits();
        let single_bits = (0..u8::BITS).map(|i| 1_u8 << i).filter(|b| b & unknown != 0);
        for bits in single_bits.chain([unknown]) {
            assert_eq!(HoprSessionCapabilities::try_from(bits)?.0, Capabilities::empty());
        }
        Ok(())
    }

    #[test]
    fn byte_capabilities_unknown_bits_are_dropped_from_known_flags() -> anyhow::Result<()> {
        let known: Capabilities = Capability::Segmentation | Capability::UsePIX;
        let bits = u8::from(HoprSessionCapabilities::from(known)) | unknown_capability_bits();
        assert_eq!(HoprSessionCapabilities::try_from(bits)?.0, known);
        Ok(())
    }

    #[test]
    fn byte_capabilities_all_bits_set_is_full() -> anyhow::Result<()> {
        assert_eq!(
            HoprSessionCapabilities::try_from(Capabilities::full().bits() | unknown_capability_bits())?.0,
            Capabilities::full()
        );
        Ok(())
    }

    #[test]
    fn byte_capabilities_malformed_known_combination_is_rejected() {
        // Modifier bits without `Segmentation`
        for bits in [0b0000_0100_u8, 0b0000_0010, 0b0000_0001] {
            assert!(HoprSessionCapabilities::try_from(bits).is_err(), "{bits:#010b}");
        }
    }

    #[test]
    fn byte_capabilities_empty_is_zero() {
        let caps = HoprSessionCapabilities::from(Capabilities::empty());
        let byte_val: u8 = caps.into();
        assert_eq!(byte_val, 0);
    }

    #[test]
    fn byte_capabilities_combined_flags() -> anyhow::Result<()> {
        let caps: Capabilities = Capability::Segmentation | Capability::NoRateControl;
        let byte_caps = HoprSessionCapabilities::from(caps);
        let byte_val: u8 = byte_caps.into();
        let restored = HoprSessionCapabilities::try_from(byte_val)?;
        assert_eq!(*restored.as_ref(), caps);
        Ok(())
    }

    #[test]
    fn byte_capabilities_resumable_round_trip() -> anyhow::Result<()> {
        let caps: Capabilities = Capability::UsePIX | Capability::Resumable;
        let byte_val: u8 = HoprSessionCapabilities::from(caps).into();
        assert_eq!(byte_val, 0b0110_0000);
        assert_eq!(*HoprSessionCapabilities::try_from(byte_val)?.as_ref(), caps);
        Ok(())
    }

    // --- caps_to_ack_mode tests ---

    #[test]
    fn caps_to_ack_mode_both_when_ack_and_nack() {
        let caps: Capabilities = Capability::RetransmissionAck | Capability::RetransmissionNack;
        assert_eq!(caps_to_ack_mode(caps), AcknowledgementMode::Both);
    }

    #[test]
    fn caps_to_ack_mode_full_when_only_ack() {
        let caps: Capabilities = Capability::RetransmissionAck.into();
        assert_eq!(caps_to_ack_mode(caps), AcknowledgementMode::Full);
    }

    #[test]
    fn caps_to_ack_mode_partial_when_no_retransmission() {
        let caps: Capabilities = Capability::Segmentation.into();
        assert_eq!(caps_to_ack_mode(caps), AcknowledgementMode::Partial);
    }

    #[test]
    fn caps_to_ack_mode_partial_when_empty() {
        assert_eq!(caps_to_ack_mode(Capabilities::empty()), AcknowledgementMode::Partial);
    }

    #[test]
    fn caps_to_ack_mode_should_be_partial_when_only_nack() {
        let caps: Capabilities = Capability::RetransmissionNack.into();
        assert_eq!(caps_to_ack_mode(caps), AcknowledgementMode::Partial);
    }

    // --- ClosureReason tests ---

    #[test]
    fn closure_reason_display_values_are_stable() {
        let reasons = [
            ClosureReason::WriteClosed,
            ClosureReason::EmptyRead,
            ClosureReason::Eviction,
            ClosureReason::UnrealizedDeposit,
            ClosureReason::MissingDepositData,
            ClosureReason::DepositPoolTooSlow,
            ClosureReason::PixFailure,
        ];

        // The array above is hand-maintained, and a snapshot that silently stops covering a variant
        // is worse than no snapshot: it reads as a guarantee it no longer gives. `PixFailure` was
        // missing for exactly that reason. This match is exhaustive and wildcard-free, so adding a
        // variant to `ClosureReason` fails to compile *here*, which is where the array is.
        for reason in reasons {
            match reason {
                ClosureReason::WriteClosed
                | ClosureReason::EmptyRead
                | ClosureReason::Eviction
                | ClosureReason::UnrealizedDeposit
                | ClosureReason::MissingDepositData
                | ClosureReason::DepositPoolTooSlow
                | ClosureReason::PixFailure => {}
            }
        }

        insta::assert_debug_snapshot!(reasons);
    }

    // --- HoprSessionConfig tests ---

    #[test]
    fn hopr_session_config_default_snapshot() {
        let cfg = HoprSessionConfig::default();
        insta::assert_yaml_snapshot!(cfg);
    }

    // --- SessionTarget tests ---

    #[test]
    fn session_target_variants_debug_snapshot() -> anyhow::Result<()> {
        let targets: Vec<SessionTarget> = vec![
            SessionTarget::UdpStream(SealedHost::Plain(
                "127.0.0.1:8080".parse().context("parsing UDP target")?,
            )),
            SessionTarget::TcpStream(SealedHost::Plain("10.0.0.1:443".parse().context("parsing TCP target")?)),
            SessionTarget::ExitNode(42),
        ];
        insta::assert_debug_snapshot!(targets);
        Ok(())
    }

    // --- SessionId edge cases ---

    #[test]
    fn session_id_display_and_debug_should_be_identical() {
        let id = HoprPseudonym::random();
        assert_eq!(format!("{id}"), format!("{id:?}"));
    }

    #[test]
    fn session_id_hash_eq_consistency() {
        use std::collections::HashSet;
        let pseudonym = HoprPseudonym::random();
        let id1: SessionId = pseudonym;
        let id2: SessionId = pseudonym;
        let id3: SessionId = HoprPseudonym::random();

        let mut set = HashSet::new();
        set.insert(id1);
        assert!(set.contains(&id2));
        assert!(!set.contains(&id3), "different pseudonym should not be in the set");
    }

    #[test]
    fn session_should_restore_its_span_on_each_io_poll() -> anyhow::Result<()> {
        use test_log::tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt};

        let subscriber = test_log::tracing_subscriber::registry().with(LevelFilter::DEBUG);
        tracing::subscriber::with_default(subscriber, || -> anyhow::Result<()> {
            let observed = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let mut sessions = Vec::new();
            for _ in 0..2 {
                let writes = observed.clone();
                let reads = observed.clone();
                let id = HoprPseudonym::random();
                let sink = futures::sink::drain().with(move |_: (DestinationRouting, ApplicationDataOut)| {
                    writes.lock().push(tracing::Span::current().id());
                    futures::future::ready(Ok::<_, std::convert::Infallible>(()))
                });
                let stream = futures::stream::poll_fn(move |_| {
                    reads.lock().push(tracing::Span::current().id());
                    Poll::<Option<ApplicationDataIn>>::Pending
                });
                sessions.push(HoprSession::new(
                    id,
                    DestinationRouting::Return(id.into()),
                    HoprSessionConfig {
                        capabilities: Default::default(),
                        ..Default::default()
                    },
                    (sink, stream),
                    None,
                )?);
            }
            let unrelated = tracing::debug_span!("unrelated_poller");
            let _entered = unrelated.enter();
            let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
            // Interleave sessions, then re-poll the first after a Pending read.
            for index in [0, 1, 0] {
                let session = &mut sessions[index];
                let expected = session.span.id();
                assert_ne!(expected, unrelated.id());
                let before = observed.lock().len();
                assert!(futures::AsyncRead::poll_read(Pin::new(&mut *session), &mut cx, &mut [0]).is_pending());
                futures::executor::block_on(async {
                    session.write_all(b"payload").await?;
                    session.flush().await
                })?;
                let observed = observed.lock();
                assert!(
                    observed.len() >= before + 2,
                    "both read and write must reach the transport"
                );
                assert!(observed[before..].iter().all(|span| span == &expected));
                assert_eq!(
                    tracing::Span::current().id(),
                    unrelated.id(),
                    "poll guards must exit on Pending and Ready"
                );
            }
            Ok(())
        })
    }

    #[test]
    fn session_io_should_restore_context_on_pending_errors_and_close() -> anyhow::Result<()> {
        use test_log::tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt};

        #[derive(Clone, Copy)]
        enum Outcome {
            Pending,
            BrokenPipe,
            Ready,
        }

        struct Probe {
            outcome: Outcome,
            observed: Arc<parking_lot::Mutex<Vec<Option<tracing::span::Id>>>>,
        }

        impl Probe {
            fn poll<T>(&self, value: T) -> Poll<std::io::Result<T>> {
                self.observed.lock().push(tracing::Span::current().id());
                match self.outcome {
                    Outcome::Pending => Poll::Pending,
                    Outcome::BrokenPipe => Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "test I/O failure",
                    ))),
                    Outcome::Ready => Poll::Ready(Ok(value)),
                }
            }
        }

        impl futures::AsyncRead for Probe {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut [u8],
            ) -> Poll<std::io::Result<usize>> {
                self.poll(0)
            }
        }

        impl futures::AsyncWrite for Probe {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                self.poll(buf.len())
            }

            fn poll_flush(self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> Poll<std::io::Result<()>> {
                self.poll(())
            }

            fn poll_close(self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> Poll<std::io::Result<()>> {
                self.poll(())
            }
        }

        tracing::subscriber::with_default(
            test_log::tracing_subscriber::registry().with(LevelFilter::DEBUG),
            || -> anyhow::Result<()> {
                for outcome in [Outcome::Pending, Outcome::BrokenPipe, Outcome::Ready] {
                    let id = HoprPseudonym::random();
                    let closed = Arc::new(parking_lot::Mutex::new(Vec::new()));
                    let notifications = closed.clone();
                    let mut session = HoprSession::new(
                        id,
                        DestinationRouting::Return(id.into()),
                        HoprSessionConfig {
                            capabilities: Default::default(),
                            ..Default::default()
                        },
                        (futures::sink::drain(), futures::stream::pending()),
                        Some(Box::new(move |id, reason| notifications.lock().push((id, reason)))),
                    )?;
                    let observed = Arc::new(parking_lot::Mutex::new(Vec::new()));
                    session.inner = Box::new(Probe {
                        outcome,
                        observed: observed.clone(),
                    });
                    let unrelated = tracing::debug_span!("unrelated_poller");
                    let _entered = unrelated.enter();
                    let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
                    let results = [
                        futures::AsyncWrite::poll_write(Pin::new(&mut session), &mut cx, b"payload").map_ok(|_| ()),
                        futures::AsyncWrite::poll_flush(Pin::new(&mut session), &mut cx),
                        futures::AsyncWrite::poll_close(Pin::new(&mut session), &mut cx),
                        futures::AsyncRead::poll_read(Pin::new(&mut session), &mut cx, &mut [0]).map_ok(|_| ()),
                    ];
                    for result in results {
                        match outcome {
                            Outcome::Pending => assert!(result.is_pending()),
                            Outcome::BrokenPipe => assert!(
                                matches!(result, Poll::Ready(Err(e)) if e.kind() == std::io::ErrorKind::BrokenPipe)
                            ),
                            Outcome::Ready => assert!(matches!(result, Poll::Ready(Ok(())))),
                        }
                    }
                    assert_eq!(*observed.lock(), vec![session.span.id(); 4]);
                    assert_eq!(tracing::Span::current().id(), unrelated.id());
                    if matches!(outcome, Outcome::Ready) {
                        assert_eq!(*closed.lock(), [(id, ClosureReason::WriteClosed)]);
                        assert!(matches!(
                            futures::AsyncWrite::poll_close(Pin::new(&mut session), &mut cx),
                            Poll::Ready(Ok(()))
                        ));
                        assert_eq!(
                            closed.lock().len(),
                            1,
                            "read EOF and repeated close must not notify twice"
                        );
                    } else {
                        assert!(
                            closed.lock().is_empty(),
                            "Pending and errors must not report successful closure"
                        );
                    }
                }
                Ok(())
            },
        )
    }

    // --- Existing tests ---

    #[test_log::test(tokio::test)]
    async fn session_flow_control_should_use_effective_frame_size() -> anyhow::Result<()> {
        use hopr_protocol_session::types::{FrameAcknowledgements, SessionMessage};

        let id = HoprPseudonym::random();
        let (mut incoming, rx) = futures::channel::mpsc::channel(1);
        let mut session = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::RetransmissionAck.into(),
                frame_mtu: 1, // The socket clamps this up to one full segment.
                ..Default::default()
            },
            (futures::sink::drain(), rx),
            None,
            None,
            Some(FlowControlConfig {
                min_window_size: SESSION_MTU,
                max_window_size: SESSION_MTU,
                ..Default::default()
            }),
            None,
        )?;
        let frame = vec![7u8; SESSION_MTU];
        session.write_all(&frame).await?;
        session.flush().await?;

        let ack =
            SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::Acknowledge(FrameAcknowledgements::try_from(vec![1])?);
        incoming
            .send(ApplicationDataIn {
                data: ApplicationData::new(SESSION_APPLICATION_TAG, ack.into_encoded().into_vec())?,
                packet_info: Default::default(),
            })
            .await?;
        // Process the acknowledgement; no application payload is available to read.
        assert!(session.read(&mut [0u8; 1]).now_or_never().is_none());

        tokio::time::timeout(Duration::from_millis(100), session.write_all(&frame))
            .await
            .context("one frame acknowledgement must release a full frame's send window")??;
        assert_eq!(session.config().frame_mtu, SESSION_MTU);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn session_flow_control_should_be_rejected_without_retransmission_ack() {
        for capabilities in [
            Capabilities::empty(),
            Capability::Segmentation.into(),
            Capability::Segmentation | Capability::NoDelay,
            Capability::Segmentation | Capability::RetransmissionNack,
            Capability::RetransmissionNack | Capability::NoDelay,
        ] {
            let id = HoprPseudonym::random();
            let (_tx, rx) = futures::channel::mpsc::channel(1);
            let err = HoprSession::new_with_surb_state(
                id,
                DestinationRouting::Return(id.into()),
                HoprSessionConfig {
                    capabilities,
                    ..Default::default()
                },
                (futures::sink::drain(), rx),
                None,
                None,
                Some(FlowControlConfig::default()),
                None,
            )
            .expect_err("flow_control must be rejected on sessions without RetransmissionAck");
            assert!(
                matches!(err, TransportSessionError::InvalidConfig(_)),
                "expected InvalidConfig for capabilities {capabilities:?}, got {err:?}"
            );
        }
    }

    #[test_log::test(tokio::test)]
    async fn raw_session_should_reject_positive_max_frame_age_and_allow_none_or_zero() -> anyhow::Result<()> {
        let id = HoprPseudonym::random();
        let (_tx, rx) = futures::channel::mpsc::channel(1);
        let err = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capabilities::empty(),
                max_frame_age: Some(Duration::from_millis(50)),
                ..Default::default()
            },
            (futures::sink::drain(), rx),
            None,
            None,
            None,
            None,
        )
        .expect_err("positive max_frame_age must be rejected on raw sessions");
        assert!(
            matches!(err, TransportSessionError::InvalidConfig(_)),
            "expected InvalidConfig, got {err:?}"
        );

        for allowed in [None, Some(Duration::ZERO)] {
            let (_tx, rx) = futures::channel::mpsc::channel(1);
            let _session = HoprSession::new_with_surb_state(
                id,
                DestinationRouting::Return(id.into()),
                HoprSessionConfig {
                    capabilities: Capabilities::empty(),
                    max_frame_age: allowed,
                    ..Default::default()
                },
                (futures::sink::drain(), rx),
                None,
                None,
                None,
                None,
            )?;
        }
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn no_surb_paced_session_should_flush_first_frame_before_parking_write_all() -> anyhow::Result<()> {
        let dst: Address = (&ChainKeypair::random()).into();
        let id: SessionId = HoprPseudonym::random();
        let (alice_tx, bob_rx) = futures::channel::mpsc::unbounded::<(DestinationRouting, ApplicationDataOut)>();
        let (bob_tx, alice_rx) = futures::channel::mpsc::unbounded::<(DestinationRouting, ApplicationDataOut)>();

        let cfg = HoprSessionConfig {
            capabilities: Capability::Segmentation | Capability::RetransmissionAck,
            frame_mtu: 4096,
            ..Default::default()
        };

        let alice = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::forward_only(dst, RoutingOptions::Hops(0.try_into()?)),
            cfg,
            (
                alice_tx,
                alice_rx.map(|(_, data)| ApplicationDataIn {
                    data: data.data,
                    packet_info: Default::default(),
                }),
            ),
            None,
            None, // SURB management disabled
            Some(FlowControlConfig::default()),
            None,
        )?;

        let mut bob = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            cfg,
            (
                bob_tx,
                bob_rx.map(|(_, data)| ApplicationDataIn {
                    data: data.data,
                    packet_info: Default::default(),
                }),
            ),
            None,
            None,
            None,
            None,
        )?;

        let (mut alice_r, mut alice_w) = alice.split();
        let payload = vec![0xABu8; 4097];
        let mut received = vec![0u8; payload.len()];

        // Drive Alice's read half so ACKs from Bob are processed while `write_all` waits for credit.
        let alice_reader = tokio::spawn(async move {
            let mut scratch = [0u8; 64];
            let _ = alice_r.read(&mut scratch).await;
        });

        let bob_reader = tokio::spawn(async move {
            bob.read_exact(&mut received).await?;
            Ok::<_, anyhow::Error>(received)
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            alice_w.write_all(&payload).await?;
            alice_w.flush().await?;
            Ok::<_, std::io::Error>(())
        })
        .await
        .context("4097-byte write_all on no-SURB paced session must not deadlock")??;

        let got = tokio::time::timeout(Duration::from_secs(5), bob_reader)
            .await
            .context("bob read timed out")???;
        alice_reader.abort();
        assert_eq!(got, payload);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_session_should_apply_max_frame_age_without_flow_control() -> anyhow::Result<()> {
        use hopr_protocol_session::types::{Segment, SessionMessage};

        let id = HoprPseudonym::random();
        let (mut incoming, rx) = futures::channel::mpsc::channel(4);
        let mut session = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::Segmentation | Capability::NoDelay,
                frame_timeout: Duration::from_millis(150),
                max_frame_age: Some(Duration::from_millis(50)),
                ..Default::default()
            },
            (futures::sink::drain(), rx),
            None,
            None,
            None,
            None,
        )?;

        // Send frame 2 before frame 1 so frame 2 sits in the sequencer behind the gap until the
        // gap times out and frame 2 exceeds the effective max_frame_age, then send fresh frame 3.
        let send_frame = |frame_id: u32, payload: &[u8]| -> anyhow::Result<ApplicationDataIn> {
            let msg = SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::Segment(Segment {
                frame_id,
                seq_idx: 0,
                seq_flags: SeqIndicator::new_with_flags(1, Default::default()),
                data: payload.to_vec().into_boxed_slice(),
            });
            Ok(ApplicationDataIn {
                data: ApplicationData::new(SESSION_APPLICATION_TAG, msg.into_encoded().into_vec())?,
                packet_info: Default::default(),
            })
        };

        incoming.send(send_frame(2, b"stale")?).await?;
        let mut buf = [0u8; 32];
        // Pump once so frame 2 enters the sequencer buffer before the gap expires.
        assert!(session.read(&mut buf).now_or_never().is_none());

        tokio::time::sleep(Duration::from_millis(180)).await;
        incoming.send(send_frame(3, b"fresh")?).await?;

        let n = tokio::time::timeout(Duration::from_millis(200), session.read(&mut buf))
            .await
            .context("fresh frame 3 should be delivered after stale frame 2 is discarded")??;
        assert_eq!(&buf[..n], b"fresh");
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_session_should_preserve_buffered_frame_when_gap_closes_within_timeout() -> anyhow::Result<()> {
        use hopr_protocol_session::types::{Segment, SessionMessage};

        let id = HoprPseudonym::random();
        let (mut incoming, rx) = futures::channel::mpsc::channel(8);
        let mut session = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::Segmentation | Capability::NoDelay,
                frame_timeout: Duration::from_secs(2),
                max_frame_age: Some(Duration::from_millis(50)),
                ..Default::default()
            },
            (futures::sink::drain(), rx),
            None,
            None,
            None,
            None,
        )?;

        let make_frame = |frame_id: u32, payload: &[u8]| -> anyhow::Result<ApplicationDataIn> {
            let msg = SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::Segment(Segment {
                frame_id,
                seq_idx: 0,
                seq_flags: SeqIndicator::new_with_flags(1, false),
                data: payload.to_vec().into_boxed_slice(),
            });
            Ok(ApplicationDataIn {
                data: ApplicationData::new(SESSION_APPLICATION_TAG, msg.into_encoded().into_vec())?,
                packet_info: Default::default(),
            })
        };

        incoming.send(make_frame(2, b"two")?).await?;
        let mut buf = [0u8; 32];
        assert!(session.read(&mut buf).now_or_never().is_none());

        tokio::time::sleep(Duration::from_millis(125)).await;
        incoming.send(make_frame(1, b"one")?).await?;
        incoming.send(make_frame(3, b"three")?).await?;

        for expected in [b"one".as_slice(), b"two".as_slice(), b"three".as_slice()] {
            let n = tokio::time::timeout(Duration::from_millis(300), session.read(&mut buf))
                .await
                .context("expected frame was not delivered")??;
            assert_eq!(&buf[..n], expected);
        }
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_session_should_deliver_eof_when_aged_terminating_frame_sits_behind_gap() -> anyhow::Result<()> {
        use hopr_protocol_session::types::{Segment, SessionMessage};

        let id = HoprPseudonym::random();
        let (mut incoming, rx) = futures::channel::mpsc::channel(4);
        let mut session = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::Segmentation | Capability::NoDelay,
                frame_timeout: Duration::from_millis(100),
                max_frame_age: Some(Duration::from_millis(50)),
                ..Default::default()
            },
            (futures::sink::drain(), rx),
            None,
            None,
            None,
            None,
        )?;

        let term_msg = SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::Segment(Segment::terminating(2));
        incoming
            .send(ApplicationDataIn {
                data: ApplicationData::new(SESSION_APPLICATION_TAG, term_msg.into_encoded().into_vec())?,
                packet_info: Default::default(),
            })
            .await?;

        // Keep `incoming` open so EOF can only arrive via terminating frame 2.
        let mut buf = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_millis(500), session.read(&mut buf))
            .await
            .context("reader must receive EOF after gap times out even when terminating frame aged")??;
        assert_eq!(n, 0, "expected EOF");
        drop(incoming);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn stateless_session_should_enforce_max_frame_age_on_final_drain() -> anyhow::Result<()> {
        use hopr_protocol_session::types::{Segment, SessionMessage};

        let id = HoprPseudonym::random();
        let (mut incoming, rx) = futures::channel::mpsc::channel(8);
        let mut session = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::Segmentation | Capability::NoDelay,
                frame_timeout: Duration::from_millis(70),
                max_frame_age: Some(Duration::from_millis(70)),
                ..Default::default()
            },
            (futures::sink::drain(), rx),
            None,
            None,
            None,
            None,
        )?;

        let make_frame = |frame_id: u32, payload: &[u8]| -> anyhow::Result<ApplicationDataIn> {
            let msg = SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::Segment(Segment {
                frame_id,
                seq_idx: 0,
                seq_flags: SeqIndicator::new_with_flags(1, false),
                data: payload.to_vec().into_boxed_slice(),
            });
            Ok(ApplicationDataIn {
                data: ApplicationData::new(SESSION_APPLICATION_TAG, msg.into_encoded().into_vec())?,
                packet_info: Default::default(),
            })
        };

        // Buffer frame 2 behind missing frame 1 and let it age past 70 ms.
        incoming.send(make_frame(2, b"old")?).await?;
        let mut buf = [0u8; 32];
        assert!(session.read(&mut buf).now_or_never().is_none());

        tokio::time::sleep(Duration::from_millis(140)).await;
        // Send fresh frame 3, then close the input stream before reading again.
        incoming.send(make_frame(3, b"new")?).await?;
        incoming.close().await?;

        let n = tokio::time::timeout(Duration::from_millis(300), session.read(&mut buf))
            .await
            .context("fresh buffered frame must be delivered on final drain")??;
        assert_eq!(&buf[..n], b"new", "expired frame 2 must be skipped during final drain");

        let eof = tokio::time::timeout(Duration::from_millis(300), session.read(&mut buf))
            .await
            .context("EOF expected after final drain")??;
        assert_eq!(eof, 0);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn nack_only_session_should_not_resend_stale_segment_on_peer_request() -> anyhow::Result<()> {
        use hopr_protocol_session::types::{SegmentRequest, SessionMessage};

        let id = HoprPseudonym::random();
        let (out_tx, mut out_rx) = futures::channel::mpsc::unbounded::<(DestinationRouting, ApplicationDataOut)>();
        let (mut in_tx, in_rx) = futures::channel::mpsc::channel(8);

        let session = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::RetransmissionNack | Capability::NoDelay,
                max_frame_age: Some(Duration::from_millis(50)),
                ..Default::default()
            },
            (out_tx, in_rx),
            None,
            None,
            None,
            None,
        )?;

        let (mut reader, mut writer) = session.split();
        writer.write_all(b"hello-nack").await?;
        writer.flush().await?;

        // Drain the initial segment sent on the wire.
        let (_, first_out) = tokio::time::timeout(Duration::from_millis(300), out_rx.next())
            .await
            .context("initial segment timed out")?
            .context("output channel closed")?;
        let decoded =
            SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::try_from(first_out.data.plain_text.as_ref())?;
        let sent_seg = decoded.try_as_segment().context("expected initial segment")?;

        // Wait past max_frame_age, then send a peer missing-segment request for that segment.
        tokio::time::sleep(Duration::from_millis(125)).await;
        let req = SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::Request(SegmentRequest::from_iter([(
            sent_seg.frame_id,
            [0b1000_0000u8 >> sent_seg.seq_idx].into(),
        )]));
        in_tx
            .send(ApplicationDataIn {
                data: ApplicationData::new(SESSION_APPLICATION_TAG, req.into_encoded().into_vec())?,
                packet_info: Default::default(),
            })
            .await?;

        // Pump the reader so the incoming request is processed by AcknowledgementState.
        let mut read_buf = [0u8; 32];
        let _ = tokio::time::timeout(Duration::from_millis(50), reader.read(&mut read_buf)).await;

        assert!(
            tokio::time::timeout(Duration::from_millis(100), out_rx.next())
                .await
                .is_err(),
            "stale segment must not be resent on a peer NACK request"
        );
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_session_bidirectional_flow_without_segmentation() -> anyhow::Result<()> {
        let dst: Address = (&ChainKeypair::random()).into();
        let id: SessionId = HoprPseudonym::random();
        const DATA_LEN: usize = 5000;

        let (alice_tx, bob_rx) = futures::channel::mpsc::unbounded::<(DestinationRouting, ApplicationDataOut)>();
        let (bob_tx, alice_rx) = futures::channel::mpsc::unbounded::<(DestinationRouting, ApplicationDataOut)>();

        let mut alice_session = HoprSession::new(
            id,
            DestinationRouting::forward_only(dst, RoutingOptions::Hops(0.try_into()?)),
            Default::default(),
            (
                alice_tx,
                alice_rx
                    .map(|(_, data)| ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    })
                    .inspect(|d| debug!("alice rcvd: {}", d.data.total_len())),
            ),
            None,
        )?;

        let mut bob_session = HoprSession::new(
            id,
            DestinationRouting::Return(id.into()),
            Default::default(),
            (
                bob_tx,
                bob_rx
                    .map(|(_, data)| ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    })
                    .inspect(|d| debug!("bob rcvd: {}", d.data.total_len())),
            ),
            None,
        )?;

        let alice_sent = hopr_api::types::crypto_random::random_bytes::<DATA_LEN>();
        let bob_sent = hopr_api::types::crypto_random::random_bytes::<DATA_LEN>();

        let mut bob_recv = [0u8; DATA_LEN];
        let mut alice_recv = [0u8; DATA_LEN];

        tokio::time::timeout(Duration::from_secs(1), alice_session.write_all(&alice_sent))
            .await
            .context("alice write failed")?
            .context("alice write timed out")?;
        alice_session.flush().await?;

        tokio::time::timeout(Duration::from_secs(1), bob_session.write_all(&bob_sent))
            .await
            .context("bob write failed")?
            .context("bob write timed out")?;
        bob_session.flush().await?;

        tokio::time::timeout(Duration::from_secs(1), bob_session.read_exact(&mut bob_recv))
            .await
            .context("bob read failed")?
            .context("bob read timed out")?;

        tokio::time::timeout(Duration::from_secs(1), alice_session.read_exact(&mut alice_recv))
            .await
            .context("alice read failed")?
            .context("alice read timed out")?;

        assert_eq!(&alice_sent, bob_recv.as_slice());
        assert_eq!(bob_sent, alice_recv);

        Ok(())
    }

    /// A loss signal passed to `new_with_surb_state` reaches the socket, and the socket records into it.
    ///
    /// This is the seam the Exit relies on: the manager creates the signal per Exit Session, hands it
    /// to the Session constructor, and the socket stamps it on every frame it fails to reassemble. A segment
    /// whose frame never completes is exactly that — the frame expires incomplete.
    #[test_log::test(tokio::test)]
    async fn a_passed_loss_signal_records_the_frames_the_socket_fails_to_reassemble() -> anyhow::Result<()> {
        use hopr_protocol_session::types::{Segment, SeqIndicator, SessionMessage};

        let id: SessionId = HoprPseudonym::random();
        let signal = Arc::new(FrameLossSignal::new());
        let (mut incoming, rx) = futures::channel::mpsc::channel(4);
        let session = HoprSession::new_with_surb_state(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::Segmentation.into(),
                // Three segments per frame, of which only the first ever arrives.
                frame_mtu: 3 * SESSION_MTU,
                frame_timeout: Duration::from_millis(100),
                ..Default::default()
            },
            (futures::sink::drain(), rx),
            None,
            None,
            None,
            Some(signal.clone()),
        )?;

        assert_eq!(0, signal.lost_total(), "nothing lost before anything arrived");
        incoming
            .send(ApplicationDataIn {
                data: ApplicationData::new(
                    SESSION_APPLICATION_TAG,
                    SessionMessage::<{ ApplicationData::PAYLOAD_SIZE }>::Segment(Segment {
                        frame_id: 1,
                        seq_idx: 0,
                        // One segment of a three-segment frame: the other two never arrive.
                        seq_flags: SeqIndicator::new_with_flags(3, false),
                        data: vec![0u8; SESSION_MTU].into_boxed_slice(),
                    })
                    .into_encoded()
                    .into_vec(),
                )?,
                packet_info: Default::default(),
            })
            .await?;

        // The frame expires incomplete, which is the loss the signal exists to carry.
        let mut buf = [0u8; SESSION_MTU];
        let mut session = session;
        let _ = tokio::time::timeout(Duration::from_secs(2), session.read(&mut buf)).await;
        assert!(
            signal.lost_total() > 0,
            "a frame that expired incomplete must be recorded in the signal passed to the socket"
        );
        assert!(signal.lost_within(Duration::from_secs(5)));
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn test_session_bidirectional_flow_with_segmentation() -> anyhow::Result<()> {
        let dst: Address = (&ChainKeypair::random()).into();
        let id: SessionId = HoprPseudonym::random();
        const DATA_LEN: usize = 5000;

        let (alice_tx, bob_rx) = futures::channel::mpsc::unbounded::<(DestinationRouting, ApplicationDataOut)>();
        let (bob_tx, alice_rx) = futures::channel::mpsc::unbounded::<(DestinationRouting, ApplicationDataOut)>();

        let mut alice_session = HoprSession::new(
            id,
            DestinationRouting::forward_only(dst, RoutingOptions::Hops(0.try_into()?)),
            HoprSessionConfig {
                capabilities: Capability::Segmentation.into(),
                ..Default::default()
            },
            (
                alice_tx,
                alice_rx
                    .map(|(_, data)| ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    })
                    .inspect(|d| debug!("alice rcvd: {}", d.data.total_len())),
            ),
            None,
        )?;

        let mut bob_session = HoprSession::new(
            id,
            DestinationRouting::Return(id.into()),
            HoprSessionConfig {
                capabilities: Capability::Segmentation.into(),
                ..Default::default()
            },
            (
                bob_tx,
                bob_rx
                    .map(|(_, data)| ApplicationDataIn {
                        data: data.data,
                        packet_info: Default::default(),
                    })
                    .inspect(|d| debug!("bob rcvd: {}", d.data.total_len())),
            ),
            None,
        )?;

        let alice_sent = hopr_api::types::crypto_random::random_bytes::<DATA_LEN>();
        let bob_sent = hopr_api::types::crypto_random::random_bytes::<DATA_LEN>();

        let mut bob_recv = [0u8; DATA_LEN];
        let mut alice_recv = [0u8; DATA_LEN];

        tokio::time::timeout(Duration::from_secs(1), alice_session.write_all(&alice_sent))
            .await
            .context("alice write failed")?
            .context("alice write timed out")?;
        alice_session.flush().await?;

        tokio::time::timeout(Duration::from_secs(1), bob_session.write_all(&bob_sent))
            .await
            .context("bob write failed")?
            .context("bob write timed out")?;
        bob_session.flush().await?;

        tokio::time::timeout(Duration::from_secs(1), bob_session.read_exact(&mut bob_recv))
            .await
            .context("bob read failed")?
            .context("bob read timed out")?;

        tokio::time::timeout(Duration::from_secs(1), alice_session.read_exact(&mut alice_recv))
            .await
            .context("alice read failed")?
            .context("alice read timed out")?;

        assert_eq!(alice_sent, bob_recv);
        assert_eq!(bob_sent, alice_recv);

        Ok(())
    }
}
