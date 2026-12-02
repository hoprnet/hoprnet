use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use hopr_api::types::internal::{prelude::HoprPseudonym, routing::SurbMatcher};
use hopr_crypto_packet::prelude::*;
use hopr_protocol_pix::SsaIndex;
use moka::notification::RemovalCause;
use validator::ValidationError;

use crate::{
    DiscardedSurbs, FoundSurb, ReturnedSurbs, SetAsideOutcome, SetAsideRelayer, SetAsideStance, SurbInsertOutcome,
    traits::SurbStore,
};

/// Lower bound on [`SurbStoreConfig::pseudonyms_lifetime`], enforced by the config validator.
///
/// Public so that callers applying their own override can floor it identically, rather than
/// reaching a value the config file itself would have been rejected for.
pub const MINIMUM_SURB_LIFETIME: Duration = Duration::from_secs(30);

/// Floor on the byte budget of each Entry-side SURB map: 85 MB, about what the fixed 100 000-record
/// cap of the pending map used, measured at roughly 840 B per record in the cache it was built on
/// (hoprnet#8624).
///
/// The config validator rejects a budget below it, and the transport clamps to it, so a small value
/// never shrinks the maps below what they held before the byte budget existed. The maps account a
/// record by its own size, so this budget holds about 143 000 pending records, never fewer than the
/// 100 000 it replaces.
pub const MINIMUM_PENDING_SURB_MAX_BYTES: u64 = 85_000_000;

/// Default byte budget for **each** of the two Entry-side SURB maps.
///
/// 256 MiB holds about 454 000 pending records per map, some 23 deployed-size stocks (19 264 SURBs
/// each), so the overflow hoprnet#8624 describes is fixed with room to spare. See
/// [`SurbStoreConfig::pending_surb_max_bytes`] for the pair's worst-case total.
pub const DEFAULT_PENDING_SURB_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// Ceiling on [`SurbStoreConfig::pending_surb_max_bytes`]: 4 GiB per map.
///
/// The budget is a memory commitment the operator makes, so a typo must not be able to ask for an
/// unbounded map. 4 GiB is 16× the default and about 7 million pending records per map, far past any
/// deployed Session count (100 Sessions × 19 264 SURBs is ~1.93 M records, about 1.1 GB) while still
/// leaving the pair inside a node's RAM.
pub const MAXIMUM_PENDING_SURB_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Subtracts `n` from the quarantine SURB budget, clamping at zero instead of wrapping.
///
/// A refund site that reads a ring length outside the ring's own lock (a take, an eviction) can subtract
/// SURBs that another site already accounted: with a bare `fetch_sub`, that interleaving drives the
/// counter past zero and wraps it to near `usize::MAX`, after which `counter + len > budget` holds for
/// every quarantine insert and the store refuses unadmitted ingress for good — a self-inflicted
/// denial that no later drain can undo, because the drain subtracts rather than resets. Saturating
/// keeps the design's "no resync" stance (an over-refund still under-counts, which the cache's own
/// `max_capacity` bounds) while making the failure self-correcting: the counter bottoms out at zero
/// and the next refund-free insert tops it back up.
fn refund_quarantine_budget(budget: &std::sync::atomic::AtomicUsize, n: usize) {
    if n == 0 {
        return;
    }
    let mut current = budget.load(std::sync::atomic::Ordering::Relaxed);
    while let Err(observed) = budget.compare_exchange_weak(
        current,
        current.saturating_sub(n),
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
    ) {
        current = observed;
    }
}

/// Lower bound on [`SurbStoreConfig::eviction_report_interval`], enforced by the config validator.
pub const MINIMUM_EVICTION_REPORT_INTERVAL: Duration = Duration::from_secs(1);
const MINIMUM_OPENER_PSEUDONYMS: usize = 1000;
const MINIMUM_OPENERS_PER_PSEUDONYM: usize = 1000;
const MINIMUM_OPENER_LIFETIME: Duration = Duration::from_secs(60);
const MIN_SURB_RB_CAPACITY: usize = 1024;
/// Lower bound on [`SurbStoreConfig::quarantine_max_pseudonyms`], enforced by the config validator.
///
/// Deliberately far below the reply-opener caches' 1000-pseudonym floor: those are written only by
/// locally-originated sends, while the quarantine is written by whatever pseudonym an unauthenticated
/// peer chose, so its bound is a small multiple of a packet's worth of SURBs, not a Session census.
const MINIMUM_QUARANTINE_PSEUDONYMS: usize = 64;
/// Lower bound on [`SurbStoreConfig::quarantine_rb_capacity`], enforced by the config validator.
///
/// One: a single `HoprPacket::Final` may carry up to `MAX_SURBS_IN_PACKET` SURBs, and each must be
/// able to enter its ring without evicting a batch-mate, so the meaningful floor is "at least one
/// packet", not "at least a Session's buffer".
const MINIMUM_QUARANTINE_RB_CAPACITY: usize = 1;
/// Lower bound on [`SurbStoreConfig::quarantine_surb_budget`], enforced by the config validator.
///
/// A backstop well above what the quarantine's own entry count and per-ring cap already bound
/// (1024 × 16 by default), so it only bites if those two are raised out of proportion to each other.
///
/// Test-only: the validator spells the floor as a literal, matching every other range rule in this
/// file, and the config test pins the two together by asserting the boundary either side of this.
#[cfg(test)]
const QUARANTINE_SURB_BUDGET_FLOOR: usize = 4096;

/// Mints the number naming each admission of a pseudonym, process-wide.
///
/// Every [`SurbStore::admit`] call takes the next value, so two admissions of the same pseudonym can
/// never share one — which is the property the deferred retire leans on. The counter is process-wide
/// rather than per pseudonym so that an `admit` does not have to look up the pseudonym's previous
/// number to advance it; `u64` is inexhaustible at any conceivable admission rate.
///
/// Zero is deliberately never minted: a session-side `AdmissionToken::NONE` carries zero, and a
/// retire presenting it must match nothing — it is what a teardown of a never-admitted Session
/// passes through the seam.
static ADMISSION_EPOCHS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Takes the next admission number. Never zero — see [`ADMISSION_EPOCHS`].
fn next_admission_epoch() -> u64 {
    ADMISSION_EPOCHS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn validate_pseudonyms_lifetime(lifetime: &Duration) -> Result<(), ValidationError> {
    if lifetime < &MINIMUM_SURB_LIFETIME {
        Err(ValidationError::new("pseudonyms_lifetime is too low"))
    } else {
        Ok(())
    }
}

fn validate_quarantine_lifetime(lifetime: &Duration) -> Result<(), ValidationError> {
    if lifetime < &MINIMUM_SURB_LIFETIME {
        Err(ValidationError::new("quarantine_lifetime is too low"))
    } else {
        Ok(())
    }
}

fn validate_reply_opener_lifetime(lifetime: &Duration) -> Result<(), ValidationError> {
    if lifetime < &MINIMUM_OPENER_LIFETIME {
        Err(ValidationError::new("reply_opener_lifetime is too low"))
    } else {
        Ok(())
    }
}

fn validate_eviction_report_interval(interval: &Duration) -> Result<(), ValidationError> {
    if interval < &MINIMUM_EVICTION_REPORT_INTERVAL {
        Err(ValidationError::new("eviction_report_interval is too low"))
    } else {
        Ok(())
    }
}

fn default_rb_capacity() -> usize {
    100_000
}

fn default_distress_threshold() -> usize {
    500
}

fn default_max_openers_per_pseudonym() -> usize {
    100_000
}

fn default_max_pseudonyms() -> usize {
    10_000
}

fn default_pseudonyms_lifetime() -> Duration {
    Duration::from_secs(600)
}

fn default_reply_opener_lifetime() -> Duration {
    Duration::from_secs(3600)
}

fn default_eviction_report_interval() -> Duration {
    Duration::from_secs(60)
}

fn default_eviction_report_threshold() -> u64 {
    1000
}

fn default_pending_surb_max_bytes() -> u64 {
    DEFAULT_PENDING_SURB_MAX_BYTES
}

fn default_quarantine_rb_capacity() -> usize {
    16
}

fn default_quarantine_max_pseudonyms() -> usize {
    1024
}

fn default_quarantine_lifetime() -> Duration {
    Duration::from_secs(60)
}

fn default_quarantine_surb_budget() -> usize {
    65_536
}

fn default_admitted_max_pseudonyms() -> usize {
    10_000
}

fn default_admitted_headroom_percent() -> u32 {
    50
}

/// Which end of the per-pseudonym buffer a pop consumes from. Replying side only.
///
/// FIFO, oldest first, is the only order. SURBs that carry a PIX share are always consumed before
/// share-less ones (see "Share-bearing SURBs first" on the internal `SurbRingBuffer`), and within each
/// of those two tiers the oldest goes first, whether it is popped or evicted on overflow. The order is
/// independent of the per-SURB generation tag (`SurbReceiverInfo::generation`), which handles an
/// explicit return-path re-plan by clearing superseded SURBs wholesale on the next push.
///
/// There used to be a `Lifo` variant (hoprnet#8328), consuming newest first so that a return-path
/// change would apply before the buffered SURBs drained. It was removed because PIX cannot work with
/// it: a share reaches the reconstructor only when its SURB is *used*, so a LIFO store buries the
/// oldest shares of the current cycle, and an overflow then evicts exactly those, which loses them for
/// good. Every node may act as a PIX Exit and nothing in the configuration turns that off
/// (`enforce_pix` only makes it mandatory), so the option had no safe use — and what it was for is
/// what the generation tag does.
///
/// What FIFO gives up is that SURBs the sender replaced, because their return path broke, are spent
/// before their replacements, so a dead relayer's SURBs are spent into the void until the buffer turns
/// over. The sender makes up for it: when a relayer is judged dead it advances the session's SURB
/// generation, and this side drops everything it holds on the next push (see "Generations" on the
/// internal `SurbRingBuffer`). The sender's judgement of its relayers counts on this order as well: it
/// reads a race between two SURBs minted together by the one a FIFO replier spends first.
///
/// This enum, and the [`SurbStoreConfig::pop_order`] field carrying it, remain only so that existing
/// configurations (`pop_order: fifo`) and code naming [`SurbPopOrder::Fifo`] keep working; they are
/// candidates for removal in a later major version. `pop_order: lifo` is rejected as an unknown
/// variant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, strum::EnumString, strum::Display)]
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[strum(serialize_all = "lowercase")]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum SurbPopOrder {
    /// Oldest first. The only order, and the default.
    #[default]
    Fifo,
}

/// Configuration for the SURB cache.
///
/// The configuration options affect both the sending side (SURB creator) and the
/// replying side (SURB consumer).
///
/// In the classical scenario (`Entry - Relay 1 -... - Exit`), the sending side is
/// the `Entry` and the replying side is the `Exit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, smart_default::SmartDefault, validator::Validate)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize, serde::Serialize),
    serde(deny_unknown_fields)
)]
pub struct SurbStoreConfig {
    /// Size of the SURB ring buffer per pseudonym.
    ///
    /// Affects only the replying side.
    ///
    /// This indicates how many SURBs can be at most held to be used to send a reply
    /// back to the sending side.
    ///
    /// Once the buffer is full, a push evicts share-less SURBs first (oldest first); only when none
    /// remain does it evict the oldest share-bearing SURB. An evicted SURB is never used. With PIX,
    /// evicting one that carries a share is not merely a wasted SURB: a partial SSA share is only
    /// delivered to the reconstructor when its SURB is *used*, so the share is lost for good. The
    /// capacity is therefore sized well above what any Session's SURB balancer targets — see
    /// `maximum_surb_buffer_size` in `hopr-transport`, which is derived from this value with
    /// headroom left for balancer overshoot.
    ///
    /// This is a ceiling rather than a reservation: the internal `SurbRingBuffer` allocates with
    /// occupancy, so a pseudonym holding three SURBs costs three, and only one that genuinely fills
    /// up pays `rb_capacity` × ~400 B. That property is what makes a large default safe here — see
    /// the "Why the capacity is a ceiling, not a reservation" section on `SurbRingBuffer`.
    ///
    /// Default is 100 000.
    // `SurbRingBuffer` is deliberately unlinked above: it is crate-private, so an intra-doc link
    // from this public field trips `rustdoc::private_intra_doc_links`, which CI builds as an error.
    #[default(default_rb_capacity())]
    #[validate(range(min = 1024, message = "rb_capacity must be at least 1024"))]
    #[cfg_attr(feature = "serde", serde(default = "default_rb_capacity"))]
    pub rb_capacity: usize,
    /// Pop order of the per-pseudonym buffer; see [`SurbPopOrder`].
    ///
    /// FIFO is the only order, so this setting changes nothing. It is retained for configuration
    /// compatibility — a file that spells out `pop_order: fifo` keeps loading — and is a candidate for
    /// removal in a later major version. `pop_order: lifo` is no longer accepted and fails to load as an
    /// unknown variant: PIX cannot work with LIFO, see [`SurbPopOrder`] for why.
    ///
    /// Affects only the replying side. Default is [`SurbPopOrder::Fifo`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub pop_order: SurbPopOrder,
    /// Threshold for the number of SURBs in the ring buffer, below which it is
    /// considered low ("SURB distress").
    ///
    /// Default is 500.
    #[default(default_distress_threshold())]
    #[validate(range(min = 10, message = "distress_threshold must be at least 10"))]
    #[cfg_attr(feature = "serde", serde(default = "default_distress_threshold"))]
    pub distress_threshold: usize,
    /// Maximum number of reply openers (SURB counterparts) per pseudonym.
    ///
    /// Affects only the sending side when decrypting a received reply.
    ///
    /// This mostly affects Sessions, as they use a fixed pseudonym.
    /// It reflects how many reply openers the initiator-side of a Session can hold,
    /// until the oldest ones are dropped. If the other party uses a SURB corresponding
    /// to a dropped reply opener, the reply message will be undecryptable by the initiator-side.
    ///
    /// Default is 100 000.
    #[default(default_max_openers_per_pseudonym())]
    #[validate(range(min = 100, message = "max_openers_per_pseudonym must be at least 100"))]
    #[cfg_attr(feature = "serde", serde(default = "default_max_openers_per_pseudonym"))]
    pub max_openers_per_pseudonym: usize,
    /// Retained for configuration back-compat only; no longer bounds the SURB ring cache.
    ///
    /// This used to size the single receiving-side SURB cache. The store now splits the receiving
    /// side into the quarantine (bounded by [`SurbStoreConfig::quarantine_max_pseudonyms`]) and the
    /// admitted class (bounded by [`SurbStoreConfig::admitted_max_pseudonyms`]), and this field
    /// sizes nothing on the SURB path. Lowering it no longer bounds SURB memory — set those two
    /// fields instead. It keeps its validator and serde default so an operator file that spells it
    /// out still loads, and a later major version can remove it.
    ///
    /// Default is 10 000.
    #[default(default_max_pseudonyms())]
    #[validate(range(min = 100, message = "max_pseudonyms must be at least 100"))]
    #[cfg_attr(feature = "serde", serde(default = "default_max_pseudonyms"))]
    pub max_pseudonyms: usize,
    /// Maximum lifetime of ring-buffer for each pseudonym.
    ///
    /// # Effects on sending side
    /// This is the period for which we hold all reply openers for a pseudonym.
    /// If no more messages carrying SURBs are sent during this period, the entire stash of
    /// reply openers is dropped. Preventing receiving any more replies for that pseudonym.
    ///
    /// # Effects on replying side
    /// If a pseudonym has not received any SURBs for this period,
    /// the entire ring buffer with `rb_capacity` (= all SURBs for this pseudonym) is dropped.
    /// Preventing from sending any more replies for that pseudonym.
    ///
    /// Default is 600 seconds.
    #[default(default_pseudonyms_lifetime())]
    #[validate(custom(function = "validate_pseudonyms_lifetime"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_pseudonyms_lifetime", with = "humantime_serde")
    )]
    pub pseudonyms_lifetime: Duration,
    /// Maximum lifetime of a reply opener.
    ///
    /// Affects only the sending side.
    ///
    /// A reply opener is distinguished using [`HoprSurbId`] and a pseudonym it belongs to.
    /// If a reply opener is not used to decrypt the received packet within this period,
    /// it is dropped. If the replying side uses the corresponding SURB to send a reply,
    /// it won't be possible to decrypt it when received.
    ///
    /// Default is 3600 seconds.
    #[default(default_reply_opener_lifetime())]
    #[validate(custom(function = "validate_reply_opener_lifetime"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_reply_opener_lifetime", with = "humantime_serde")
    )]
    pub reply_opener_lifetime: Duration,
    /// How often cache evictions are summarised in the log, per cache and cause, instead of per entry.
    ///
    /// Affects both sides. Default is 60 seconds.
    #[default(default_eviction_report_interval())]
    #[validate(custom(function = "validate_eviction_report_interval"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_eviction_report_interval", with = "humantime_serde")
    )]
    pub eviction_report_interval: Duration,
    /// Evictions from one cache per report interval above which the summary is a warning rather than debug.
    ///
    /// Lost PIX shares (`ring_share`) are exempt: they are permanent, so any count warns, however high
    /// this is set. Dropped share-less SURBs (`ring_plain`) are not.
    ///
    /// Affects both sides. Default is 1000.
    #[default(default_eviction_report_threshold())]
    #[cfg_attr(feature = "serde", serde(default = "default_eviction_report_threshold"))]
    pub eviction_report_threshold: u64,
    /// Per-ring cap for **quarantined** pseudonyms — those no established Session stands behind.
    ///
    /// Every `HoprPacket::Final` carrying SURBs reaches the store with no ticket verification on the
    /// `Final` arm, so the pseudonym the packet names is chosen by the sender. An unadmitted batch
    /// lands here, capped per ring so one pseudonym cannot reserve more than a packet's worth of
    /// return path (`MAX_SURBS_IN_PACKET` is 8, so 16 leaves headroom). A pseudonym is promoted out
    /// of quarantine once a Session over it is established and [`SurbStore::admit`] fires; anything
    /// left here expires after [`SurbStoreConfig::quarantine_lifetime`].
    ///
    /// Default is 16.
    #[default(default_quarantine_rb_capacity())]
    #[validate(range(min = 1, message = "quarantine_rb_capacity must be at least 1"))]
    #[cfg_attr(feature = "serde", serde(default = "default_quarantine_rb_capacity"))]
    pub quarantine_rb_capacity: usize,
    /// Capacity of the quarantine cache: how many distinct unadmitted pseudonyms may hold a ring.
    ///
    /// The quarantine is the only store an unauthenticated peer can write into, so it — not the
    /// admitted cache below — is what pseudonym churn must be absorbed by. 1024 ×
    /// `quarantine_rb_capacity` × ~400 B is a few MB. Beyond this many distinct pseudonyms, the
    /// least-recently-used quarantine rings are shed; their SURBs are unadmitted, so nothing with a
    /// Session behind it is lost.
    ///
    /// Default is 1024.
    #[default(default_quarantine_max_pseudonyms())]
    #[validate(range(min = 64, message = "quarantine_max_pseudonyms must be at least 64"))]
    #[cfg_attr(feature = "serde", serde(default = "default_quarantine_max_pseudonyms"))]
    pub quarantine_max_pseudonyms: usize,
    /// How long a quarantined ring survives with no SURBs arriving for it.
    ///
    /// Bounds the unadmitted class from the time side, the way [`SurbStoreConfig::pseudonyms_lifetime`]
    /// bounds the admitted one. Must cover the worst-case Session-initiation window — the span between
    /// the first `Final` packet minting a quarantine ring and the Session over it being established
    /// (which promotes the ring) — i.e. roughly `2 × initiation_timeout_base ×
    /// RoutingOptions::MAX_INTERMEDIATE_HOPS`; the 60 s default clears that at both the 500 ms and the
    /// 5 s base for up to 3 intermediate hops.
    ///
    /// Default is 60 seconds.
    #[default(default_quarantine_lifetime())]
    #[validate(custom(function = "validate_quarantine_lifetime"))]
    #[cfg_attr(
        feature = "serde",
        serde(default = "default_quarantine_lifetime", with = "humantime_serde")
    )]
    pub quarantine_lifetime: Duration,
    /// Backstop on the total number of unadmitted SURBs held across the whole quarantine cache.
    ///
    /// The quarantine cache's own entry and per-ring caps are the structural bound
    /// (`quarantine_max_pseudonyms × quarantine_rb_capacity`); this counter is drained at insert time
    /// and, when exhausted, sheds whole quarantine rings before refusing the batch. It exists so a
    /// peer cannot rely on eviction timing: the accounting is exact at the mutation sites, so the two
    /// bounds together cap the unadmitted class regardless of eviction scheduling. A backstop above
    /// the cache's own bound needs no precision — a refused batch costs only unadmitted SURBs, never
    /// one an established Session is holding.
    ///
    /// Default is 65 536.
    #[default(default_quarantine_surb_budget())]
    #[validate(range(min = 4096, message = "quarantine_surb_budget must be at least 4096"))]
    // The floor above is spelled as a literal rather than interpolating `QUARANTINE_SURB_BUDGET_FLOOR`,
    // matching every other range validator in this file; the test asserts the two agree.
    #[cfg_attr(feature = "serde", serde(default = "default_quarantine_surb_budget"))]
    pub quarantine_surb_budget: usize,
    /// Capacity of the **admitted** cache: how many pseudonyms with an established Session may hold a
    /// ring.
    ///
    /// Admission goes through [`SurbStore::admit`], which only an established Session triggers, so
    /// unlike the quarantine this bound cannot be inflated by an unauthenticated peer. It is a
    /// structural ceiling, not a per-insert counter: an admitted insert is never refused and an
    /// admitted ring is never evicted to satisfy a counter. This value must be at least the node's
    /// `maximum_managed_sessions`; the transport logs an error at startup if it is not, and an
    /// overflow here is reported as an `admitted_overflow` metric event.
    ///
    /// Default is 10 000.
    #[default(default_admitted_max_pseudonyms())]
    #[validate(range(min = 1, message = "admitted_max_pseudonyms must be at least 1"))]
    #[cfg_attr(feature = "serde", serde(default = "default_admitted_max_pseudonyms"))]
    pub admitted_max_pseudonyms: usize,
    /// Headroom the store adds over a Session's announced SURB target when sizing its admitted ring.
    ///
    /// A Session announces the buffer target it was configured with; the store admits a ring of
    /// `expected × (1 + admitted_headroom_percent / 100)`, floored at `quarantine_rb_capacity` and
    /// ceiled at [`SurbStoreConfig::rb_capacity`]. The inverse relation to `surb_buffer_target_ceiling`
    /// in `hopr-transport` (which sets the announced target at `rb_capacity × 2/3`) means an Entry
    /// announcing its maximum yields a full-`rb_capacity` admitted ring at the default 50 %.
    ///
    /// Default is 50.
    #[default(default_admitted_headroom_percent())]
    #[cfg_attr(feature = "serde", serde(default = "default_admitted_headroom_percent"))]
    pub admitted_headroom_percent: u32,
    /// Byte budget for **each** of the two Entry-side maps that remember minted SURBs until their reply
    /// comes home: the pending map and the written-off-legs map. Sending side only.
    ///
    /// Each map holds as many records as fit in the budget at its own record size, evicting a random
    /// record to admit a new one when full. The default 256 MiB holds about 454 000 pending records per
    /// map (some 23 deployed-size stocks); both maps fill from it, so the pair peaks at about twice the
    /// budget. Records the pending map could not hold are counted by `hopr_surb_pending_lost_total`, so
    /// an undersized budget is visible.
    ///
    /// The validator rejects a value outside [`MINIMUM_PENDING_SURB_MAX_BYTES`] (85 MB) to
    /// [`MAXIMUM_PENDING_SURB_MAX_BYTES`] (4 GiB). `MemorySurbStore` does not read this field; only
    /// `hopr-transport`'s `HoprTransport::new` does.
    ///
    /// Default is 256 MiB.
    #[default(default_pending_surb_max_bytes())]
    #[validate(range(
        min = MINIMUM_PENDING_SURB_MAX_BYTES,
        max = MAXIMUM_PENDING_SURB_MAX_BYTES,
        message = "pending_surb_max_bytes must be between 85000000 and 4294967296 bytes"
    ))]
    #[cfg_attr(feature = "serde", serde(default = "default_pending_surb_max_bytes"))]
    pub pending_surb_max_bytes: u64,
}

/// Basic [`SurbStore`] implementation based on an in-memory cache.
///
/// This SURB store offers no persistence, and all SURBs and Reply Openers are lost once dropped.
///
/// The instance can be cheaply cloned.
#[derive(Clone)]
pub struct MemorySurbStore {
    pseudonym_openers: moka::sync::Cache<HoprPseudonym, moka::sync::Cache<HoprSurbId, ReplyOpener>>,
    /// Receiving-side rings for **admitted** pseudonyms: those an established Session stands behind,
    /// entered only through [`SurbStore::admit`] and left through [`SurbStore::retire`].
    ///
    /// This cache is also the single source of truth for admission: there is no separate
    /// admission-marker cache for `insert_surbs` to route on, because a marker in one cache pointing
    /// at a ring in another can desync (an eviction on one side, an insert on the other) and admits
    /// can race inserts. [`SurbStore::insert_surbs`] takes the entry here, so a pseudonym is
    /// admitted exactly as long as it holds one — even an empty one, which is what `admit` inserts
    /// so that standing is known before the first SURB arrives.
    ///
    /// The value carries the admission's number next to the ring, so a deferred
    /// [`SurbStore::retire`] can prove it is retiring the admission it was created for and not a
    /// successor's — see [`AdmittedRing`]. The number and the ring share one entry so the compare in
    /// `retire` and the removal are one atomic operation over the key.
    admitted_surbs_per_pseudonym: moka::sync::Cache<HoprPseudonym, AdmittedRing>,
    /// Receiving-side rings for **quarantined** pseudonyms: whatever pseudonym a `Final` packet chose
    /// and no Session has claimed.
    ///
    /// Physically separate from [`admitted_surbs_per_pseudonym`](Self::admitted_surbs_per_pseudonym)
    /// rather than a tier of it, so quarantine churn — pseudonym flooding, short TTI expiries, budget
    /// drains — can never evict an admitted ring. That is a structural guarantee: the two caches share
    /// no capacity or eviction machinery.
    quarantine_surbs: moka::sync::Cache<HoprPseudonym, SurbRingBuffer<HoprSurb>>,
    /// Count of SURBs currently held in [`quarantine_surbs`](Self::quarantine_surbs), across all its
    /// rings.
    ///
    /// Drained at the two quarantine mutation sites (insert and find) and corrected by the eviction
    /// listener, so it needs no resync pass — an opportunistic resync would be a CPU/lock amplifier
    /// running on exactly the attacker-flooded state. It is a backstop, not the structural bound: the
    /// cache's own `max_capacity` × `quarantine_rb_capacity` is the hard bound, and a few SURBs of
    /// drift between a `ring.len()` read and the listener cannot exceed it.
    ///
    /// A purge for a silenced relayer ([`SurbStore::set_aside_relayer`]) refunds what it removed from a quarantine
    /// ring the same way. A pop and an insert book what they did themselves, so they cannot double a purge. A pop
    /// or a purge of a ring the quarantine has just let go (a promotion's or a drain's take, up to the promotion's
    /// `take_all`; an eviction), whose length was refunded with it, refunds those SURBs again, so the counter may
    /// read lower than the quarantine holds, by at most what was removed that way. That is harmless: the counter only
    /// backstops the cap that `max_capacity` × `quarantine_rb_capacity` enforces.
    ///
    /// Refunds saturate at zero rather than wrapping: the take and eviction sites read ring lengths without the
    /// ring lock, so a stale reader could otherwise drive the counter past zero and permanently lock
    /// out every quarantine insert — see [`refund_quarantine_budget`].
    quarantine_budget: Arc<std::sync::atomic::AtomicUsize>,
    /// Relayers this node can no longer pay. Holds at most a handful of entries (our own closing
    /// channels), so a plain set behind an `RwLock` beats a concurrent map on this read-heavy path.
    invalidated_relayers: Arc<parking_lot::RwLock<std::collections::HashSet<HoprKeyIdent>>>,
    /// Relayers set aside for silence (see [`SurbStore::set_aside_relayer`]): marked in at least one ring.
    ///
    /// Apart from [`invalidated_relayers`](Self::invalidated_relayers): that set follows the channel, this one the
    /// relayer's answers; merged, a channel opening would reinstate a relayer that is still mute.
    silenced_relayers: Arc<parking_lot::RwLock<std::collections::HashSet<HoprKeyIdent>>>,
    /// Size of [`silenced_relayers`](Self::silenced_relayers), so that the pop path takes no lock while nothing is
    /// set aside.
    silenced_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Current SURB-batch generation per pseudonym we originate for (sending side). Advanced on a
    /// return-path change so the replying side can drop SURBs for the superseded path.
    ///
    /// This is sending-side state, so it is retained like the reply openers
    /// ([`pseudonym_openers`](Self::pseudonym_openers)) — **not** like the receiving-side
    /// [`admitted_surbs_per_pseudonym`](Self::admitted_surbs_per_pseudonym). If this entry were evicted while the peer
    /// still held SURBs of generation `N`, [`current_generation`](Self::current_generation) would
    /// fall back to `0`; the peer's [`SurbRingBuffer::push_counting`] then reads `generation_is_newer(0, N)`
    /// as false (for `1 <= N <= 128`) and silently discards every fresh batch, stranding the reply
    /// path. Both dimensions are therefore taken from the sending-side reply-opener config, not the
    /// receiving-side SURB config: `reply_opener_lifetime` bounds how long we expect replies (hence
    /// outstanding SURBs) for a pseudonym, and it is `>=` the peer's SURB idle window, so the serial
    /// outlives the SURBs it numbers; and the capacity matches the reply-opener pseudonym bound
    /// (`max_openers_per_pseudonym`, which covers `maximum_managed_sessions`) so LRU pressure from the
    /// unrelated receiving-side `max_pseudonyms` cannot evict a live sender's generation.
    generations: moka::sync::Cache<HoprPseudonym, Arc<std::sync::atomic::AtomicU8>>,
    stats: Arc<EvictionStats>,
    cfg: Arc<SurbStoreConfig>,
}

// The `cache` label takes the names of `EvictedCache`: the five moka caches, and `ring_plain` / `ring_share` for the
// SURBs a full ring buffer drops or refuses, which are not cache entries but are counted alongside them. They are
// values of the label, not new series, so the names, descriptions and label keys below stay as METRICS.md has them.
#[cfg(all(feature = "telemetry", not(test)))]
lazy_static::lazy_static! {
    static ref METRIC_SURB_STORE_EVICTIONS: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_surb_store_evictions_count",
        "Number of entries evicted from the SURB store caches, by cache and removal cause (SURBs discarded at pop time and those of set-aside return relayers included)",
        &["cache", "cause"],
    )
    .unwrap();
    static ref METRIC_SURB_STORE_EVICTIONS_LAST_INTERVAL: hopr_api::types::telemetry::MultiGauge = hopr_api::types::telemetry::MultiGauge::new(
        "hopr_surb_store_evictions_last_interval",
        "Entries evicted from the SURB store caches during the last completed report interval, by cache and removal cause (SURBs discarded at pop time and those of set-aside return relayers included)",
        &["cache", "cause"],
    )
    .unwrap();
    static ref METRIC_SURB_STORE_ADMISSIONS: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_surb_store_admissions_count",
        "Admission-control events in the SURB store, by event kind",
        &["event"],
    )
    .unwrap();
    static ref METRIC_SURB_STORE_SURBS_HELD: hopr_api::types::telemetry::MultiGauge = hopr_api::types::telemetry::MultiGauge::new(
        "hopr_surb_store_surbs_held",
        "SURBs currently held by the SURB store, by trust class",
        &["class"],
    )
    .unwrap();
    static ref METRIC_SURB_STORE_SILENCED_RELAYERS: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
        "hopr_surb_store_silenced_relayers",
        "Return relayers set aside for silence: marked in at least one SURB ring and not taken back. Only a ring in which another first relayer of its stock answers sets one aside: it holds the relayer's SURBs, spent last, for `hold`, then drops them and refuses new ones at the first pass after that finds such a relayer; other rings keep spending them",
    )
    .unwrap();
}

#[cfg(all(feature = "telemetry", not(test)))]
/// Values of the `event` label on `hopr_surb_store_admissions_count`.
///
/// Bounded by construction: each variant is recorded from exactly one named code path, so the series
/// cardinality cannot grow with traffic.
#[derive(Clone, Copy, Debug, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum SurbAdmissionEvent {
    /// A Session over the pseudonym was established and it entered the admitted class.
    Admitted,
    /// On admission, a quarantine ring was promoted into the admitted class rather than re-read.
    Promoted,
    /// The Session over the pseudonym ended and it left the admitted class.
    Retired,
    /// A retire arrived whose token no longer named the pseudonym's current admission — a successor
    /// Session was admitted in the deferred-retire window, and its ring was left alone. Routine, and
    /// worth a series rather than silence: a stale retire that *could* touch a live ring would show up
    /// as this never rising while a Session's SURBs vanish.
    RetiredStale,
    /// An unadmitted batch was refused because the quarantine SURB budget was exhausted.
    QuarantineRefused,
    /// Quarantine rings were shed to get back under the quarantine SURB budget.
    QuarantineEvicted,
    /// The admitted cache overflowed `admitted_max_pseudonyms`: a Size eviction there means the
    /// config is below `maximum_managed_sessions`, an operator misconfiguration worth alerting on.
    AdmittedOverflow,
}

#[cfg(all(feature = "telemetry", not(test)))]
/// Values of the `class` label on `hopr_surb_store_surbs_held`.
#[derive(Clone, Copy, Debug, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum SurbHeldClass {
    /// SURBs behind an established Session.
    Admitted,
    /// Unadmitted SURBs, quarantined and time-limited.
    Quarantine,
}

/// Which of the store's caches shed an entry. Doubles as the `cache` label on metrics and log lines.
///
/// The two `Ring*` variants are not caches in the moka sense: they count the SURBs that one
/// pseudonym's full ring buffer drops or refuses ([`RemovalCause::Size`]), or a generation change takes out
/// of play ([`RemovalCause::Replaced`]), split by what that costs, so that the same per-interval summary can tell a
/// routine loss from a permanent one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
enum EvictedCache {
    /// Sending side: all reply openers of one pseudonym (`pseudonym_openers`).
    ReplyOpenerBatch,
    /// Sending side: a single reply opener within a pseudonym's batch.
    ReplyOpener,
    /// Replying side: a pseudonym's SURB ring buffer (`admitted_surbs_per_pseudonym`).
    SurbRing,
    /// Replying side: a share-less SURB a full ring buffer dropped, or refused as a newcomer. A lost
    /// return path and nothing more, and routine while a sender that bypasses the balancer gate
    /// outproduces what this side spends.
    RingPlain,
    /// Replying side: a SURB carrying a PIX share that a full ring buffer dropped or a generation change took out of
    /// play. A share reaches the reconstructor only when its SURB is *used*, so the share is lost for good.
    RingShare,
    /// Sending side: a pseudonym's SURB generation serial (`generations`).
    Generation,
    /// Replying side: a pseudonym's quarantine SURB ring buffer (`quarantine_surbs`). Unadmitted
    /// SURBs only, so an eviction here costs nothing an established Session holds.
    QuarantineRing,
}

impl EvictedCache {
    const ALL: [EvictedCache; 7] = [
        Self::ReplyOpenerBatch,
        Self::ReplyOpener,
        Self::SurbRing,
        Self::RingPlain,
        Self::RingShare,
        Self::Generation,
        Self::QuarantineRing,
    ];
}

#[cfg(all(feature = "telemetry", not(test)))]
fn cause_label(cause: RemovalCause) -> &'static str {
    match cause {
        RemovalCause::Expired => "expired",
        RemovalCause::Size => "size",
        RemovalCause::Replaced => "replaced",
        RemovalCause::Explicit => "explicit",
    }
}

/// Value of the `cause` label for SURBs a pop discarded; the others are the names of [`RemovalCause`].
#[cfg(all(feature = "telemetry", not(test)))]
const DISCARDED_CAUSE_LABEL: &str = "discarded";

/// Value of the `cause` label for SURBs of a set-aside relayer, purged or refused at pop time.
#[cfg(all(feature = "telemetry", not(test)))]
const SILENCED_CAUSE_LABEL: &str = "silenced";

/// What the store makes of a stored SURB at pop time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurbVerdict {
    /// May be spent.
    Usable,
    /// Its first relayer is no longer payable (closing or closed channel).
    Invalidated,
    /// Its first relayer is set aside for silence in the ring the SURB was popped from.
    Silenced,
}

/// What a ring does with the SURBs through one relayer once a pass of [`SurbStore::set_aside_relayer`] or
/// [`SurbStore::hold_relayer_aside`] has marked it. A pass never clears a mark; only [`SurbStore::unsilence_relayer`]
/// and the sweep of stale marks do, or the end of the ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayerStance {
    /// The ring keeps the relayer's SURBs aside, spent only when the tiers are empty, and unbooked, from `since` (the
    /// instant of the marking pass). SURBs that arrive through the relayer join them.
    Hold { since: Instant },
    /// The ring was purged of the relayer's SURBs and refuses the ones that arrive later. `since` is the instant of the
    /// marking pass, kept when a hold becomes a refusal.
    Refuse { since: Instant },
    /// The relayer was reinstated after a refusal: nothing is refused or held, but the ring names it until
    /// [`NAMED_FOR`] has passed since `since`, or a pass replaces it.
    Named { since: Instant },
}

impl RelayerStance {
    fn since(&self) -> Instant {
        match self {
            Self::Hold { since } | Self::Refuse { since } | Self::Named { since } => *since,
        }
    }

    /// Whether the ring has the relayer set aside (held or refused), as opposed to naming it only.
    fn is_set_aside(&self) -> bool {
        !matches!(self, Self::Named { .. })
    }
}

/// How long a ring keeps naming a relayer that was reinstated after a give-up: the notice window is 45 s.
const NAMED_FOR: Duration = Duration::from_secs(120);

/// The stances of one ring towards the relayers set aside in it. Lives in the ring, under its lock, so that a pop
/// reads it with no lock of its own; empty unless a relayer is set aside in this ring.
#[derive(Clone, Debug, Default)]
struct RingMarks {
    stances: HashMap<HoprKeyIdent, RelayerStance>,
}

impl RingMarks {
    fn is_empty(&self) -> bool {
        self.stances.is_empty()
    }

    fn get(&self, relayer: &HoprKeyIdent) -> Option<RelayerStance> {
        self.stances.get(relayer).copied()
    }

    /// Marks the ring as holding the relayer from `now`, unless it holds or refuses it already. A naming-only stance is
    /// replaced.
    fn hold(&mut self, relayer: HoprKeyIdent, now: Instant) {
        match self.stances.get(&relayer) {
            Some(stance) if stance.is_set_aside() => {}
            _ => {
                self.stances.insert(relayer, RelayerStance::Hold { since: now });
            }
        }
    }

    /// Marks the ring as refusing the relayer. A set-aside stance keeps its instant; otherwise it is `now`.
    fn refuse(&mut self, relayer: HoprKeyIdent, now: Instant) {
        let since = match self.stances.get(&relayer) {
            Some(stance) if stance.is_set_aside() => stance.since(),
            _ => now,
        };
        self.stances.insert(relayer, RelayerStance::Refuse { since });
    }

    fn remove(&mut self, relayer: &HoprKeyIdent) -> Option<RelayerStance> {
        self.stances.remove(relayer)
    }

    /// Replaces the relayer's mark by the naming-only stance, with the instant it had.
    fn name(&mut self, relayer: HoprKeyIdent, since: Instant) {
        self.stances.insert(relayer, RelayerStance::Named { since });
    }

    /// The relayers the ring names, each with the instant of its mark, oldest first.
    fn marked(&self) -> Vec<(HoprKeyIdent, Instant)> {
        let mut marked: Vec<_> = self
            .stances
            .iter()
            .map(|(relayer, stance)| (*relayer, stance.since()))
            .collect();
        marked.sort_by_key(|(_, since)| *since);
        marked
    }

    fn refuses(&self, relayer: &HoprKeyIdent) -> bool {
        matches!(self.stances.get(relayer), Some(RelayerStance::Refuse { .. }))
    }

    fn holds(&self, relayer: &HoprKeyIdent) -> bool {
        matches!(self.stances.get(relayer), Some(RelayerStance::Hold { .. }))
    }

    /// Adds the marks of `other` as `map` turns them, `None` dropping one (a quarantine ring promoted into this one).
    fn union(&mut self, other: &RingMarks, map: impl Fn(&HoprKeyIdent, &RelayerStance) -> Option<RelayerStance>) {
        for (relayer, stance) in &other.stances {
            // The ring's own mark wins; the promoted ring's mark counts only where it has none.
            if let Some(stance) = map(relayer, stance) {
                self.stances.entry(*relayer).or_insert(stance);
            }
        }
    }
}

/// Evictions from one cache in one report interval, by cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EvictionCounts {
    expired: u64,
    size: u64,
    replaced: u64,
    /// SURBs a pop discarded for an invalidated first relayer; not a moka cause, see
    /// [`EvictionStats::record_discarded`].
    discarded: u64,
    /// SURBs of a set-aside relayer, purged, refused at pop time or turned away by a full ring; see
    /// [`EvictionStats::record_silenced`].
    silenced: u64,
}

impl EvictionCounts {
    /// Counts `n` evictions for `cause`.
    ///
    /// `Explicit` removals are deliberate (a used opener, an invalidation), not evictions, so they are skipped.
    fn bump(&mut self, cause: RemovalCause, n: u64) {
        match cause {
            RemovalCause::Expired => self.expired += n,
            RemovalCause::Size => self.size += n,
            RemovalCause::Replaced => self.replaced += n,
            RemovalCause::Explicit => {}
        }
    }

    fn total(&self) -> u64 {
        self.expired + self.size + self.replaced + self.discarded + self.silenced
    }
}

/// The interval being counted right now.
#[derive(Debug)]
struct IntervalState {
    started_at: Instant,
    /// Parallel to [`EvictedCache::ALL`].
    counts: [EvictionCounts; EvictedCache::ALL.len()],
}

/// Eviction counts per cache and cause, reported once per interval (GNO-793: per-entry lines flooded the log).
struct EvictionStats {
    interval: Duration,
    warn_threshold: u64,
    state: parking_lot::Mutex<IntervalState>,
}

impl EvictionStats {
    fn new(cfg: &SurbStoreConfig) -> Self {
        Self {
            interval: cfg.eviction_report_interval.max(MINIMUM_EVICTION_REPORT_INTERVAL),
            warn_threshold: cfg.eviction_report_threshold,
            state: parking_lot::Mutex::new(IntervalState {
                started_at: Instant::now(),
                counts: Default::default(),
            }),
        }
    }

    fn record(&self, cache: EvictedCache, cause: RemovalCause) {
        self.record_many(cache, cause, 1);
    }

    /// Counts `n` evictions at once, for a caller that learns of many together (one push dropping several
    /// SURBs) and should not take the lock once per entry.
    fn record_many(&self, cache: EvictedCache, cause: RemovalCause, n: u64) {
        if let Some(report) = self.record_many_at(cache, cause, n, Instant::now()) {
            report.log();
        }
    }

    /// Closes the interval if `now` is past it, then counts `n` evictions; returns the closed interval's counts.
    fn record_many_at(&self, cache: EvictedCache, cause: RemovalCause, n: u64, now: Instant) -> Option<EvictionReport> {
        let report = self.count_at(cache, n, now, |counts| counts.bump(cause, n));

        #[cfg(all(feature = "telemetry", not(test)))]
        if n > 0 && cause != RemovalCause::Explicit {
            METRIC_SURB_STORE_EVICTIONS.increment_by(&[cache.into(), cause_label(cause)], n);
        }
        report
    }

    /// Counts `n` SURBs a pop discarded from `cache` (`RingShare` or `RingPlain`), like evictions.
    fn record_discarded(&self, cache: EvictedCache, n: u64) {
        if let Some(report) = self.record_discarded_at(cache, n, Instant::now()) {
            report.log();
        }
    }

    fn record_discarded_at(&self, cache: EvictedCache, n: u64, now: Instant) -> Option<EvictionReport> {
        let report = self.count_at(cache, n, now, |counts| counts.discarded += n);

        #[cfg(all(feature = "telemetry", not(test)))]
        if n > 0 {
            METRIC_SURB_STORE_EVICTIONS.increment_by(&[cache.into(), DISCARDED_CAUSE_LABEL], n);
        }
        report
    }

    /// Counts `n` SURBs of a set-aside relayer that left `cache` (`RingShare` or `RingPlain`), purged or refused.
    ///
    /// A cause of its own: `cause="size"` reads as overflow and `discarded` as closing channels.
    fn record_silenced(&self, cache: EvictedCache, n: u64) {
        if let Some(report) = self.record_silenced_at(cache, n, Instant::now()) {
            report.log();
        }
    }

    fn record_silenced_at(&self, cache: EvictedCache, n: u64, now: Instant) -> Option<EvictionReport> {
        let report = self.count_at(cache, n, now, |counts| counts.silenced += n);

        #[cfg(all(feature = "telemetry", not(test)))]
        if n > 0 {
            METRIC_SURB_STORE_EVICTIONS.increment_by(&[cache.into(), SILENCED_CAUSE_LABEL], n);
        }
        report
    }

    /// Closes the interval if `now` is past it, then applies `bump` to the counts of `cache`; returns the closed
    /// interval's counts.
    ///
    /// A count of zero is not an eviction: it returns at once, without taking the lock or closing the
    /// interval. That keeps the common case of a push that evicts nothing off the lock.
    fn count_at(
        &self,
        cache: EvictedCache,
        n: u64,
        now: Instant,
        bump: impl FnOnce(&mut EvictionCounts),
    ) -> Option<EvictionReport> {
        if n == 0 {
            return None;
        }

        // One lock for check, drain and count, so a rollover cannot split an eviction from its interval.
        let mut state = self.state.lock();
        let report = self.close_interval_if_elapsed(&mut state, now);
        bump(&mut state.counts[cache as usize]);
        report
    }

    /// No runtime here, so the first eviction past the interval closes it: a quiet store reports late, not never.
    fn close_interval_if_elapsed(&self, state: &mut IntervalState, now: Instant) -> Option<EvictionReport> {
        if now.duration_since(state.started_at) < self.interval {
            return None;
        }
        state.started_at = now;
        let counts = std::mem::take(&mut state.counts);
        Some(EvictionReport {
            interval: self.interval,
            warn_threshold: self.warn_threshold,
            per_cache: EvictedCache::ALL.map(|cache| (cache, counts[cache as usize])),
        })
    }
}

/// The counts of one closed report interval, ready to be logged.
#[derive(Debug)]
struct EvictionReport {
    interval: Duration,
    warn_threshold: u64,
    per_cache: [(EvictedCache, EvictionCounts); EvictedCache::ALL.len()],
}

impl EvictionReport {
    fn counts(&self, cache: EvictedCache) -> EvictionCounts {
        self.per_cache[cache as usize].1
    }

    /// Whether `cache` evicted enough in the interval for its summary to be a warning: more than the
    /// configured threshold, except for lost shares, which warn at any count.
    ///
    /// A lost share is always worth a warning. It is permanent, and the redundancy budget that absorbs
    /// such losses is finite, so each one brings a cycle closer to being unrecoverable. A dropped
    /// share-less SURB, in contrast, is routine under gate bypass (the sender outproduces what this side
    /// spends), so it keeps the configured threshold like every other cache.
    fn exceeds_threshold(&self, cache: EvictedCache) -> bool {
        let threshold = match cache {
            EvictedCache::RingShare => 0,
            _ => self.warn_threshold,
        };
        self.counts(cache).total() > threshold
    }

    fn log(&self) {
        let interval_secs = self.interval.as_secs();
        for (cache, counts) in self.per_cache {
            #[cfg(all(feature = "telemetry", not(test)))]
            for (cause, value) in [
                (RemovalCause::Expired, counts.expired),
                (RemovalCause::Size, counts.size),
                (RemovalCause::Replaced, counts.replaced),
            ] {
                METRIC_SURB_STORE_EVICTIONS_LAST_INTERVAL.set(&[cache.into(), cause_label(cause)], value as f64);
            }
            // Only the rings discard at pop time.
            #[cfg(all(feature = "telemetry", not(test)))]
            if matches!(cache, EvictedCache::RingShare | EvictedCache::RingPlain) {
                METRIC_SURB_STORE_EVICTIONS_LAST_INTERVAL
                    .set(&[cache.into(), DISCARDED_CAUSE_LABEL], counts.discarded as f64);
                METRIC_SURB_STORE_EVICTIONS_LAST_INTERVAL
                    .set(&[cache.into(), SILENCED_CAUSE_LABEL], counts.silenced as f64);
            }

            if counts.total() == 0 {
                continue;
            }
            if self.exceeds_threshold(cache) {
                tracing::warn!(
                    %cache,
                    expired = counts.expired,
                    size = counts.size,
                    replaced = counts.replaced,
                    discarded = counts.discarded,
                    silenced = counts.silenced,
                    interval_secs,
                    "SURB store evicted entries in the last interval"
                );
            } else {
                tracing::debug!(
                    %cache,
                    expired = counts.expired,
                    size = counts.size,
                    replaced = counts.replaced,
                    discarded = counts.discarded,
                    silenced = counts.silenced,
                    interval_secs,
                    "SURB store evicted entries in the last interval"
                );
            }
        }
    }
}

impl MemorySurbStore {
    /// Creates a new instance with the given configuration.
    pub fn new(cfg: SurbStoreConfig) -> Self {
        #[cfg(all(feature = "telemetry", not(test)))]
        {
            lazy_static::initialize(&METRIC_SURB_STORE_EVICTIONS);
            lazy_static::initialize(&METRIC_SURB_STORE_EVICTIONS_LAST_INTERVAL);
            lazy_static::initialize(&METRIC_SURB_STORE_ADMISSIONS);
            lazy_static::initialize(&METRIC_SURB_STORE_SURBS_HELD);
            lazy_static::initialize(&METRIC_SURB_STORE_SILENCED_RELAYERS);
        }
        let stats = Arc::new(EvictionStats::new(&cfg));
        let budget = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Self {
            // Reply openers are indexed by entire Sender IDs (Pseudonym + SURB ID)
            // in a cascade fashion, allowing the entire batches (by Pseudonym) to be evicted
            // if not used.
            pseudonym_openers: moka::sync::Cache::builder()
                .time_to_idle(cfg.pseudonyms_lifetime.max(MINIMUM_SURB_LIFETIME))
                .eviction_policy(moka::policy::EvictionPolicy::lru())
                .eviction_listener({
                    let stats = stats.clone();
                    move |_pseudonym, _openers, cause| stats.record(EvictedCache::ReplyOpenerBatch, cause)
                })
                .max_capacity(cfg.max_openers_per_pseudonym.max(MINIMUM_OPENER_PSEUDONYMS) as u64)
                .build(),
            // Admitted SURB rings: entered only through `admit`, i.e. only once an established Session
            // stands behind the pseudonym. Sized by `admitted_max_pseudonyms`, which the operator sets
            // at or above `maximum_managed_sessions` — an established Session per pseudonym is the only
            // way to fill this cache, so its ceiling is the operator's own session census, not anything
            // an unauthenticated peer can inflate. Its listener logs at ERROR on a Size removal: that is
            // the one cause that says the config is wrong, since the cache cannot then hold one ring per
            // live Session — an `admitted_overflow` event, worth alerting on.
            //
            // Deliberately no `time_to_idle`. The entry count is already bounded by
            // `admitted_max_pseudonyms`, and every Session teardown retires its entry through
            // `SurbStore::retire`, so a ring's lifetime is exactly its admission's lifetime — the
            // invariant the whole design rests on, which a TTI can only violate. A Session's idle
            // timeout is unbounded above and separate from `pseudonyms_lifetime`, and even at the
            // defaults a Session can sit alive without receiving inbound SURBs for longer than the
            // 600 s TTI. A ring reclaimed by time then silently falls back to the quarantine, whose
            // 16-SURB cap drops the Session's later SURBs and PIX shares — the exact loss admission
            // exists to prevent — and `SessionManager::ping_session` refreshes the session cache but
            // does not re-admit, so nothing would restore it.
            admitted_surbs_per_pseudonym: moka::sync::Cache::builder()
                .eviction_policy(moka::policy::EvictionPolicy::lru())
                .eviction_listener({
                    let stats = stats.clone();
                    move |_pseudonym, _surbs, cause| {
                        // Size is the only cache-driven removal left — the entry otherwise leaves by
                        // `retire`'s explicit removal — so it is the one cause that says the config is
                        // wrong: the cache cannot hold one ring per live Session.
                        if cause == RemovalCause::Size {
                            #[cfg(all(feature = "telemetry", not(test)))]
                            METRIC_SURB_STORE_ADMISSIONS
                                .increment_by(&[SurbAdmissionEvent::AdmittedOverflow.into()], 1);
                            tracing::error!(
                                ?cause,
                                "an admitted SURB ring was evicted for size: admitted_max_pseudonyms is below the \
                                 number of live sessions"
                            );
                        }
                        stats.record(EvictedCache::SurbRing, cause)
                    }
                })
                .max_capacity(cfg.admitted_max_pseudonyms.max(1) as u64)
                .build(),
            // Quarantine rings: whatever pseudonym a `Final` packet chose and no Session has claimed.
            // Capped and aged far below the admitted class — short TTI, few pseudonyms, few SURBs per
            // ring — so unauthenticated churn is absorbed here and, being a physically separate cache,
            // can never evict an admitted ring. The listener keeps the quarantine SURB budget honest for
            // cache-driven removals (expiry, LRU, size): an explicit removal is a promotion or a
            // deliberate take-over, which the promoting code path accounts for itself.
            quarantine_surbs: moka::sync::Cache::builder()
                .time_to_idle(cfg.quarantine_lifetime.max(MINIMUM_SURB_LIFETIME))
                .eviction_policy(moka::policy::EvictionPolicy::lru())
                .eviction_listener({
                    let stats = stats.clone();
                    let budget = Arc::clone(&budget);
                    move |_pseudonym, ring: SurbRingBuffer<HoprSurb>, cause| {
                        if cause != RemovalCause::Explicit {
                            refund_quarantine_budget(&budget, ring.len());
                        }
                        stats.record(EvictedCache::QuarantineRing, cause)
                    }
                })
                .max_capacity(cfg.quarantine_max_pseudonyms.max(MINIMUM_QUARANTINE_PSEUDONYMS) as u64)
                .build(),
            invalidated_relayers: Default::default(),
            silenced_relayers: Default::default(),
            silenced_count: Default::default(),
            generations: moka::sync::Cache::builder()
                // Sending-side state, so it is sized and aged like the sibling sending-side
                // `pseudonym_openers` cache — NOT like the receiving-side admitted/quarantine SURB
                // caches.
                // Retained for the reply-opener window (>= the peer's SURB idle window) so the serial
                // cannot reset to 0 while the peer still holds SURBs it numbers, and bounded by the
                // reply-opener pseudonym capacity (which covers `maximum_managed_sessions`) so LRU
                // pressure from the receiving-side `max_pseudonyms` cannot evict a live sender's
                // generation. See the field doc for why an early eviction would strand the reply path.
                .time_to_idle(cfg.reply_opener_lifetime.max(MINIMUM_OPENER_LIFETIME))
                .eviction_policy(moka::policy::EvictionPolicy::lru())
                .eviction_listener({
                    let stats = stats.clone();
                    move |pseudonym, _generation, cause| {
                        // Expired: the pseudonym was idle for the whole reply-opener window, so the peer no longer
                        // holds SURBs this serial numbers (#8429). Explicit: removed on purpose. Size and Replaced
                        // can drop a serial that is still in use, and the peer then rejects SURBs numbered by it.
                        if matches!(cause, RemovalCause::Expired | RemovalCause::Explicit) {
                            tracing::debug!(%pseudonym, ?cause, "evicting SURB generation for pseudonym");
                        } else {
                            tracing::warn!(%pseudonym, ?cause, "evicting SURB generation for pseudonym");
                        }
                        stats.record(EvictedCache::Generation, cause);
                    }
                })
                .max_capacity(cfg.max_openers_per_pseudonym.max(MINIMUM_OPENER_PSEUDONYMS) as u64)
                .build(),
            quarantine_budget: budget,
            stats,
            cfg: cfg.into(),
        }
    }

    /// Whether `relayer` is currently unusable as a return path's first hop.
    pub fn is_relayer_invalidated(&self, relayer: &HoprKeyIdent) -> bool {
        self.invalidated_relayers.read().contains(relayer)
    }

    /// Whether `relayer` is set aside for silence (see [`SurbStore::set_aside_relayer`]): marked in at least one ring.
    pub fn is_relayer_silenced(&self, relayer: &HoprKeyIdent) -> bool {
        self.silenced_count.load(std::sync::atomic::Ordering::Relaxed) > 0
            && self.silenced_relayers.read().contains(relayer)
    }

    /// How many SURBs the ring of `pseudonym` keeps aside for relayers it holds, as `(share-bearing, share-less)`: part
    /// of `surbs_held` and the capacity, not of `tier_lens`. `None` if there is no ring.
    pub fn held_lens(&self, pseudonym: &HoprPseudonym) -> Option<(usize, usize)> {
        self.admitted_surbs_per_pseudonym
            .get(pseudonym)
            .map(|rb| rb.held_lens())
            .or_else(|| self.quarantine_surbs.get(pseudonym).map(|rb| rb.held_lens()))
    }

    /// Number of relayers currently set aside for silence.
    pub fn silenced_relayer_count(&self) -> usize {
        self.silenced_count.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Ceiling on how many SURBs the admitted ring for `pseudonym` can hold, or `None` when it holds
    /// no admitted ring.
    ///
    /// Observability seam: the ceiling is what an announced target has to raise, since a Session
    /// whose ring is too narrow loses SURBs — and, under PIX, the shares they carried — the moment the
    /// Entry mints past it.
    ///
    /// Note this is a cache `get`, so it records recency on the admitted cache's LRU. Every live
    /// Session holds a ring and the cache is sized for that census, so a read here cannot evict one;
    /// it is only a diagnostic, not a hot path.
    pub fn admitted_ring_ceiling(&self, pseudonym: &HoprPseudonym) -> Option<usize> {
        self.admitted_surbs_per_pseudonym
            .get(pseudonym)
            .map(|ring| ring.capacity())
    }

    /// Capacity for a newly created admitted ring, derived from the Session's announced SURB target.
    ///
    /// The target gets [`SurbStoreConfig::admitted_headroom_percent`] of headroom — the balancer aims
    /// below the ring's ceiling, so a ring exactly the size of the target would overflow on ordinary
    /// overshoot — then is floored at `quarantine_rb_capacity` and ceiled at the operator's
    /// `rb_capacity`. An announced target of `0` means "no announcement" and gets the floor: a ring of
    /// one is a trap the very next packet overflows, and nothing cheaper than the quarantine floor is
    /// worth admitting.
    fn admitted_ring_capacity(&self, expected_surbs: usize) -> usize {
        let floor = self.cfg.quarantine_rb_capacity.max(MINIMUM_QUARANTINE_RB_CAPACITY);
        if expected_surbs == 0 {
            return floor;
        }
        let headroom = expected_surbs.saturating_mul(100 + self.cfg.admitted_headroom_percent as usize) / 100;
        headroom.max(floor).min(self.cfg.rb_capacity.max(MIN_SURB_RB_CAPACITY))
    }

    /// Widens `pseudonym`'s admitted ring for an announced SURB target that changed mid-Session.
    ///
    /// [`admit`](SurbStore::admit) sizes the ring once, from the target in force at establishment,
    /// and a peer may raise that target afterwards: the gnosis_vpn client ramps its balancer from a
    /// ping tier to a main tier seconds into the Session and announces each step (see
    /// gnosis/gnosis_vpn#739). Left alone, the ring keeps the first tier's ceiling while the Entry
    /// mints toward the new one — every SURB past the ceiling is evicted on arrival, and under PIX so
    /// is the share it carried, which is unrecoverable.
    ///
    /// The re-admission path already grows a ring in place (`SurbRingBuffer::raise_capacity` is a
    /// `fetch_max`, so it only ever widens). This is that path, for a peer rather than a successor
    /// Session: it mints no new admission number, so the `token` the Session already holds still
    /// names this admission and its teardown retires it as before. A `token` that no longer names the
    /// pseudonym's current admission is a no-op, for the same reason a stale retire is.
    ///
    /// `expected_surbs` is the *announced target*, not a ring size: the headroom, floor and ceiling
    /// arithmetic is this store's, exactly as in [`admit`](SurbStore::admit).
    pub fn raise_admitted_capacity(&self, pseudonym: &HoprPseudonym, token: u64, expected_surbs: usize) {
        if token == 0 {
            return;
        }

        let capacity = self.admitted_ring_capacity(expected_surbs);
        self.admitted_surbs_per_pseudonym
            .entry_by_ref(pseudonym)
            .and_compute_with(|entry: Option<moka::Entry<HoprPseudonym, AdmittedRing>>| match entry {
                // Only the admission the caller names may be widened, and the ring it holds is kept:
                // this is a ceiling change, not a new admission, so no epoch is stamped and the
                // resident SURBs stay where they are.
                Some(entry) if entry.value().epoch() == token => {
                    entry.value().raise_capacity(capacity);
                    moka::ops::compute::Op::Nop
                }
                // No ring, or a successor's: nothing here is this caller's to widen.
                _ => moka::ops::compute::Op::Nop,
            });
    }

    /// SURBs held for `pseudonym` across both classes.
    ///
    /// Sums the two caches rather than asking one, so the brief dual-ring state around a promotion —
    /// a batch that routed to the quarantine just before `admit` installed the admitted entry, and
    /// that sits there until its insert's post-push re-check folds it in — cannot under-report what
    /// the pseudonym holds.
    fn ring_len(&self, pseudonym: &HoprPseudonym) -> usize {
        let admitted = self
            .admitted_surbs_per_pseudonym
            .get(pseudonym)
            .map(|rb| rb.len())
            .unwrap_or(0);
        let quarantined = self.quarantine_surbs.get(pseudonym).map(|rb| rb.len()).unwrap_or(0);
        admitted + quarantined
    }

    /// Books what a ring-buffer push dropped into the eviction summary, split by what it cost, and the
    /// `replaced_shares` a generation change took out of play. `turned_away`, the part of `evicted` that a full ring
    /// turned away for a relayer it refuses, is a set-aside loss, not overflow.
    fn record_ring_overflow(&self, outcome: &SurbInsertOutcome, replaced_shares: usize, turned_away: DiscardedSurbs) {
        // The total that `num_evicted_surbs` carries upwards, and the Exit books into its flow
        // estimate, cannot tell a lost share from a lost return path, and only the former always
        // warrants a warning. Recording a count of zero is free, so the usual push, which overflows
        // nothing, takes no lock here.
        self.stats.record_many(
            EvictedCache::RingPlain,
            RemovalCause::Size,
            outcome
                .evicted
                .saturating_sub(outcome.evicted_shares)
                .saturating_sub(turned_away.plain) as u64,
        );
        self.stats.record_many(
            EvictedCache::RingShare,
            RemovalCause::Size,
            outcome.evicted_shares.saturating_sub(turned_away.shares) as u64,
        );
        self.stats
            .record_silenced(EvictedCache::RingPlain, turned_away.plain as u64);
        self.stats
            .record_silenced(EvictedCache::RingShare, turned_away.shares as u64);
        self.stats
            .record_many(EvictedCache::RingShare, RemovalCause::Replaced, replaced_shares as u64);
    }

    /// Removes `pseudonym`'s quarantine ring, if it has one, and refunds what it held to the budget.
    ///
    /// The removal is an `and_compute_with`, not a plain `remove`, because that is what serialises it
    /// against [`push_into_quarantine`](Self::push_into_quarantine): moka runs computes on one key one
    /// at a time, but a `remove` does not join that queue. With a plain `remove`, a push that had
    /// already looked the ring up could land its batch *after* the removal had drained the ring — in a
    /// ring no cache holds any more, where no lookup ever finds it. Serialised, a push either finishes
    /// before the removal (and its batch leaves with the ring) or starts after it (and creates a fresh
    /// ring, which its own post-push re-check then folds).
    ///
    /// `Op::Remove` is an explicit removal the quarantine listener skips, so the refund is made here.
    fn take_quarantine_ring(&self, pseudonym: &HoprPseudonym) -> Option<SurbRingBuffer<HoprSurb>> {
        let removed = self.quarantine_surbs.entry_by_ref(pseudonym).and_compute_with(
            |entry: Option<moka::Entry<HoprPseudonym, SurbRingBuffer<HoprSurb>>>| match entry {
                Some(_) => moka::ops::compute::Op::Remove,
                None => moka::ops::compute::Op::Nop,
            },
        );

        match removed {
            moka::ops::compute::CompResult::Removed(entry) => {
                let ring = entry.into_value();
                refund_quarantine_budget(&self.quarantine_budget, ring.len());
                Some(ring)
            }
            _ => None,
        }
    }

    /// Moves everything `pseudonym`'s quarantine ring holds into `admitted`, removing the quarantine
    /// ring. Returns what the push into `admitted` did, or `None` if there was nothing to move.
    ///
    /// The ring is drained as it stands: a promoted SURB already earned its slot, and the push into
    /// `admitted` is judged against the admitted ceiling, not the quarantine's.
    fn fold_quarantine_into(
        &self,
        pseudonym: &HoprPseudonym,
        admitted: &SurbRingBuffer<HoprSurb>,
    ) -> Option<SurbInsertOutcome> {
        let quarantined = self.take_quarantine_ring(pseudonym)?;
        self.fold_taken_into(quarantined, admitted)
    }

    /// The second half of [`fold_quarantine_into`](Self::fold_quarantine_into), on a quarantine ring already taken out
    /// of its cache (a seam for tests that replay interleavings with a reinstatement).
    fn fold_taken_into(
        &self,
        quarantined: SurbRingBuffer<HoprSurb>,
        admitted: &SurbRingBuffer<HoprSurb>,
    ) -> Option<SurbInsertOutcome> {
        // Its marks go with it, by the sweep's rule for a relayer no longer in the node-wide list (read-locked): a
        // refusal becomes a name, a hold is dropped. A reinstatement before this has left the list, and one after
        // walks the admitted ring (see `admit`). The list is not touched when there are no marks, so an `admit` of an
        // unmarked ring never waits for a take-back walk.
        let marks = quarantined.marks();
        if !marks.is_empty() {
            let set = self.silenced_relayers.read();
            admitted.merge_marks(
                &marks,
                |relayer, stance| match *stance {
                    RelayerStance::Named { .. } => Some(*stance),
                    _ if set.contains(relayer) => Some(*stance),
                    RelayerStance::Refuse { since } => Some(RelayerStance::Named { since }),
                    RelayerStance::Hold { .. } => None,
                },
                is_through,
            );
        }
        let (generation, held) = quarantined.take_all();
        // Carry the untaken discards along: the ring is gone after this. Each swap and add is atomic, so a concurrent
        // take sees the tally before or after the add. Each unit is moved by exactly one swap, so it is booked once,
        // though two concurrent takes may split the shares and plain counts between them.
        //
        // A `find_surb` that popped from this ring just before `admit` installed the entry may book onto a tally no
        // cache holds; `move_discards_of_admitted_quarantine_pop` re-checks and moves it across. `admit` installs the
        // entry before this swap, so one of the two moves each unit, exactly once.
        admitted.add_unbooked_discards(quarantined.take_unbooked_discards());
        let (outcome, replaced_shares, turned_away) = admitted.push_counting(held, generation?);
        self.record_ring_overflow(&outcome, replaced_shares, turned_away);
        Some(outcome)
    }

    /// Pushes a batch into an admitted ring, after folding in whatever a quarantine ring for the same
    /// pseudonym still holds.
    ///
    /// The fold-in is re-done here rather than left to `admit`, because an insert that routed to the
    /// quarantine just before `admit` installed this entry can leave a ring behind there — and
    /// because `admit` itself must not be called again: it would mint a fresh admission number the
    /// manager's token no longer names, leaving the Session's deferred retire matching nothing while
    /// the entry it stamped holds a number no retire will ever present.
    ///
    /// It is also why only `admit` creates an admitted entry: an insert that minted one itself would
    /// have no admission number to stamp, and a ring stamped with the sentinel is one no retire ever
    /// removes.
    ///
    /// The outcome adds what the fold-in evicted and superseded to what the push did, as the quarantine
    /// arm does: those SURBs were booked when their packets arrived, and the decoder can book their
    /// leaving only from this outcome.
    fn push_into_admitted(
        &self,
        pseudonym: &HoprPseudonym,
        admitted: &AdmittedRing,
        surbs: Vec<(HoprSurbId, HoprSurb)>,
        generation: u8,
    ) -> SurbInsertOutcome {
        let folded = self.fold_quarantine_into(pseudonym, admitted).unwrap_or_default();

        let (outcome, replaced_shares, turned_away) = admitted.push_counting(surbs, generation);
        self.record_ring_overflow(&outcome, replaced_shares, turned_away);
        SurbInsertOutcome {
            retained: outcome.retained,
            evicted: outcome.evicted + folded.evicted,
            evicted_shares: outcome.evicted_shares + folded.evicted_shares,
            superseded: outcome.superseded + folded.superseded,
        }
    }

    /// Pushes a batch into `pseudonym`'s quarantine ring, creating the ring if it has none, and books
    /// the change in the quarantine budget.
    ///
    /// The push runs inside an `and_compute_with` so it is serialised against
    /// [`take_quarantine_ring`](Self::take_quarantine_ring) — see there for the batch a plain lookup
    /// would lose. The budget is booked inside the compute too: a promotion queued behind this push
    /// refunds what the ring holds as soon as the compute ends, and an increment landing after that
    /// refund would count SURBs the quarantine no longer holds. The change is what the push itself did under the
    /// ring's lock (the batch less what it evicted and superseded), not a length delta that a pop or a purge
    /// between two reads would skew.
    fn push_into_quarantine(
        &self,
        pseudonym: &HoprPseudonym,
        surbs: Vec<(HoprSurbId, HoprSurb)>,
        generation: u8,
    ) -> SurbInsertOutcome {
        let mut pushed = SurbInsertOutcome::default();
        let mut replaced_shares = 0;
        let mut turned_away = DiscardedSurbs::default();
        self.quarantine_surbs.entry_by_ref(pseudonym).and_compute_with(
            |entry: Option<moka::Entry<HoprPseudonym, SurbRingBuffer<HoprSurb>>>| {
                // The entry's value shares its buffer with the cache's, so a push through it lands in
                // the ring the cache holds and the entry is kept as it is. A new ring is pushed into
                // before it is put: nothing can see it until the compute ends.
                let (ring, op) = match entry {
                    Some(entry) => (entry.into_value(), moka::ops::compute::Op::Nop),
                    None => {
                        let ring = SurbRingBuffer::new(self.cfg.quarantine_rb_capacity);
                        (ring.clone(), moka::ops::compute::Op::Put(ring))
                    }
                };

                let incoming = surbs.len();
                (pushed, replaced_shares, turned_away) = ring.push_counting(surbs, generation);
                // What the push did to the ring, from its own counts: each newcomer either grew the ring or added
                // one to `evicted`; a newer generation's clear and an older generation's whole batch are in
                // `superseded`.
                let left = pushed.evicted + pushed.superseded;
                match incoming.checked_sub(left) {
                    Some(grown) => {
                        self.quarantine_budget
                            .fetch_add(grown, std::sync::atomic::Ordering::Relaxed);
                    }
                    None => refund_quarantine_budget(&self.quarantine_budget, left - incoming),
                }
                op
            },
        );

        self.record_ring_overflow(&pushed, replaced_shares, turned_away);
        pushed
    }

    /// Sheds whole quarantine rings until `incoming` more SURBs fit under the quarantine budget, or no
    /// ring that holds anything is left. Returns how many rings it shed.
    ///
    /// The victims are uniformly untrusted, so their order is arbitrary — moka's `iter` gives no order
    /// to lean on. Rings a lookup has already emptied are skipped: they free no budget, and choosing
    /// them would spend a pass on nothing while rings that do hold SURBs stay put. Each pass sheds a
    /// bounded number of rings, so an insert at saturation frees room for several after it rather than
    /// draining one ring per insert; passes repeat only while the batch still does not fit, and their
    /// number is capped by what the cache can hold, so a counter that drifted above what the rings
    /// actually hold costs one sweep of the quarantine, not a loop.
    ///
    /// The rings are collected before any is removed: moka holds the cache lock for a live `iter`, so
    /// a removal inside it would deadlock against itself.
    fn drain_quarantine_budget(&self, incoming: usize) -> usize {
        const VICTIMS_PER_PASS: usize = 64;
        let fits = || {
            self.quarantine_budget.load(std::sync::atomic::Ordering::Relaxed) + incoming
                <= self.cfg.quarantine_surb_budget
        };
        let max_passes = self
            .cfg
            .quarantine_max_pseudonyms
            .max(MINIMUM_QUARANTINE_PSEUDONYMS)
            .div_ceil(VICTIMS_PER_PASS);

        let mut shed = 0;
        for _ in 0..max_passes {
            if fits() {
                break;
            }
            let victims: Vec<HoprPseudonym> = self
                .quarantine_surbs
                .iter()
                .filter(|(_, ring)| ring.len() > 0)
                .take(VICTIMS_PER_PASS)
                .map(|(key, _)| *key)
                .collect();
            if victims.is_empty() {
                break;
            }
            // Removed through the same serialised path as a promotion, so a push racing the drain on a
            // victim lands either in the ring being shed (and leaves with it, refunded) or in a fresh
            // one — never in a ring the cache no longer holds while the budget still counts it.
            for key in &victims {
                if self.take_quarantine_ring(key).is_some() {
                    shed += 1;
                }
            }
        }
        self.quarantine_surbs.run_pending_tasks();
        shed
    }

    /// The quarantine arm of [`SurbStore::insert_surbs`], split out so a test can drive it directly:
    /// it is reached when `insert_surbs`' admission lookup found no entry, and the interesting case —
    /// `admit` landing between that lookup and the push here — cannot be forced from outside.
    ///
    /// That case is why the push is followed by a re-check. `admit` installs the admitted entry first
    /// and promotes the quarantine ring second, so a batch pushed here either lands before the
    /// promotion (and is promoted with the ring) or after it, when the entry is already in place and
    /// the re-check below finds it and folds the batch in. Without the re-check the batch would sit in
    /// a quarantine ring that `find_surb` no longer consults — it reads the admitted ring once one
    /// exists — until a later admitted insert happened to fold it in, or the quarantine's TTI, cap or
    /// budget drain discarded it.
    fn insert_surbs_into_quarantine(
        &self,
        pseudonym: &HoprPseudonym,
        surbs: Vec<(HoprSurbId, HoprSurb)>,
        generation: u8,
    ) -> SurbInsertOutcome {
        // The quarantine is the only class an unauthenticated peer can write into, so the budget
        // applies here and only here. Refusing an admitted batch to protect it would trade live
        // PIX shares for untrusted ones.
        if self.quarantine_budget.load(std::sync::atomic::Ordering::Relaxed) + surbs.len()
            > self.cfg.quarantine_surb_budget
        {
            let evicted_rings = self.drain_quarantine_budget(surbs.len());

            #[cfg(all(feature = "telemetry", not(test)))]
            METRIC_SURB_STORE_ADMISSIONS
                .increment_by(&[SurbAdmissionEvent::QuarantineEvicted.into()], evicted_rings as u64);
            #[cfg(not(all(feature = "telemetry", not(test))))]
            let _ = evicted_rings;

            // Still over? Then the cache's own bound is the wall and the batch is refused whole:
            // it is unadmitted traffic, so turning it away costs return paths, not shares held for
            // a Session. `retained` reports what the pseudonym still holds in either class, and
            // `evicted_shares` the shares the refused batch actually carried — the caller above
            // reads `evicted` as "SURBs that left or never entered the store", which a refusal is.
            let over = self.quarantine_budget.load(std::sync::atomic::Ordering::Relaxed) + surbs.len()
                > self.cfg.quarantine_surb_budget;
            if over {
                // Unless the pseudonym was admitted while the drain ran: an admitted batch is never
                // refused, so it goes where it now belongs.
                if let Some(admitted) = self.admitted_surbs_per_pseudonym.get(pseudonym) {
                    return self.insert_surbs_into_admitted(pseudonym, admitted, surbs, generation);
                }

                #[cfg(all(feature = "telemetry", not(test)))]
                METRIC_SURB_STORE_ADMISSIONS.increment_by(&[SurbAdmissionEvent::QuarantineRefused.into()], 1);
                tracing::debug!(
                    %pseudonym,
                    num_surbs = surbs.len(),
                    budget = self.cfg.quarantine_surb_budget,
                    "refusing unadmitted SURBs: the quarantine SURB budget is exhausted"
                );
                return SurbInsertOutcome {
                    retained: self.ring_len(pseudonym),
                    evicted: surbs.len(),
                    evicted_shares: surbs.iter().filter(|(_, surb)| surb.ssa_index().is_some()).count(),
                    // Refused whole and booked as `evicted` above; the generation rule took nothing.
                    superseded: 0,
                };
            }
        }

        let pushed = self.push_into_quarantine(pseudonym, surbs, generation);

        // The re-check. An `admit` that landed after `insert_surbs`' routing lookup either promoted
        // after the push above, taking the batch with the ring, or before it — and then its entry,
        // installed ahead of the promotion, is in place by now and the batch is folded in here.
        let Some(admitted) = self.admitted_surbs_per_pseudonym.get(pseudonym) else {
            return pushed;
        };
        match self.fold_quarantine_into(pseudonym, &admitted) {
            Some(folded) => SurbInsertOutcome {
                retained: folded.retained,
                evicted: pushed.evicted + folded.evicted,
                evicted_shares: pushed.evicted_shares + folded.evicted_shares,
                superseded: pushed.superseded + folded.superseded,
            },
            // Nothing left to fold: `admit`'s own promotion, or a concurrent insert, already moved it.
            None => SurbInsertOutcome {
                retained: admitted.len(),
                ..pushed
            },
        }
    }

    /// The admitted arm of [`SurbStore::insert_surbs`], split out so a test can drive it directly:
    /// it is reached when `insert_surbs`' admission lookup finds an entry, which is only ever the one
    /// `admit` installed — no insert may create one — and cannot be forced from outside.
    ///
    /// `admitted` is the entry the real `admit` installed, carrying the admission number the
    /// SessionManager threads back to `retire`. It is used as it stands rather than `admit` being
    /// called again: a second `admit` would mint a fresh number the manager's token no longer names,
    /// and the deferred retire would then match nothing, leaking the Session's ring until its teardown
    /// never comes. What is re-done here is only the fold-in of a quarantine ring, which an insert
    /// that routed there just before `admit` installed this entry can have left behind.
    fn insert_surbs_into_admitted(
        &self,
        pseudonym: &HoprPseudonym,
        admitted: AdmittedRing,
        surbs: Vec<(HoprSurbId, HoprSurb)>,
        generation: u8,
    ) -> SurbInsertOutcome {
        self.push_into_admitted(pseudonym, &admitted, surbs, generation)
    }

    /// Re-check of a quarantine-ring pop once its discards are booked: if `pseudonym` was admitted meanwhile, the fold
    /// in `admit` may have swapped the tally away, so move what `quarantine_ring` (the pop's clone) still tallies into
    /// the admitted ring, where `take_discarded_surbs` looks.
    fn move_discards_of_admitted_quarantine_pop(
        &self,
        pseudonym: &HoprPseudonym,
        quarantine_ring: &SurbRingBuffer<HoprSurb>,
    ) {
        if let Some(admitted) = self.admitted_surbs_per_pseudonym.get(pseudonym) {
            admitted
                .ring
                .add_unbooked_discards(quarantine_ring.take_unbooked_discards());
        }
    }

    /// Enters `relayer` in the node-wide list of relayers set aside (`is_relayer_silenced`, the count, the metric);
    /// returns whether it was in it already. It decides no pop: that is the ring's mark.
    ///
    /// The list arbitrates which marks are alive: a pass enters the relayer *before* it marks a ring, a promotion
    /// merges only marks of relayers in it, and a reinstatement leaves it before it clears any mark, each under the
    /// list's lock, so that a mark cannot outlive its relayer's entry (the sweep clears the rest). Lock order: this one
    /// first, a ring's after; a pop takes a ring's lock only.
    fn mark_silenced(&self, relayer: &HoprKeyIdent) -> bool {
        let mut set = self.silenced_relayers.write();
        let was = !set.insert(*relayer);
        self.silenced_count
            .store(set.len(), std::sync::atomic::Ordering::Relaxed);
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_SURB_STORE_SILENCED_RELAYERS.set(set.len() as f64);
        was
    }

    /// Takes `relayer` out of the node-wide list again (a pass that marked no ring).
    fn forget_silenced(&self, relayer: &HoprKeyIdent) {
        let mut set = self.silenced_relayers.write();
        set.remove(relayer);
        self.silenced_count
            .store(set.len(), std::sync::atomic::Ordering::Relaxed);
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_SURB_STORE_SILENCED_RELAYERS.set(set.len() as f64);
    }

    /// The single pass of [`SurbStore::set_aside_relayer`] (`stance` refuse) and [`SurbStore::hold_relayer_aside`]
    /// (hold): every ring is looked at under one acquisition of its lock.
    ///
    /// A ring that holds SURBs through `relayer` and through a witness is corroborated: its SURBs through `relayer` are
    /// purged (refuse) or moved to its held set (hold), and the ring is marked. Otherwise the SURBs stay, and so does
    /// the ring's mark if it has one. A ring with no SURB through `relayer` is not touched.
    ///
    /// Witnesses are `answering` without `relayer` and without relayers whose channel is invalidated, taken as of the
    /// start of the pass: a witness whose channel closes during the walk still counts for the rings after it, as it
    /// would for a close just after a ring's decision.
    ///
    /// A ring that `admit` folds into an admitted ring between the quarantine and the admitted pass can be missed (or
    /// marked after its marks were carried over); the next pass sets it right.
    ///
    /// The relayer enters the node-wide list first (see [`mark_silenced`](Self::mark_silenced)) and leaves it again if
    /// no ring has it set aside after the pass.
    fn set_aside(
        &self,
        relayer: &HoprKeyIdent,
        answering: &HashSet<HoprKeyIdent>,
        now: Instant,
        stance: SetAsideStance,
    ) -> SetAsideOutcome {
        let witnesses: HashSet<HoprKeyIdent> = {
            let invalidated = self.invalidated_relayers.read();
            answering
                .iter()
                .filter(|id| *id != relayer && !invalidated.contains(id))
                .copied()
                .collect()
        };
        let was_listed = self.mark_silenced(relayer);
        let mut purged: HashMap<HoprPseudonym, DiscardedSurbs> = HashMap::new();
        let mut held: HashMap<HoprPseudonym, DiscardedSurbs> = HashMap::new();
        let (mut stock_rings, mut kept_rings, mut marked_rings) = (0, 0, 0);
        let mut visit = |pseudonym: &HoprPseudonym, ring: &SurbRingBuffer<HoprSurb>, quarantine: bool| {
            match ring.set_aside_scan(
                relayer,
                now,
                stance,
                |surb| is_through(surb, relayer),
                |surb| is_through_any(surb, &witnesses),
            ) {
                RingScan::NoStock { marked } => marked_rings += usize::from(marked),
                RingScan::Uncorroborated { marked } => {
                    stock_rings += 1;
                    if marked {
                        marked_rings += 1;
                    } else {
                        kept_rings += 1;
                    }
                }
                RingScan::Held(moved) => {
                    stock_rings += 1;
                    marked_rings += 1;
                    add_purged(&mut held, pseudonym, moved);
                }
                RingScan::Purged(removed) => {
                    stock_rings += 1;
                    marked_rings += 1;
                    if quarantine {
                        // What left the quarantine is no longer held against its budget.
                        refund_quarantine_budget(&self.quarantine_budget, removed.total());
                    }
                    add_purged(&mut purged, pseudonym, removed);
                }
            }
        };
        for (pseudonym, admitted) in self.admitted_surbs_per_pseudonym.iter() {
            visit(&pseudonym, &admitted.ring, false);
        }
        for (pseudonym, ring) in self.quarantine_surbs.iter() {
            visit(&pseudonym, &ring, true);
        }

        if marked_rings == 0 {
            if !was_listed {
                self.forget_silenced(relayer);
            }
            return SetAsideOutcome::Uncorroborated { stock_rings };
        }
        let (shares, plain) = purged.values().fold((0, 0), |(s, p), d| (s + d.shares, p + d.plain));
        self.stats.record_silenced(EvictedCache::RingShare, shares as u64);
        self.stats.record_silenced(EvictedCache::RingPlain, plain as u64);
        SetAsideOutcome::SetAside {
            purged: purged.into_iter().collect(),
            held: held.into_iter().collect(),
            marked_rings,
            kept_rings,
        }
    }

    /// The side of [`SurbStore::unsilence_relayer`] that walks the rings. The relayer leaves the node-wide list first,
    /// and the list's write lock is kept during the walk, so that a promotion (which merges marks under the read lock,
    /// only those of relayers in the list) either merged before, into a ring walked here, or merges nothing.
    fn reinstate_relayer(&self, relayer: &HoprKeyIdent) -> Vec<ReturnedSurbs> {
        let mut set = self.silenced_relayers.write();
        set.remove(relayer);
        self.silenced_count
            .store(set.len(), std::sync::atomic::Ordering::Relaxed);
        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_SURB_STORE_SILENCED_RELAYERS.set(set.len() as f64);

        let mut returned = Vec::new();
        let mut visit = |pseudonym: &HoprPseudonym, ring: &SurbRingBuffer<HoprSurb>| {
            if let RingReinstate::TakenBack { since, counts } =
                ring.reinstate(relayer, |surb| is_through(surb, relayer))
                && counts.total() > 0
            {
                returned.push(ReturnedSurbs {
                    pseudonym: *pseudonym,
                    counts,
                    since,
                });
            }
        };
        for (pseudonym, admitted) in self.admitted_surbs_per_pseudonym.iter() {
            visit(&pseudonym, &admitted.ring);
        }
        for (pseudonym, ring) in self.quarantine_surbs.iter() {
            visit(&pseudonym, &ring);
        }
        returned
    }

    /// The sweep of stale marks at `now`: a hold of a relayer not in the node-wide list goes (its SURBs return to the
    /// tiers), a stale refusal becomes a naming-only stance, and naming-only stances older than [`NAMED_FOR`] are
    /// forgotten. The list's read lock is held during the walk, so that a pass is never seen half way. Returns what
    /// went back.
    fn sweep_stale_marks(&self, now: Instant) -> Vec<ReturnedSurbs> {
        let set = self.silenced_relayers.read();
        let mut returned = Vec::new();
        let mut visit = |pseudonym: &HoprPseudonym, ring: &SurbRingBuffer<HoprSurb>| {
            for (_, since, counts) in ring.sweep_marks(now, |relayer| set.contains(relayer), is_through) {
                if counts.total() > 0 {
                    returned.push(ReturnedSurbs {
                        pseudonym: *pseudonym,
                        counts,
                        since,
                    });
                }
            }
        };
        for (pseudonym, admitted) in self.admitted_surbs_per_pseudonym.iter() {
            visit(&pseudonym, &admitted.ring);
        }
        for (pseudonym, ring) in self.quarantine_surbs.iter() {
            visit(&pseudonym, &ring);
        }
        returned
    }

    /// Sets `relayer` aside in every ring that exists, corroborated or not, and purges what it holds there. For tests
    /// where the corroboration is not the point.
    #[cfg(test)]
    fn silence_relayer(&self, relayer: &HoprKeyIdent) -> Vec<(HoprPseudonym, DiscardedSurbs)> {
        self.mark_silenced(relayer);
        let mut purged: HashMap<HoprPseudonym, DiscardedSurbs> = HashMap::new();
        for (pseudonym, admitted) in self.admitted_surbs_per_pseudonym.iter() {
            add_purged(
                &mut purged,
                &pseudonym,
                admitted.ring.force_silence(relayer, |surb| is_through(surb, relayer)),
            );
        }
        for (pseudonym, ring) in self.quarantine_surbs.iter() {
            let removed = ring.force_silence(relayer, |surb| is_through(surb, relayer));
            refund_quarantine_budget(&self.quarantine_budget, removed.total());
            add_purged(&mut purged, &pseudonym, removed);
        }
        let (shares, plain) = purged.values().fold((0, 0), |(s, p), d| (s + d.shares, p + d.plain));
        self.stats.record_silenced(EvictedCache::RingShare, shares as u64);
        self.stats.record_silenced(EvictedCache::RingPlain, plain as u64);
        purged.into_iter().collect()
    }

    /// Whether a stored SURB can still be used to reply: its first relayer must still be payable and
    /// must not be set aside in the ring it is in. See [`surb_verdict`](Self::surb_verdict).
    #[cfg(test)]
    fn is_surb_usable(&self, surb: &HoprSurb, ring_refuses: bool) -> bool {
        self.surb_verdict(surb, ring_refuses) == SurbVerdict::Usable
    }

    /// What to do with a stored SURB at pop time.
    ///
    /// A direct return path is exempt from both checks: its "first relayer" is the final recipient, which needs no
    /// channel (RFC-0003 §3.2, RFC-0006 §6.1) and is not a relayer this node sets aside.
    ///
    /// `ring_refuses` is the ring's own mark on the SURB's first relayer, read by the pop under the ring's lock; an
    /// invalidated relayer is refused before it counts.
    fn surb_verdict(&self, surb: &HoprSurb, ring_refuses: bool) -> SurbVerdict {
        match surb.additional_data_receiver.proof_of_relay_values().chain_length() {
            // Direct return path: the "first relayer" is the final recipient, which needs no channel.
            1 => SurbVerdict::Usable,
            // A chain length is hops + 1, so 0 cannot occur on a well-formed SURB. Refuse it rather
            // than let a malformed value pass as "direct" and bypass the check below.
            //
            // The length is an unvalidated byte off a SURB minted by the counterparty, so this is a
            // statement about that peer, not a local fault we could act on: `warn`, not `error`.
            0 => {
                tracing::warn!(
                    first_relayer = %surb.first_relayer,
                    "refusing a malformed SURB declaring a zero-length return path"
                );
                SurbVerdict::Invalidated
            }
            _ => {
                if self.invalidated_relayers.read().contains(&surb.first_relayer) {
                    tracing::trace!(
                        first_relayer = %surb.first_relayer,
                        "refusing a SURB whose first relayer is invalidated"
                    );
                    return SurbVerdict::Invalidated;
                }
                if ring_refuses {
                    tracing::trace!(
                        first_relayer = %surb.first_relayer,
                        "refusing a SURB whose first relayer is set aside in its ring"
                    );
                    SurbVerdict::Silenced
                } else {
                    SurbVerdict::Usable
                }
            }
        }
    }
}

impl MemorySurbStore {
    /// The usability test of a pop: counts into `silenced` what the ring's own marks refuse.
    fn pop_test<'a>(
        &'a self,
        silenced: &'a std::cell::Cell<DiscardedSurbs>,
    ) -> impl Fn(&HoprSurbId, &HoprSurb, bool) -> bool + 'a {
        move |_, surb, ring_refuses| match self.surb_verdict(surb, ring_refuses) {
            SurbVerdict::Usable => true,
            SurbVerdict::Invalidated => false,
            SurbVerdict::Silenced => {
                let mut tally = silenced.get();
                if surb.ssa_index().is_some() {
                    tally.shares += 1;
                } else {
                    tally.plain += 1;
                }
                silenced.set(tally);
                false
            }
        }
    }

    /// Books what a pop discarded into the eviction stats, `silenced` of it by cause.
    fn record_pop_discards(&self, discarded: DiscardedSurbs, silenced: DiscardedSurbs) {
        self.stats
            .record_discarded(EvictedCache::RingShare, (discarded.shares - silenced.shares) as u64);
        self.stats
            .record_discarded(EvictedCache::RingPlain, (discarded.plain - silenced.plain) as u64);
        self.stats
            .record_silenced(EvictedCache::RingShare, silenced.shares as u64);
        self.stats
            .record_silenced(EvictedCache::RingPlain, silenced.plain as u64);
    }
}

impl Default for MemorySurbStore {
    fn default() -> Self {
        Self::new(SurbStoreConfig::default())
    }
}

impl SurbStore for MemorySurbStore {
    #[tracing::instrument(skip_all, level = "trace", fields(?matcher), ret)]
    fn find_surb(&self, matcher: SurbMatcher) -> Option<FoundSurb> {
        let pseudonym = matcher.pseudonym();
        // The admitted ring is consulted first: it is the one an established Session stands behind,
        // so a SURB there is worth more than one held on speculation. The quarantine is consulted only
        // because a pseudonym can legitimately receive SURBs before its Session is established (probe
        // replies, the one-RTT window before `admit` fires) — a hit there is handed out, but it is
        // *not* promoted: which pseudonym deserves admission is decided by the Session lifecycle alone,
        // and `matcher` names a pseudonym an unauthenticated counterparty chose, so promoting on a pop
        // would let that counterparty mint itself into the admitted class.
        let is_quarantine = self.admitted_surbs_per_pseudonym.get(&pseudonym).is_none();
        let surbs_for_pseudonym = if is_quarantine {
            self.quarantine_surbs.get(&pseudonym)?
        } else {
            // Deref'd to the ring: the caller below sees a `SurbRingBuffer` either way, and the
            // admission number riding on the entry is this method's business only insofar as it must
            // not touch it — a pop must not disturb the guard the deferred retire checks.
            self.admitted_surbs_per_pseudonym.get(&pseudonym)?.ring
        };
        let (pop, removed) = match matcher {
            // SURBs whose return path no longer has a usable first edge are dropped on the way,
            // rather than handed out only to have the reply fail to be paid for. They are counted like evictions and
            // held for the caller to take (`take_discarded_surbs`): a pop that discards them all has no `FoundSurb`
            // to tell the Session.
            SurbMatcher::Pseudonym(_) => {
                // Told apart by cause for the eviction stats; the tally the Session books from counts both alike.
                let silenced = std::cell::Cell::new(DiscardedSurbs::default());
                let (popped, discarded) = surbs_for_pseudonym.pop_next_valid_counting(self.pop_test(&silenced));
                self.record_pop_discards(discarded, silenced.get());
                surbs_for_pseudonym.add_unbooked_discards(discarded);
                if is_quarantine {
                    self.move_discards_of_admitted_quarantine_pop(&pseudonym, &surbs_for_pseudonym);
                }
                let removed = discarded.total() + usize::from(popped.is_some());
                (
                    popped.map(|popped_surb| (popped_surb.id, popped_surb.surb, popped_surb.remaining)),
                    removed,
                )
            }
            // The following code intentionally only checks the oldest SURB of the tier that would be
            // consumed next (share-bearing SURBs first, share-less ones once none are left) and does
            // not search the entire RB.
            // This is because the exact match use-case is suited only for situations
            // when there is a single SURB in the RB.
            // A matching head that fails the pseudonym pop's test is discarded and booked, and the pop finds nothing.
            SurbMatcher::Exact(id) => {
                let silenced = std::cell::Cell::new(DiscardedSurbs::default());
                let (popped, discarded) =
                    surbs_for_pseudonym.pop_one_if_has_id_counting(&id.surb_id(), self.pop_test(&silenced));
                self.record_pop_discards(discarded, silenced.get());
                surbs_for_pseudonym.add_unbooked_discards(discarded);
                if is_quarantine {
                    self.move_discards_of_admitted_quarantine_pop(&pseudonym, &surbs_for_pseudonym);
                }
                let removed = discarded.total() + usize::from(popped.is_some());
                (
                    popped.map(|popped_surb| (popped_surb.id, popped_surb.surb, popped_surb.remaining)), // = likely 0
                    removed,
                )
            }
        };

        if is_quarantine {
            // Refund what this pop removed (its discards and the SURB it returns), not a length delta that
            // a racing purge or insert would skew. It must precede the `pop?` below: a lookup that discards
            // everything yields `None`, and those SURBs left the store all the same.
            refund_quarantine_budget(&self.quarantine_budget, removed);
        }

        let (id, surb, remaining) = pop?;

        Some(FoundSurb {
            sender_id: HoprSenderId::from_pseudonym_and_id(&pseudonym, id),
            surb,
            remaining,
        })
    }

    fn take_discarded_surbs(&self, pseudonym: &HoprPseudonym) -> DiscardedSurbs {
        // The admitted ring if there is one, else the quarantine's.
        match self.admitted_surbs_per_pseudonym.get(pseudonym) {
            Some(admitted) => admitted.ring.take_unbooked_discards(),
            None => self
                .quarantine_surbs
                .get(pseudonym)
                .map(|ring| ring.take_unbooked_discards())
                .unwrap_or_default(),
        }
    }

    #[tracing::instrument(skip_all, level = "trace", fields(%pseudonym, num_surbs = surbs.len()))]
    fn insert_surbs(&self, pseudonym: HoprPseudonym, mut surbs: Vec<(HoprSurbId, HoprSurb)>) -> SurbInsertOutcome {
        // A batch is one packet's worth of SURBs, minted by the creator at a single generation, so
        // the generation of the first stands for the whole batch. An empty batch carries no
        // generation and must not create or disturb the buffer.
        let Some(generation) = surbs
            .first()
            .map(|(_, surb)| surb.additional_data_receiver.generation())
        else {
            return SurbInsertOutcome {
                retained: self.ring_len(&pseudonym),
                evicted: 0,
                evicted_shares: 0,
                superseded: 0,
            };
        };

        // That "single generation" holds by construction only for a batch minted by an honest
        // creator: `PacketRouting::ForwardPath` stamps one generation into every SURB it mints. On
        // this side the batch is parsed out of a counterparty-controlled payload, so enforce it
        // rather than assume it — otherwise a mixed batch smuggles SURBs for a superseded return
        // path into a buffer the push below labels with the newer generation, where no later push
        // can clear them. The first SURB always survives, so the buffer is never created empty.
        let mixed = surbs.len();
        surbs.retain(|(_, surb)| surb.additional_data_receiver.generation() == generation);
        let dropped = mixed - surbs.len();
        if dropped > 0 {
            // A statement about the peer that minted the batch, not a local fault: `warn`, not
            // `error`. These are not capacity pressure, so they stay out of the `evicted` count; they
            // are `superseded` below, because the packet reported them as received and the Exit's flow
            // estimate has to see that they never reached the store.
            tracing::warn!(
                %pseudonym,
                dropped,
                generation,
                "discarding SURBs whose generation disagrees with the rest of their batch"
            );
        }

        // Route on the admitted cache itself: it holds an entry — often an empty ring — for exactly
        // as long as a Session stands behind the pseudonym, so this one lookup is both the admission
        // test and the source of truth. A separate marker cache would have to be kept in step with
        // the ring across evictions and admits, and a desync there either loses a live ring to the
        // quarantine's tiny cap or lets a superseded marker resurrect it.
        //
        // The lookup *takes* the entry rather than inserting one: only `admit` may create an admitted
        // entry. `entry_by_ref(...).or_insert_with(...)` would recreate an epoch-0 ring whenever a
        // deferred `retire` removed the key between the admission test and the entry lookup, and that
        // ring would then never leave by its teardown — `retire` ignores token 0 — so it would leak
        // until size eviction. (A successor `admit` re-stamps the epoch and raises the capacity, but
        // the entry the retire never names is reason enough to keep an insert out of this cache.)
        // An absent entry therefore means the pseudonym is not admitted (or was just retired), and the
        // batch belongs to the quarantine like any other unadmitted one — whose arm re-checks this
        // lookup after its push, for an `admit` that lands in between.
        let mut outcome = if let Some(admitted) = self.admitted_surbs_per_pseudonym.get(&pseudonym) {
            self.insert_surbs_into_admitted(&pseudonym, admitted, surbs, generation)
        } else {
            self.insert_surbs_into_quarantine(&pseudonym, surbs, generation)
        };
        // The mismatched ones above never entered the buffer either.
        outcome.superseded += dropped;
        outcome
    }

    fn tier_lens(&self, pseudonym: &HoprPseudonym) -> Option<(usize, usize)> {
        self.admitted_surbs_per_pseudonym
            .get(pseudonym)
            .map(|rb| rb.tier_lens())
            .or_else(|| self.quarantine_surbs.get(pseudonym).map(|rb| rb.tier_lens()))
    }

    /// Admits `pseudonym` into the store's admitted class, behind an established Session.
    ///
    /// Called once the Session over the pseudonym is established, and never on a mere packet's say-so,
    /// so the admitted class stays out of any unauthenticated peer's reach. `expected_surbs` is the
    /// Session's announced SURB target; the store adds its own headroom and floors at
    /// `quarantine_rb_capacity` — an unknown target (`0`) is treated as "no announcement" and gets the
    /// floor, not a one-SURB ring.
    ///
    /// Returns the number naming this admission, which the caller threads to
    /// [`SurbStore::retire`]. Every call mints a fresh one and invalidates the previous, so a
    /// retire issued on behalf of a superseded admission matches nothing — that is the guard that
    /// makes the deferred retire safe to schedule.
    ///
    /// Any quarantine ring for the pseudonym is promoted rather than left behind to expire: the SURBs
    /// arrived for this very Session. A ring arrives here only while the pseudonym is unadmitted
    /// (`insert_surbs` routes on admission), so an admitted entry this finds already in place is one a
    /// previous admission left behind — `insert_surbs` never creates one — and the promotion fills it
    /// rather than discarding what it holds.
    ///
    /// The admitted entry is installed *before* the quarantine ring is promoted, not after. That order
    /// is what lets an insert racing this admission re-check after its quarantine push: a push that
    /// lands after the promotion can only do so once the entry is already in place, so the insert's
    /// re-check finds it and folds the batch in. Promoting first would leave a window — promotion done,
    /// entry not yet installed — in which a push and its re-check could both slip through, stranding
    /// the batch in a quarantine ring `find_surb` no longer consults.
    fn admit(&self, pseudonym: &HoprPseudonym, expected_surbs: usize) -> u64 {
        let capacity = self.admitted_ring_capacity(expected_surbs);
        // Minted before anything is written, so a retire racing this admit always carries a number
        // strictly older than the one being installed here.
        let epoch = next_admission_epoch();

        // One atomic compute over the key for both halves of the admission — the ring and its number.
        // Splitting them (install the ring, then stamp the number) would reopen the very window the
        // token exists to close: a deferred retire carrying the *previous* admission's token matches
        // the not-yet-restamped entry and removes it, and the stamp then lands on nothing — the new
        // Session would go on inserting its SURBs into the small un-admitted quarantine with nothing
        // logged anywhere. `and_compute_with` holds the key-level lock across both, the same lock the
        // retire's compare-and-remove runs under, so the two cannot interleave.
        let stamped = self
            .admitted_surbs_per_pseudonym
            .entry_by_ref(pseudonym)
            .and_compute_with(|entry: Option<moka::Entry<HoprPseudonym, AdmittedRing>>| match entry {
                // Re-admitting a pseudonym (a Session reopened on the same one) must not discard what
                // the resident ring already holds, and must not replace the entry wholesale either:
                // `Replaced` trips the admitted cache's listener, which books it as an eviction the
                // ring never actually suffered. Stamping in place changes the number and nothing else,
                // and raising the ceiling in place widens the ring to whatever the successor announced
                // — a no-op when the successor's target is no larger, since the raise is monotone.
                Some(entry) => {
                    entry.value().stamp_epoch(epoch);
                    entry.value().raise_capacity(capacity);
                    moka::ops::compute::Op::Nop
                }
                // No ring to keep: admit an empty one, so standing is knowable before the first SURB
                // arrives, or `insert_surbs` would route the Session's early batches to quarantine.
                None => moka::ops::compute::Op::Put(AdmittedRing::new(SurbRingBuffer::new(capacity), epoch)),
            });

        let resident = match stamped.into_entry() {
            // Both arms above leave an entry behind: `Put` inserted it, `Nop` kept the one it found.
            Some(entry) => entry.value().ring.clone(),
            None => {
                // Unreachable by the same argument; reached only if a concurrent retire removed an
                // entry this compute had already decided to keep, which the key-level lock rules out.
                // Refusing to admit here degrades to the quarantine, which is the safe direction.
                tracing::error!(?pseudonym, "an admitted ring vanished while it was being admitted");
                return epoch;
            }
        };

        // Promoted only now that the entry is in place — see the method docs for why the order matters.
        // The SURBs are folded into whichever ring the compute above left in place, at its admitted
        // ceiling: the quarantine ring is drained, not carried over, so its cap goes with it.
        if self.fold_quarantine_into(pseudonym, &resident).is_some() {
            #[cfg(all(feature = "telemetry", not(test)))]
            METRIC_SURB_STORE_ADMISSIONS.increment_by(&[SurbAdmissionEvent::Promoted.into()], 1);
        }

        #[cfg(all(feature = "telemetry", not(test)))]
        METRIC_SURB_STORE_ADMISSIONS.increment_by(&[SurbAdmissionEvent::Admitted.into()], 1);

        epoch
    }

    /// Retires `pseudonym` from the admitted class: its Session is over.
    ///
    /// Only the admitted class is touched — a rolled-back or unestablished Session's preload SURBs
    /// belong to the quarantine, where their short TTI expires them without any teardown bookkeeping.
    /// Idempotent: retiring a pseudonym that holds no admitted ring is a no-op.
    ///
    /// `token` names the admission the teardown is retiring, and the retire is honoured only while it
    /// still matches the pseudonym's current one. The retire runs deferred, past the packet pipeline's
    /// SURB-resolution window, because the closing Session's own return-routed notification still
    /// needs its ring — long enough for a successor Session to have been admitted on the same
    /// client-chosen pseudonym. Dropping the successor's ring there would silently degrade its return
    /// path with nothing logged anywhere, which is exactly what the token exists to prevent: a stale
    /// retire leaves the successor's ring, and its epoch, exactly as they are.
    fn retire(&self, pseudonym: &HoprPseudonym, token: u64) {
        // `token == 0` never matches: it is what a teardown of a never-admitted Session passes
        // through the seam, and no admission mints it.
        if token == 0 {
            return;
        }

        // One atomic compute over the key, so the epoch read and the removal cannot be split by a
        // successor `admit`: done as a `get` then a conditional `invalidate`, an admit landing between
        // the two would leave this retire removing the *successor's* ring. `and_compute_with` holds
        // the key-level lock across both, and `Op::Nop` leaves the entry — the successor's ring and
        // its number — untouched when the numbers disagree.
        let retired = matches!(
            self.admitted_surbs_per_pseudonym
                .entry_by_ref(pseudonym)
                .and_compute_with(|entry: Option<moka::Entry<HoprPseudonym, AdmittedRing>>| match entry {
                    // A matching number names this very ring: `admit` stamps the entry only after the
                    // ring is in place, under the same key lock this compare runs under. Dropping the
                    // entry is the retire.
                    Some(entry) if entry.value().epoch() == token => moka::ops::compute::Op::Remove,
                    // No ring, or a ring whose number has moved on: the pseudonym was re-admitted since
                    // this token was minted, and the live ring is not this retire's to release.
                    _ => moka::ops::compute::Op::Nop,
                }),
            moka::ops::compute::CompResult::Removed(_)
        );

        if retired {
            #[cfg(all(feature = "telemetry", not(test)))]
            METRIC_SURB_STORE_ADMISSIONS.increment_by(&[SurbAdmissionEvent::Retired.into()], 1);
        } else {
            #[cfg(all(feature = "telemetry", not(test)))]
            METRIC_SURB_STORE_ADMISSIONS.increment_by(&[SurbAdmissionEvent::RetiredStale.into()], 1);
        }
    }

    /// Total SURBs held across both classes. Test and observability seam, not a hot path: it walks the
    /// admitted cache and reads the quarantine budget.
    fn surbs_held(&self) -> usize {
        // Read the quarantine budget exactly once: it is an atomic that a concurrent insert or refund
        // can move between two loads, and deriving the admitted half as `held - quarantined` from two
        // separate reads would then underflow. One read makes the two halves consistent by construction.
        let quarantined = self.quarantine_budget.load(std::sync::atomic::Ordering::Relaxed);
        let admitted = self
            .admitted_surbs_per_pseudonym
            .iter()
            .map(|(_, rb)| rb.len())
            .sum::<usize>();

        #[cfg(all(feature = "telemetry", not(test)))]
        {
            METRIC_SURB_STORE_SURBS_HELD.set(&[SurbHeldClass::Admitted.into()], admitted as f64);
            METRIC_SURB_STORE_SURBS_HELD.set(&[SurbHeldClass::Quarantine.into()], quarantined as f64);
        }

        admitted + quarantined
    }

    #[tracing::instrument(skip_all, level = "trace", fields(?sender_id))]
    fn insert_reply_opener(&self, sender_id: HoprSenderId, opener: ReplyOpener) {
        let opener_lifetime = self.cfg.reply_opener_lifetime.max(MINIMUM_OPENER_LIFETIME);
        let max_openers_per_pseudonym = self.cfg.max_openers_per_pseudonym.max(MINIMUM_OPENERS_PER_PSEUDONYM);
        let stats = self.stats.clone();
        self.pseudonym_openers
            .get_with(sender_id.pseudonym(), move || {
                moka::sync::Cache::builder()
                    .time_to_live(opener_lifetime)
                    // Keep the newest openers, not the stalest. Reply openers are written once and
                    // never read before they are used, so under the default TinyLFU policy every
                    // entry ties at frequency zero and incumbents win admission: a full cache then
                    // freezes the oldest openers and drops every newer one. But the counterparty's
                    // SURB ring always hands back the newest SURBs, whose openers are exactly those
                    // dropped — so replies stop decrypting once the cache fills. LRU on this
                    // write-only workload evicts by insertion order, i.e. it sheds the oldest and
                    // keeps the newest, mirroring the SURB ring buffer (and the outer cache).
                    .eviction_policy(moka::policy::EvictionPolicy::lru())
                    .eviction_listener(move |_id, _opener, cause| stats.record(EvictedCache::ReplyOpener, cause))
                    .max_capacity(max_openers_per_pseudonym as u64)
                    .build()
            })
            .insert(sender_id.surb_id(), opener);
    }

    #[tracing::instrument(skip_all, level = "trace")]
    fn invalidate_relayer(&self, relayer: &HoprKeyIdent) {
        if self.invalidated_relayers.write().insert(*relayer) {
            tracing::info!(
                %relayer,
                "invalidating stored SURBs whose return path starts with this relayer"
            );
        }
    }

    #[tracing::instrument(skip_all, level = "trace")]
    fn revalidate_relayer(&self, relayer: &HoprKeyIdent) {
        if self.invalidated_relayers.write().remove(relayer) {
            tracing::info!(%relayer, "relayer is usable again for SURB return paths");
        }
    }

    #[tracing::instrument(skip_all, level = "trace", fields(first_relayer = %relayer))]
    fn set_aside_relayer(&self, relayer: &HoprKeyIdent, answering: &HashSet<HoprKeyIdent>) -> SetAsideOutcome {
        self.set_aside(relayer, answering, Instant::now(), SetAsideStance::Refuse)
    }

    #[tracing::instrument(skip_all, level = "trace", fields(first_relayer = %relayer))]
    fn hold_relayer_aside(&self, relayer: &HoprKeyIdent, answering: &HashSet<HoprKeyIdent>) -> SetAsideOutcome {
        self.set_aside(relayer, answering, Instant::now(), SetAsideStance::Hold)
    }

    fn set_aside_relayers(&self, pseudonym: &HoprPseudonym) -> Vec<SetAsideRelayer> {
        // The marks of the pseudonym's own ring, read under its lock; nothing is written. Admitted first, else
        // quarantine, as `find_surb` picks the ring (its cache lookup touches the entry's recency, as at every pop).
        let ring = match self.admitted_surbs_per_pseudonym.get(pseudonym) {
            Some(admitted) => Some(admitted.ring),
            None => self.quarantine_surbs.get(pseudonym),
        };
        ring.map(|ring| {
            ring.marked_relayers()
                .into_iter()
                .map(|(relayer, since)| SetAsideRelayer { relayer, since })
                .collect()
        })
        .unwrap_or_default()
    }

    #[tracing::instrument(skip_all, level = "trace", fields(first_relayer = %relayer))]
    fn unsilence_relayer(&self, relayer: &HoprKeyIdent) -> Vec<ReturnedSurbs> {
        self.reinstate_relayer(relayer)
    }

    fn clear_stale_marks(&self) -> Vec<ReturnedSurbs> {
        self.sweep_stale_marks(Instant::now())
    }

    #[tracing::instrument(skip_all, level = "trace", fields(?sender_id), ret)]
    fn find_reply_opener(&self, sender_id: &HoprSenderId) -> Option<ReplyOpener> {
        self.pseudonym_openers
            .get(&sender_id.pseudonym())
            .and_then(|cache| cache.get(&sender_id.surb_id()))
    }

    #[tracing::instrument(skip_all, level = "trace", fields(?sender_id))]
    fn remove_reply_opener(&self, sender_id: &HoprSenderId) {
        if let Some(cache) = self.pseudonym_openers.get(&sender_id.pseudonym()) {
            cache.invalidate(&sender_id.surb_id());
        }
    }

    fn current_generation(&self, pseudonym: &HoprPseudonym) -> u8 {
        self.generations
            .get(pseudonym)
            .map(|g| g.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(0)
    }

    #[tracing::instrument(skip_all, level = "trace", fields(%pseudonym), ret)]
    fn bump_generation(&self, pseudonym: &HoprPseudonym) -> u8 {
        // `fetch_add` returns the previous value; the new generation is one past it. A `u8` serial
        // wraps cleanly (255 -> 0) and the replying side compares with RFC-1982 arithmetic.
        self.generations
            .get_with(*pseudonym, || Arc::new(std::sync::atomic::AtomicU8::new(0)))
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1)
    }
}

/// Adds `purged` to the count of `pseudonym`, if it is anything.
fn add_purged(into: &mut HashMap<HoprPseudonym, DiscardedSurbs>, pseudonym: &HoprPseudonym, purged: DiscardedSurbs) {
    if purged.total() > 0 {
        let total = into.entry(*pseudonym).or_default();
        total.shares += purged.shares;
        total.plain += purged.plain;
    }
}

/// Whether `surb`'s return path starts at the relayer `relayer`. A direct path (chain length 1) names the final
/// recipient as its "first relayer", which is not a relayer in this sense, and never counts.
fn is_through(surb: &HoprSurb, relayer: &HoprKeyIdent) -> bool {
    surb.first_relayer == *relayer && surb.additional_data_receiver.proof_of_relay_values().chain_length() != 1
}

/// Whether `surb`'s return path is a relayed one that starts at one of `relayers`: a direct path never does (see
/// [`is_through`]), and a malformed chain length 0, which a pop refuses, does not vouch for a relayer either.
fn is_through_any(surb: &HoprSurb, relayers: &HashSet<HoprKeyIdent>) -> bool {
    relayers.contains(&surb.first_relayer) && surb.additional_data_receiver.proof_of_relay_values().chain_length() > 1
}

/// What [`SurbRingBuffer::set_aside_scan`] found in a ring.
enum RingScan {
    /// No SURB through the relayer; the ring was not touched. `marked`: it has the relayer set aside all the same.
    NoStock { marked: bool },
    /// SURBs through the relayer, and none through a witness: nothing was changed. `marked`: the ring has the relayer
    /// set aside (held or refused) and stays so.
    Uncorroborated { marked: bool },
    /// SURBs through the relayer and through a witness, and a hold pass: the SURBs through the relayer moved to the
    /// held set (counted here, they are not lost), and the ring holds the relayer.
    Held(DiscardedSurbs),
    /// SURBs through the relayer and through a witness, and a refuse pass (or a ring that refused already): the SURBs
    /// through the relayer were dropped, held ones included, and the ring refuses the relayer.
    Purged(DiscardedSurbs),
}

/// What [`SurbRingBuffer::reinstate`] did to a ring.
enum RingReinstate {
    Untouched,
    /// The ring held the relayer: its held SURBs are back in the tiers, and the mark is gone.
    TakenBack {
        since: Instant,
        counts: DiscardedSurbs,
    },
    /// The ring refused the relayer: it names it only from now on.
    Named,
}

/// Represents a single SURB along with its ID popped from the [`SurbRingBuffer`].
#[derive(Debug, Clone)]
pub struct PoppedSurb<S> {
    /// Complete SURB sender ID.
    pub id: HoprSurbId,
    /// The popped SURB.
    pub surb: S,
    /// SURBs left in the two tiers after the pop: an upper bound on what a reply can use, since SURBs a later pop
    /// discards (through a relayer the ring refuses or whose channel is invalidated) count until a pop reaches them.
    /// SURBs kept aside for a held relayer are not counted, as the distress and out-of-SURBs signals are about usable
    /// stock (the capacity counts them).
    pub remaining: usize,
}

/// RFC-1982 serial-number comparison over a `u8` generation: is `a` strictly newer than `b`?
///
/// SURB generations are minted monotonically by the creator and only ever compared across the two
/// adjacent generations that can be in flight at once, so a `u8` serial (window 128) is ample and
/// wraps cleanly: 255 → 0 reads as newer.
fn generation_is_newer(a: u8, b: u8) -> bool {
    a != b && a.wrapping_sub(b) < 128
}

/// Which SSA the PIX share sealed in a SURB belongs to.
///
/// This is what lets [`SurbRingBuffer`] tell share-bearing SURBs from share-less ones on insertion. The
/// SSA index travels in plaintext in the SURB's receiver-only block, which only the node the SURB was
/// sent to can read and no relay ever sees, so classifying on it reveals nothing that node did not
/// already hold. Only *whether* there is a share is used for now; the index itself is returned so that a
/// finer ordering, or a trace line, can name the SSA without another look into the block.
pub trait SurbShareInfo {
    /// The SSA index of the share this SURB carries, or `None` for a share-less SURB.
    fn ssa_index(&self) -> Option<SsaIndex>;

    /// The relayer this SURB's return path starts at, or `None` for a direct path (its "first relayer" is the final
    /// recipient) or a stand-in without one.
    fn through_relayer(&self) -> Option<HoprKeyIdent> {
        None
    }
}

impl SurbShareInfo for HoprSurb {
    fn through_relayer(&self) -> Option<HoprKeyIdent> {
        (self.additional_data_receiver.proof_of_relay_values().chain_length() != 1).then_some(self.first_relayer)
    }

    fn ssa_index(&self) -> Option<SsaIndex> {
        let share = self.additional_data_receiver.encrypted_partial_ssa_share();
        // The very test the packet builder applies when it decides whether a reply carries this share
        // (`!is_empty()`), so what the store calls share-bearing cannot drift from what the Exit sends.
        if share.is_empty() {
            None
        } else {
            share.indices().map(|(ssa_index, _)| ssa_index)
        }
    }
}

/// Ring buffer of SURBs and their IDs, all belonging to one pseudonym and therefore identified only
/// by [`HoprSurbId`].
///
/// Backed by two [`VecDeque`] tiers that together are never allowed to exceed `capacity`: a push into
/// a full buffer evicts first (see below for which SURB goes). Each tier is first in, first out: a pop
/// consumes the oldest SURB of the tier it draws from, and so does an eviction. See [`SurbPopOrder`]
/// for why that is the only order.
///
/// ## Share-bearing SURBs first
///
/// A PIX share is sealed into a SURB when the Entry mints it, and reaches the Exit's reconstructor only
/// when the Exit *uses* that SURB. The Entry emits shares strictly in SSA-index order and has none left
/// to seal once the committed cycle is exhausted, so every SURB it mints from then on is share-less. The
/// next cycle's shares are minted only after the Exit has requested that cycle, which is to say *behind*
/// every share-less SURB minted in between. While the Entry produces SURBs faster than the Exit spends
/// them — `max_surbs_per_data_packet > 1` bypasses the balancer's gate, so a 512 B write carries about
/// six against the one a reply spends — that share-less backlog grows faster than it drains. In a single
/// FIFO queue the next cycle's shares are then reached late or never, and the supervisor closes the
/// Session on `RecoveryIdle` (hoprnet#8466).
///
/// So the buffer keeps two tiers and always hands out the share-bearing one first. [`SurbShareInfo`]
/// sorts each SURB into `shares` or `plain` as it arrives, and a pop takes from `shares` for as long as
/// it holds anything and from `plain` after that, the oldest SURB of either first. The Entry emits
/// shares in SSA-index order, so FIFO inside `shares` is also lowest-SSA-first.
///
/// Eviction follows the same priority, because a share-less SURB is only a return path while a
/// share-bearing one is a return path *and* a share nothing can replace. A full buffer gives up share-less
/// SURBs first, oldest first. A share-less newcomer is refused rather than evict a share. Only when
/// nothing but shares is held does the oldest share go, as the oldest SURB always used to. A push reports
/// how many SURBs it dropped and, of those, how many were shares, so that the loss that matters can be told
/// from the routine one (see [`SurbInsertOutcome`]).
///
/// What this deliberately does *not* do: order shares across SSAs beyond these two tiers, retire the
/// leftovers of an already-recovered SSA (the supervisor budgets for those, see its
/// `paid_recovery_tail`), or insist that a batch belong to one SSA — a packet's SURBs legitimately
/// straddle a cycle boundary, or the step from carrying shares to carrying none.
///
/// ## Generations: dropping SURBs for a superseded return path
///
/// A return path that dies deep in a multi-hop route is invisible to this replying side — nothing
/// here can tell a stale SURB from a live one. The SURB creator can: it stamps every SURB of a
/// batch with a generation (`SurbReceiverInfo::generation`) and bumps it whenever it changes the
/// return path. This buffer keeps only the highest generation it has seen: the first push carrying a
/// newer generation **clears the buffer wholesale** (both tiers) before inserting, so a return-path
/// change takes effect on the very next reply rather than only once the stale SURBs drain — and stale
/// SURBs are never handed out. A push carrying an older generation (a late/reordered batch) is
/// discarded. Clearing is a per-path-change O(n) sweep, so pops need no per-SURB generation check.
///
/// ## Why the capacity is a ceiling, not a reservation
///
/// The deques grow with occupancy rather than being sized at construction. The distinction matters
/// because the pseudonym a buffer is filed under is chosen by whoever sent the packet: any
/// `HoprPacket::Final` carrying a SURB reaches `insert_surbs`, which mints a buffer for a pseudonym
/// it has never seen, with no Session or handshake behind it.
///
/// A structure that took its whole capacity upfront therefore let an unauthenticated peer reserve
/// `rb_capacity` × `size_of::<(HoprSurbId, S)>()` of address space per pseudonym it invented —
/// ~16.8 MB each at the default capacity, and `max_pseudonyms` of those. Resident memory was never
/// the problem (untouched pages cost nothing), but the reservation is real to anything that
/// accounts address space: strict overcommit, `ulimit -v`, `vm.max_map_count`.
///
/// Growth is geometric and amortised, and a deque never shrinks below its high-water mark, so a
/// pseudonym that genuinely fills up still ends at the same footprint — and stops reallocating
/// there, however long the steady-state overflow runs. It just has to earn it. Each tier keeps its own
/// mark, so a pseudonym that has been filled with share-less SURBs and then with shares holds both:
/// at most twice that footprint, and only after the buffer has been filled twice over.
#[derive(Debug)]
pub struct SurbRingBuffer<S> {
    inner: Arc<parking_lot::Mutex<GenerationalBuffer<S>>>,
    /// Ceiling on the number of retained SURBs across both tiers; one is dropped (a share-less SURB if
    /// there is one) for every SURB that arrives once it is reached.
    ///
    /// An `Arc<AtomicUsize>`, not a plain field, because a re-admission of the same pseudonym must be
    /// able to *raise* the ceiling of the ring already in place — `admit` keeps the resident ring
    /// rather than replacing it, and `push` reaches the ring only through `&self`. The `Arc` is what
    /// makes the raise visible: `admit`'s `and_compute_with` sees a *clone* of the cache value (moka's
    /// `Entry::value` hands back the value it copied), so a raise through that clone would land on a
    /// buffer the cache does not hold — the same reason the admission `epoch` is behind an `Arc`. It
    /// only ever grows ([`raise_capacity`](Self::raise_capacity) is a `fetch_max`), so a later admission
    /// can never narrow a ceiling a live Session is already filling: capacity is monotone, and the ring
    /// a successor inherits is at least as wide as the widest target any admission of the pseudonym has
    /// asked for.
    capacity: Arc<std::sync::atomic::AtomicUsize>,
    /// SURBs a pop discarded that nobody has taken yet ([`SurbStore::take_discarded_surbs`]); shared by every handle
    /// on the ring.
    unbooked_discards: Arc<UnbookedDiscards>,
}

/// [`DiscardedSurbs`], kept as atomics so that adding and taking need no lock.
#[derive(Debug, Default)]
struct UnbookedDiscards {
    shares: std::sync::atomic::AtomicUsize,
    plain: std::sync::atomic::AtomicUsize,
}

/// An admitted ring together with the number naming the admission that installed it.
///
/// The pairing is what a deferred [`SurbStore::retire`] checks: it removes the entry only when its
/// token still equals the number stored here, so a retire that arrives after a successor Session was
/// admitted on the same pseudonym is a no-op rather than a destruction of the successor's ring. The
/// two live in one cache entry so the compare in `retire` and the removal are a single atomic
/// operation over the key — split across two caches, an `admit` could land between the compare and
/// the removal and the retire would destroy the successor's ring.
///
/// `epoch` is behind an `Arc` so it can be re-stamped in place: `admit` of a re-admitted pseudonym
/// must keep the resident ring (it must not discard what it already holds), and replacing the entry
/// wholesale to carry a new number would trip moka's `Replaced` path — which the admitted cache's
/// listener books as an eviction the ring never actually suffered. Storing through the `Arc` changes
/// only the number, and it happens inside [`SurbStore::admit`]'s `and_compute_with`, under the same
/// key-level lock `retire` compares under — so an entry is never observable with one admission's
/// ring and a later admission's number, nor with no number at all.
#[derive(Clone, Debug)]
struct AdmittedRing {
    ring: SurbRingBuffer<HoprSurb>,
    /// The number [`next_admission_epoch`] minted for the admission that installed `ring`, or
    /// re-stamped it on a re-admission. Never zero: zero is the token a teardown of a never-admitted
    /// Session presents, and it must match no entry.
    epoch: Arc<std::sync::atomic::AtomicU64>,
}

impl AdmittedRing {
    fn new(ring: SurbRingBuffer<HoprSurb>, epoch: u64) -> Self {
        Self {
            ring,
            epoch: Arc::new(std::sync::atomic::AtomicU64::new(epoch)),
        }
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn stamp_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::ops::Deref for AdmittedRing {
    type Target = SurbRingBuffer<HoprSurb>;

    fn deref(&self) -> &Self::Target {
        &self.ring
    }
}

/// The mutex-protected state of a [`SurbRingBuffer`]: the SURBs, in their two tiers, and the highest
/// generation seen.
///
/// All of it lives under one lock so that clearing both tiers and advancing the generation on a newer
/// batch is atomic against a concurrent pop, and so that the combined length the capacity bounds is
/// never seen or changed half-way.
#[derive(Debug)]
struct GenerationalBuffer<S> {
    /// SURBs carrying a PIX share, in insertion order. The Entry emits shares in SSA-index order, so
    /// FIFO here is also lowest-SSA-first. Every entry carries its arrival stamp (`next_seq`), ascending in a tier.
    shares: VecDeque<Entry<S>>,
    /// SURBs carrying no share: pure return paths.
    plain: VecDeque<Entry<S>>,
    /// SURBs kept aside for the relayers the ring *holds* (see [`RelayerStance::Hold`]), in the same two tiers and
    /// arrival order. A pop takes them only when both tiers are empty; they count towards the capacity and `len`, and
    /// a newer generation clears them.
    held_shares: VecDeque<Entry<S>>,
    held_plain: VecDeque<Entry<S>>,
    /// The stamp the next SURB to arrive gets.
    next_seq: u64,
    /// Highest generation seen; `None` until the first push.
    generation: Option<u8>,
    /// The relayers set aside in this ring. A generation change does not touch it; it goes with the ring.
    marks: RingMarks,
}

/// A stored SURB with the id it was pushed with and the stamp of its arrival at the ring.
type Entry<S> = (HoprSurbId, S, u64);

impl<S> GenerationalBuffer<S> {
    /// SURBs held across both tiers and the held sets: the quantity the capacity bounds.
    fn len(&self) -> usize {
        self.shares.len() + self.plain.len() + self.held_len()
    }

    /// SURBs in the two tiers: an upper bound on what a pop can hand out before it falls back on the held ones, since
    /// SURBs a later pop discards (through a relayer the ring refuses or whose channel is invalidated) count until a
    /// pop reaches them. This is what `remaining` reports; `len()` stays the capacity measure.
    fn usable_len(&self) -> usize {
        self.shares.len() + self.plain.len()
    }

    /// SURBs kept aside for relayers the ring holds.
    fn held_len(&self) -> usize {
        self.held_shares.len() + self.held_plain.len()
    }

    /// Drops every SURB, of both tiers and of the held sets.
    fn clear(&mut self) {
        self.shares.clear();
        self.plain.clear();
        self.held_shares.clear();
        self.held_plain.clear();
    }

    /// The stamp of the next arrival.
    fn stamp(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    /// The queue a pop takes from: share-bearing SURBs while there are any, then share-less ones, and the held ones
    /// only when both tiers are empty (shares before plain). The one place that priority is decided, so peeking and
    /// popping cannot disagree.
    fn next_tier(&self) -> &VecDeque<Entry<S>> {
        if !self.shares.is_empty() {
            &self.shares
        } else if !self.plain.is_empty() {
            &self.plain
        } else if !self.held_shares.is_empty() {
            &self.held_shares
        } else {
            &self.held_plain
        }
    }

    /// As [`next_tier`](Self::next_tier), for removing from it.
    fn next_tier_mut(&mut self) -> &mut VecDeque<Entry<S>> {
        if !self.shares.is_empty() {
            &mut self.shares
        } else if !self.plain.is_empty() {
            &mut self.plain
        } else if !self.held_shares.is_empty() {
            &mut self.held_shares
        } else {
            &mut self.held_plain
        }
    }

    /// The SURB the next pop would take: the oldest of the next tier. Peeking and popping both go
    /// through [`next_tier`](Self::next_tier), so they stay in step.
    fn peek_next(&self) -> Option<&Entry<S>> {
        self.next_tier().front()
    }

    /// Removes and returns the oldest SURB of the next tier.
    fn pop_next(&mut self) -> Option<(HoprSurbId, S)> {
        self.next_tier_mut().pop_front().map(|(id, surb, _)| (id, surb))
    }

    /// Makes room in a full buffer for one more SURB by evicting the oldest share-less one.
    ///
    /// Failing that, the oldest share-bearing one goes if the newcomer carries a share too. A share-less
    /// newcomer is turned away instead — a return path is not worth a share nothing can replace — and
    /// [`MadeRoom::Refused`] says so: there is no room for it, and the caller must not insert it.
    ///
    /// Within a class the oldest *held* SURB goes before the oldest one in the tiers, as it is spent last.
    ///
    /// What happened is returned rather than just whether there is room, because the cost differs: a
    /// share-less SURB is only a lost return path, a share-bearing one is a share nothing can replace.
    fn make_room_for(&mut self, newcomer_carries_share: bool) -> MadeRoom {
        if self.held_plain.pop_front().is_some() || self.plain.pop_front().is_some() {
            MadeRoom::EvictedPlain
        } else if newcomer_carries_share
            && (self.held_shares.pop_front().is_some() || self.shares.pop_front().is_some())
        {
            MadeRoom::EvictedShare
        } else {
            MadeRoom::Refused
        }
    }
}

/// Merges two queues that are ascending in their stamps into one.
fn merge_by_arrival<S>(queue: &mut VecDeque<Entry<S>>, returned: Vec<Entry<S>>) {
    if returned.is_empty() {
        return;
    }
    let mut merged = VecDeque::with_capacity(queue.len() + returned.len());
    let mut returned = returned.into_iter().peekable();
    for entry in queue.drain(..) {
        while let Some(back) = returned.next_if(|back| back.2 < entry.2) {
            merged.push_back(back);
        }
        merged.push_back(entry);
    }
    merged.extend(returned);
    *queue = merged;
}

/// Splits `queue` into what `through` holds for and the rest, each in its order.
fn extract_where<S>(queue: &mut VecDeque<Entry<S>>, through: impl Fn(&S) -> bool) -> Vec<Entry<S>> {
    // Nothing to take: the queue is left as it is, not rebuilt.
    if !queue.iter().any(|entry| through(&entry.1)) {
        return Vec::new();
    }
    let mut taken = Vec::new();
    let mut kept = VecDeque::with_capacity(queue.len());
    for entry in queue.drain(..) {
        if through(&entry.1) {
            taken.push(entry);
        } else {
            kept.push_back(entry);
        }
    }
    *queue = kept;
    taken
}

/// What [`GenerationalBuffer::make_room_for`] did to a full buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MadeRoom {
    /// The oldest share-less SURB was evicted; the newcomer may be inserted.
    EvictedPlain,
    /// The oldest share-bearing SURB was evicted, and its PIX share with it; the newcomer, which carries
    /// a share too, may be inserted.
    EvictedShare,
    /// Nothing was evicted: the buffer holds nothing but shares and the newcomer carries none. There is
    /// no room for it, and it must not be inserted.
    Refused,
}

impl<S> SurbRingBuffer<S> {
    /// Creates a buffer holding at most `capacity` (min 1, so a push is never a no-op) SURBs, popped
    /// oldest first within each tier.
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(parking_lot::Mutex::new(GenerationalBuffer {
                shares: VecDeque::new(),
                plain: VecDeque::new(),
                held_shares: VecDeque::new(),
                held_plain: VecDeque::new(),
                next_seq: 0,
                generation: None,
                marks: RingMarks::default(),
            })),
            // A zero capacity would make the eviction below pop from an empty buffer and then push
            // past the bound. Callers already clamp to `MIN_SURB_RB_CAPACITY`; this is belt-and-braces.
            capacity: Arc::new(std::sync::atomic::AtomicUsize::new(capacity.max(1))),
            unbooked_discards: Default::default(),
        }
    }

    /// The ceiling on how many SURBs this buffer retains.
    pub fn capacity(&self) -> usize {
        self.capacity.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Raises this buffer's ceiling to at least `to` retained SURBs, never lowering it.
    ///
    /// Two callers raise a ceiling, and both are about a target the ring was not sized for:
    ///
    /// * [`SurbStore::admit`], when a pseudonym is re-admitted. It keeps the resident ring rather than replacing it (a
    ///   `Put` of a fresh ring would trip the admitted cache's `Replaced` listener and be booked as an eviction the
    ///   ring never suffered), but the successor Session may have announced a larger SURB target than its predecessor.
    /// * [`MemorySurbStore::raise_admitted_capacity`], when a live peer raises its announced target mid-Session and
    ///   says so in a keep-alive.
    ///
    /// Without this the resident ring would keep the smaller ceiling for the Session's whole
    /// lifetime, and once its balancer filled past it, `push` would evict — losing PIX shares
    /// permanently, with nothing but an `evicted` count to show for it.
    ///
    /// The raise is monotone on purpose. Narrowing on a re-admission would strand SURBs a live Session
    /// may already have inserted and would make the ceiling depend on admission order; `fetch_max`
    /// makes the effective ceiling the largest target any admission of the pseudonym has requested.
    /// A concurrent `push` racing the raise simply reads whichever ceiling it sees: growing it can only
    /// turn a would-be eviction into a clean insert.
    fn raise_capacity(&self, to: usize) {
        self.capacity.fetch_max(to.max(1), std::sync::atomic::Ordering::Relaxed);
    }
}

/// A second handle on the same buffer, for the moka caches that require `Clone` on their values.
///
/// Deliberately not a derived `Clone` and not a deep copy: it shares the inner lock and the capacity
/// `Arc`, so a cloned handle and its original see the same SURBs and the same bound. Moving SURBs into
/// a ring with a different ceiling is a [`take_all`](SurbRingBuffer::take_all) and a push.
impl<S> Clone for SurbRingBuffer<S> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            capacity: Arc::clone(&self.capacity),
            unbooked_discards: Arc::clone(&self.unbooked_discards),
        }
    }
}

impl<S> SurbRingBuffer<S> {
    /// Removes every SURB held and returns them with the generation they were pushed at.
    ///
    /// Used to move a ring between the store's two classes: the caller pushes the returned batch into
    /// the destination ring, whose own generation logic then decides how the two merge (append, supersede
    /// or discard). The returned order is pop order — share-bearing SURBs first, each tier oldest
    /// first (not arrival order). The SURBs held aside come last; the ring they are pushed into holds them again if it
    /// holds the relayer too (the marks are merged first), else they join its tiers.
    fn take_all(&self) -> (Option<u8>, Vec<(HoprSurbId, S)>) {
        let mut inner = self.inner.lock();
        let generation = inner.generation;
        let shares = std::mem::take(&mut inner.shares);
        let plain = std::mem::take(&mut inner.plain);
        let held_shares = std::mem::take(&mut inner.held_shares);
        let held_plain = std::mem::take(&mut inner.held_plain);
        (
            generation,
            shares
                .into_iter()
                .chain(plain)
                .chain(held_shares)
                .chain(held_plain)
                .map(|(id, surb, _)| (id, surb))
                .collect(),
        )
    }

    /// Pushes all SURBs of one batch, stamped with `generation`, evicting past capacity.
    ///
    /// A batch is minted at a single generation by the creator (one packet's worth of SURBs), so a
    /// single `generation` covers the whole `surbs` iterator. Relative to the highest generation
    /// seen so far:
    /// - **newer** → both tiers are cleared before inserting, so SURBs for the superseded return path are dropped at
    ///   once rather than lingering until they drain;
    /// - **equal** → the batch is appended (an ordinary refill);
    /// - **older** → the batch is discarded as a late/reordered leftover.
    ///
    /// Each SURB is sorted into the share-bearing or the share-less tier by [`SurbShareInfo`]. Once at
    /// capacity, every one that arrives costs the buffer one SURB, share-less before share-bearing:
    /// - if a share-less SURB is held, the oldest of them is evicted;
    /// - else, a share-less newcomer is refused: it is only a return path, and a share-bearing SURB is that plus a
    ///   share nothing can replace;
    /// - else, only shares are held and the newcomer carries one too, so the oldest share-bearing SURB is evicted.
    ///
    /// A newcomer through a relayer the ring refuses is turned away at capacity too, rather than evicting a SURB the
    /// ring can use; below capacity it enters and is discarded at its pop.
    ///
    /// A refused newcomer counts as `evicted` all the same: it is a SURB the buffer had no room for. Under
    /// PIX an evicted share-bearing SURB is a lost SSA share, not merely a lost SURB — see
    /// [`SurbStoreConfig::rb_capacity`] — so those are counted on their own, as `evicted_shares`: the
    /// exact number of shares the push lost to overflow, a subset of `evicted`.
    ///
    /// Returns what the push did; the eviction count is what lets a caller notice the overflow at
    /// all, since dropping a SURB is otherwise indistinguishable from a clean insert.
    /// It counts *capacity* overflow only: SURBs dropped because a newer generation superseded them
    /// were already unusable, and reporting them as pressure would ask the creator to slow down
    /// because it re-planned its own return path. They are reported separately, as
    /// [`superseded`](SurbInsertOutcome::superseded): the whole of what a newer generation cleared, or
    /// the whole of an older-generation batch that was refused. The caller that tracks what the buffer
    /// holds adds the two, so that `retained` and its own count of what was received agree.
    ///
    /// Also returns how many share-carrying SURBs the generation rule took out of play: the shares a newer
    /// generation cleared, or those of an older-generation batch it refused.
    ///
    /// And, by class, what a full ring turned away for a relayer it refuses: part of `evicted`, booked as a set-aside
    /// loss.
    fn push_counting<I: IntoIterator<Item = (HoprSurbId, S)>>(
        &self,
        surbs: I,
        generation: u8,
    ) -> (SurbInsertOutcome, usize, DiscardedSurbs)
    where
        S: SurbShareInfo,
    {
        let mut inner = self.inner.lock();
        let mut superseded = 0;
        let mut replaced_shares = 0;

        match inner.generation {
            Some(current) if generation == current => {} // ordinary refill: append below
            Some(current) if generation_is_newer(generation, current) => {
                // Return path changed: everything held is for the superseded path. Drop it wholesale
                // so the newer batch is all that remains and the next reply uses the live path.
                superseded = inner.len();
                replaced_shares = inner.shares.len() + inner.held_shares.len();
                inner.clear();
                inner.generation = Some(generation);
            }
            Some(_) => {
                // Older than what we already hold: a late or reordered batch for a path the creator
                // has already moved on from. Discard it rather than reintroduce stale SURBs.
                let (refused, shares) = surbs.into_iter().fold((0, 0), |(all, shares), (_, surb)| {
                    (all + 1, shares + surb.ssa_index().is_some() as usize)
                });
                let outcome = SurbInsertOutcome {
                    retained: inner.len(),
                    evicted: 0,
                    evicted_shares: 0,
                    superseded: refused,
                };
                return (outcome, shares, DiscardedSurbs::default());
            }
            None => inner.generation = Some(generation),
        }

        // Read the ceiling once per push: a concurrent re-admission can only raise it, and taking one
        // snapshot keeps every element of this batch judged against the same bound.
        let capacity = self.capacity.load(std::sync::atomic::Ordering::Relaxed);

        let mut evicted = 0;
        let mut evicted_shares = 0;
        let mut turned_away = DiscardedSurbs::default();
        for (id, surb) in surbs {
            let carries_share = surb.ssa_index().is_some();

            // Make room before inserting, so the length never exceeds the ceiling and the backing
            // allocations stop growing once their high-water marks are reached. Either a resident makes
            // way or the newcomer is turned away; both are one SURB dropped for want of room.
            if inner.len() >= capacity {
                evicted += 1;
                // A SURB the ring refuses is turned away rather than evict one it can use.
                if !inner.marks.is_empty()
                    && surb
                        .through_relayer()
                        .is_some_and(|relayer| inner.marks.refuses(&relayer))
                {
                    if carries_share {
                        evicted_shares += 1;
                        turned_away.shares += 1;
                    } else {
                        turned_away.plain += 1;
                    }
                    continue;
                }
                match inner.make_room_for(carries_share) {
                    MadeRoom::EvictedPlain => {}
                    MadeRoom::EvictedShare => evicted_shares += 1,
                    MadeRoom::Refused => continue,
                }
            }

            let seq = inner.stamp();
            // Through a relayer the ring holds: kept aside, not in the tiers.
            let held = !inner.marks.is_empty()
                && surb
                    .through_relayer()
                    .is_some_and(|relayer| inner.marks.holds(&relayer));
            let tier = match (held, carries_share) {
                (false, true) => &mut inner.shares,
                (false, false) => &mut inner.plain,
                (true, true) => &mut inner.held_shares,
                (true, false) => &mut inner.held_plain,
            };
            tier.push_back((id, surb, seq));
        }
        let outcome = SurbInsertOutcome {
            retained: inner.len(),
            evicted,
            evicted_shares,
            superseded,
        };
        (outcome, replaced_shares, turned_away)
    }

    /// [`push_counting`](Self::push_counting) without the share count, for tests.
    #[cfg(test)]
    pub fn push<I: IntoIterator<Item = (HoprSurbId, S)>>(&self, surbs: I, generation: u8) -> SurbInsertOutcome
    where
        S: SurbShareInfo,
    {
        self.push_counting(surbs, generation).0
    }

    /// Pops the next valid SURB as [`pop_next_valid_counting`](Self::pop_next_valid_counting) does, without the count.
    #[cfg(test)]
    pub fn pop_next_valid<F>(&self, is_valid: F) -> Option<PoppedSurb<S>>
    where
        F: Fn(&HoprSurbId, &S) -> bool,
        S: SurbShareInfo,
    {
        self.pop_next_valid_counting(|id, surb, _| is_valid(id, surb)).0
    }

    /// Pops the next SURB that `is_valid` accepts: a share-bearing one while any is held, the oldest of
    /// each tier first.
    ///
    /// **Destructive:** rejected entries are discarded, not skipped, so an unusable SURB neither is
    /// handed out nor blocks those behind it. Pass only a validity test — a selective predicate
    /// (say, a routing preference) would drain the buffer. `None` once it is exhausted without a
    /// match.
    ///
    /// Returns what was discarded as well, whether or not a SURB was found: a pop that discards every SURB leaves no
    /// [`PoppedSurb`] to carry the news.
    ///
    /// `is_valid` runs *outside* the lock: it is caller-supplied and may take locks of its own, so
    /// calling it inside the critical section would invite lock-order inversion. Its third argument is whether the ring
    /// refuses the SURB's relayer ([`SurbShareInfo::through_relayer`]), read under the pop's own lock.
    pub fn pop_next_valid_counting<F>(&self, is_valid: F) -> (Option<PoppedSurb<S>>, DiscardedSurbs)
    where
        F: Fn(&HoprSurbId, &S, bool) -> bool,
        S: SurbShareInfo,
    {
        let mut discarded = DiscardedSurbs::default();
        loop {
            let popped = {
                let mut inner = self.inner.lock();
                inner.pop_next().map(|(id, surb)| {
                    let refused = !inner.marks.is_empty()
                        && surb
                            .through_relayer()
                            .is_some_and(|relayer| inner.marks.refuses(&relayer));
                    (id, surb, inner.usable_len(), refused)
                })
            };
            let Some((id, surb, remaining, refused)) = popped else {
                return (None, discarded);
            };

            if is_valid(&id, &surb, refused) {
                return (Some(PoppedSurb { id, surb, remaining }), discarded);
            }
            if surb.ssa_index().is_some() {
                discarded.shares += 1;
            } else {
                discarded.plain += 1;
            }
        }
    }

    /// Removes every SURB `purge` accepts, from both tiers, counts what went, and marks the ring for `relayer`.
    #[cfg(test)]
    fn force_silence<F>(&self, relayer: &HoprKeyIdent, purge: F) -> DiscardedSurbs
    where
        F: Fn(&S) -> bool,
    {
        let mut inner = self.inner.lock();
        let before = (inner.shares.len(), inner.plain.len());
        inner.shares.retain(|(_, surb, _)| !purge(surb));
        inner.plain.retain(|(_, surb, _)| !purge(surb));
        inner.marks.refuse(*relayer, Instant::now());
        DiscardedSurbs {
            shares: before.0 - inner.shares.len(),
            plain: before.1 - inner.plain.len(),
        }
    }

    /// The ring's side of [`SurbStore::set_aside_relayer`] and [`SurbStore::hold_relayer_aside`] (`stance`), under one
    /// acquisition of its lock.
    ///
    /// Not corroborated (`target` holds for some SURB, `witness` for none): nothing changes, a mark stays. With no
    /// `target` SURB the ring is left alone. Corroborated (both hold for some SURB):
    /// * refuse: the `target` SURBs are removed, from the tiers and from the held set, and counted; the ring is marked
    ///   `Refuse`, keeping the instant of a hold it replaces;
    /// * hold: those in the tiers move to the held set, in their order, and the ring is marked `Hold { since: now }`
    ///   unless it holds or refuses the relayer already (a refusing ring is treated as by a refuse pass).
    ///
    /// Exactly-once against a concurrent pop, which takes the SURB out under the same lock. Both predicates run under
    /// the lock and must not take any.
    fn set_aside_scan<T, W>(
        &self,
        relayer: &HoprKeyIdent,
        now: Instant,
        stance: SetAsideStance,
        target: T,
        witness: W,
    ) -> RingScan
    where
        T: Fn(&S) -> bool,
        W: Fn(&S) -> bool,
    {
        let mut inner = self.inner.lock();
        let (mut has_target, mut has_witness) = (false, false);
        for (_, surb, _) in inner
            .shares
            .iter()
            .chain(inner.plain.iter())
            .chain(inner.held_shares.iter())
            .chain(inner.held_plain.iter())
        {
            has_target |= target(surb);
            has_witness = has_witness || witness(surb);
            if has_target && has_witness {
                break;
            }
        }
        let current = inner.marks.get(relayer);
        let set_aside = current.is_some_and(|stance| stance.is_set_aside());
        match (has_target, has_witness) {
            (false, _) => RingScan::NoStock { marked: set_aside },
            (true, false) => RingScan::Uncorroborated { marked: set_aside },
            (true, true) => {
                let refuse = stance == SetAsideStance::Refuse || matches!(current, Some(RelayerStance::Refuse { .. }));
                let inner = &mut *inner;
                if refuse {
                    let before = (
                        inner.shares.len() + inner.held_shares.len(),
                        inner.plain.len() + inner.held_plain.len(),
                    );
                    inner.shares.retain(|(_, surb, _)| !target(surb));
                    inner.plain.retain(|(_, surb, _)| !target(surb));
                    inner.held_shares.retain(|(_, surb, _)| !target(surb));
                    inner.held_plain.retain(|(_, surb, _)| !target(surb));
                    inner.marks.refuse(*relayer, now);
                    RingScan::Purged(DiscardedSurbs {
                        shares: before.0 - inner.shares.len() - inner.held_shares.len(),
                        plain: before.1 - inner.plain.len() - inner.held_plain.len(),
                    })
                } else {
                    let shares = extract_where(&mut inner.shares, &target);
                    let plain = extract_where(&mut inner.plain, &target);
                    let moved = DiscardedSurbs {
                        shares: shares.len(),
                        plain: plain.len(),
                    };
                    merge_by_arrival(&mut inner.held_shares, shares);
                    merge_by_arrival(&mut inner.held_plain, plain);
                    inner.marks.hold(*relayer, now);
                    RingScan::Held(moved)
                }
            }
        }
    }

    /// Takes the held SURBs `through` holds for back into the tiers, at the places their arrival gives them, and counts
    /// them. Under the caller's lock.
    ///
    /// The order is shaped by two things: a promotion (`take_all`, then pushes) re-stamps what it moves (a quarantine
    /// ring's held SURBs after its tier SURBs), and overflow during a hold evicts the held SURB of a class first. Every
    /// returned SURB older than what is left at the head comes up first, a run as long as what the tiers spent during
    /// the hold.
    fn take_back_locked(inner: &mut GenerationalBuffer<S>, through: impl Fn(&S) -> bool) -> DiscardedSurbs {
        let shares = extract_where(&mut inner.held_shares, &through);
        let plain = extract_where(&mut inner.held_plain, &through);
        let counts = DiscardedSurbs {
            shares: shares.len(),
            plain: plain.len(),
        };
        merge_by_arrival(&mut inner.shares, shares);
        merge_by_arrival(&mut inner.plain, plain);
        counts
    }

    /// The ring's side of [`SurbStore::unsilence_relayer`]: a ring that held the relayer takes its held SURBs back and
    /// loses the mark; one that refused it keeps naming it, as `Named`; otherwise nothing changes.
    fn reinstate<T>(&self, relayer: &HoprKeyIdent, through: T) -> RingReinstate
    where
        T: Fn(&S) -> bool,
    {
        let mut inner = self.inner.lock();
        match inner.marks.get(relayer) {
            Some(RelayerStance::Hold { since }) => {
                let counts = Self::take_back_locked(&mut inner, through);
                inner.marks.remove(relayer);
                RingReinstate::TakenBack { since, counts }
            }
            Some(RelayerStance::Refuse { since }) => {
                inner.marks.name(*relayer, since);
                RingReinstate::Named
            }
            Some(RelayerStance::Named { .. }) | None => RingReinstate::Untouched,
        }
    }

    /// The ring's side of the sweep of stale marks: a hold of a relayer `is_set_aside` does not know goes (its SURBs
    /// return to the tiers), a refusal of one becomes a naming-only stance, and a naming-only stance older than
    /// [`NAMED_FOR`] at `now` is forgotten. Returns what went back, per relayer and with the instant of its mark.
    fn sweep_marks(
        &self,
        now: Instant,
        is_set_aside: impl Fn(&HoprKeyIdent) -> bool,
        through: impl Fn(&S, &HoprKeyIdent) -> bool,
    ) -> Vec<(HoprKeyIdent, Instant, DiscardedSurbs)> {
        let mut inner = self.inner.lock();
        if inner.marks.is_empty() {
            return Vec::new();
        }
        let mut returned = Vec::new();
        let stale: Vec<(HoprKeyIdent, RelayerStance)> = inner
            .marks
            .stances
            .iter()
            .filter(|(relayer, stance)| match stance {
                RelayerStance::Named { since } => now.saturating_duration_since(*since) > NAMED_FOR,
                _ => !is_set_aside(relayer),
            })
            .map(|(relayer, stance)| (*relayer, *stance))
            .collect();
        for (relayer, stance) in stale {
            match stance {
                RelayerStance::Hold { since } => {
                    let counts = Self::take_back_locked(&mut inner, |surb| through(surb, &relayer));
                    returned.push((relayer, since, counts));
                    inner.marks.remove(&relayer);
                }
                // The ring purged the relayer: it keeps naming it to the end of its window, or the Entry would read an
                // early end.
                RelayerStance::Refuse { since } => inner.marks.name(relayer, since),
                RelayerStance::Named { .. } => {
                    inner.marks.remove(&relayer);
                }
            }
        }
        returned
    }

    /// The relayers the ring is marked for, with the instant of each mark, oldest first.
    fn marked_relayers(&self) -> Vec<(HoprKeyIdent, Instant)> {
        self.inner.lock().marks.marked()
    }

    /// The ring's marks.
    fn marks(&self) -> RingMarks {
        self.inner.lock().marks.clone()
    }

    /// Adds the marks of `marks` for which `keep` holds to the ring's own (the ring they came from is promoted into
    /// this one). For every relayer the ring then holds, its own tier SURBs through it move to the held set under
    /// the same lock, as a hold pass does (nothing is booked), so that none of them is spent while the tiers hold
    /// anything (the Hold mark says they are spent last).
    fn merge_marks(
        &self,
        marks: &RingMarks,
        map: impl Fn(&HoprKeyIdent, &RelayerStance) -> Option<RelayerStance>,
        through: impl Fn(&S, &HoprKeyIdent) -> bool,
    ) {
        if marks.is_empty() {
            return;
        }
        let mut inner = self.inner.lock();
        inner.marks.union(marks, map);
        let holding: Vec<HoprKeyIdent> = inner
            .marks
            .stances
            .iter()
            .filter(|(_, stance)| matches!(stance, RelayerStance::Hold { .. }))
            .map(|(relayer, _)| *relayer)
            .collect();
        for relayer in holding {
            let shares = extract_where(&mut inner.shares, |surb| through(surb, &relayer));
            let plain = extract_where(&mut inner.plain, |surb| through(surb, &relayer));
            merge_by_arrival(&mut inner.held_shares, shares);
            merge_by_arrival(&mut inner.held_plain, plain);
        }
    }

    /// Adds `discarded` to the untaken tally.
    fn add_unbooked_discards(&self, discarded: DiscardedSurbs) {
        // `AcqRel`: the taker must see what the mover published.
        use std::sync::atomic::Ordering::AcqRel;
        self.unbooked_discards.shares.fetch_add(discarded.shares, AcqRel);
        self.unbooked_discards.plain.fetch_add(discarded.plain, AcqRel);
    }

    /// Takes the untaken tally, leaving zero: each is handed out once.
    fn take_unbooked_discards(&self) -> DiscardedSurbs {
        use std::sync::atomic::Ordering::AcqRel;
        DiscardedSurbs {
            shares: self.unbooked_discards.shares.swap(0, AcqRel),
            plain: self.unbooked_discards.plain.swap(0, AcqRel),
        }
    }

    /// Number of SURBs held, in both tiers and the held sets: what the capacity bounds.
    fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// Number of SURBs in each tier, as `(share-bearing, share-less)`, read under one lock.
    fn tier_lens(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.shares.len(), inner.plain.len())
    }

    /// Number of SURBs kept aside for the relayers the ring holds, as `(share-bearing, share-less)`: part of
    /// [`len`](Self::len), not of [`tier_lens`](Self::tier_lens).
    fn held_lens(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.held_shares.len(), inner.held_plain.len())
    }

    /// Pops the next SURB (the one [`pop_next_valid_counting`](Self::pop_next_valid_counting) would take first) only if
    /// it has the given ID and `is_valid` accepts it, as there. A matching SURB that fails the
    /// test is discarded and counted, and nothing is returned.
    pub fn pop_one_if_has_id_counting<F>(&self, id: &HoprSurbId, is_valid: F) -> (Option<PoppedSurb<S>>, DiscardedSurbs)
    where
        F: Fn(&HoprSurbId, &S, bool) -> bool,
        S: SurbShareInfo,
    {
        let popped = {
            let mut inner = self.inner.lock();
            if inner.peek_next().is_some_and(|(surb_id, ..)| surb_id == id) {
                inner.pop_next().map(|(id, surb)| {
                    let refused = !inner.marks.is_empty()
                        && surb
                            .through_relayer()
                            .is_some_and(|relayer| inner.marks.refuses(&relayer));
                    (id, surb, inner.usable_len(), refused)
                })
            } else {
                None
            }
        };
        let Some((id, surb, remaining, refused)) = popped else {
            return (None, DiscardedSurbs::default());
        };
        if is_valid(&id, &surb, refused) {
            return (Some(PoppedSurb { id, surb, remaining }), DiscardedSurbs::default());
        }
        let mut discarded = DiscardedSurbs::default();
        if surb.ssa_index().is_some() {
            discarded.shares += 1;
        } else {
            discarded.plain += 1;
        }
        (None, discarded)
    }

    /// Pops the next SURB as [`pop_one_if_has_id_counting`](Self::pop_one_if_has_id_counting) does, accepting any.
    #[cfg(test)]
    pub fn pop_one_if_has_id(&self, id: &HoprSurbId) -> Option<PoppedSurb<S>>
    where
        S: SurbShareInfo,
    {
        self.pop_one_if_has_id_counting(id, |_, _, _| true).0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use anyhow::Context;
    use hopr_api::types::{
        crypto::{crypto_traits::Randomizable, prelude::SecretKey16},
        primitive::prelude::BytesRepresentable,
    };
    use hopr_crypto_packet::sphinx::prelude::SphinxHeaderSpec;
    use rstest::rstest;

    use super::*;

    impl<S: SurbShareInfo> SurbRingBuffer<S> {
        /// Pops the next SURB regardless of validity — the buffer-ordering tests below are about
        /// which end is consumed, not about which SURBs are usable.
        fn pop_any(&self) -> Option<PoppedSurb<S>> {
            self.pop_next_valid(|_, _| true)
        }

        /// Snapshot of the highest generation the buffer has seen (test-only accessor).
        fn generation(&self) -> Option<u8> {
            self.inner.lock().generation
        }

        /// Slots allocated across both tiers (test-only accessor).
        fn allocated(&self) -> usize {
            let inner = self.inner.lock();
            inner.shares.capacity() + inner.plain.capacity()
        }
    }

    /// The ordering and accounting tests below push bare integers where only the buffer mechanics
    /// matter; they stand in for SURBs that carry no PIX share.
    impl SurbShareInfo for i32 {
        fn ssa_index(&self) -> Option<SsaIndex> {
            None
        }
    }

    impl SurbShareInfo for u64 {
        fn ssa_index(&self) -> Option<SsaIndex> {
            None
        }
    }

    /// Builds a SURB with the given first relayer, PoR chain length, and batch generation.
    ///
    /// Only those fields are read by the store, so the SURB is assembled straight from its wire
    /// layout — `first_relayer | alpha | header | sender_key | additional_data_receiver` — whose
    /// parser performs no cryptographic validation. That avoids a full Sphinx key exchange per
    /// fixture and keeps the fields exactly controllable.
    fn surb_gen(first_relayer: HoprKeyIdent, chain_length: u8, generation: u8) -> anyhow::Result<HoprSurb> {
        let mut bytes = vec![0u8; HoprSurb::SIZE];

        let key_id_size = HoprSphinxHeaderSpec::KEY_ID_SIZE.get();
        bytes[..key_id_size].copy_from_slice(first_relayer.as_ref());

        // The chain length is the leading byte of the receiver's proof-of-relay values, which lead
        // the trailing `additional_data_receiver` block; the generation is that block's last byte.
        bytes[HoprSurb::SIZE - HoprSphinxHeaderSpec::SURB_RECEIVER_DATA_SIZE] = chain_length;
        bytes[HoprSurb::SIZE - 1] = generation;

        let surb = HoprSurb::try_from(bytes.as_slice())?;

        // Guard the hand-rolled layout: a wrong offset would silently yield the wrong field and make
        // the assertions below pass for the wrong reason.
        assert_eq!(first_relayer, surb.first_relayer, "fixture: wrong first relayer");
        assert_eq!(
            chain_length,
            surb.additional_data_receiver.proof_of_relay_values().chain_length(),
            "fixture: wrong chain length"
        );
        assert_eq!(
            generation,
            surb.additional_data_receiver.generation(),
            "fixture: wrong generation"
        );

        Ok(surb)
    }

    /// A generation-0 SURB, for tests that do not exercise generations.
    fn surb_via(first_relayer: HoprKeyIdent, chain_length: u8) -> anyhow::Result<HoprSurb> {
        surb_gen(first_relayer, chain_length, 0)
    }

    /// A return path with one intermediate relayer: `me -> relayer -> recipient`.
    const TWO_HOP: u8 = 2;
    /// A return path straight to the recipient, which needs no payment channel.
    const DIRECT: u8 = 1;

    /// A two-hop, generation-0 SURB that carries the PIX share of SSA `ssa_index`, which must be non-zero
    /// (a zero index is what marks a share-less SURB).
    ///
    /// The share block sits directly before the trailing generation byte of the receiver-only data, laid
    /// out `ssa_index: u32 BE | poly_index: u16 BE | scalar`. The store reads only the SSA index, so that is
    /// the only part written; the polynomial index and the scalar stay zero. Like [`surb_gen`], the SURB is
    /// built from its wire layout, whose parser performs no cryptographic validation.
    fn surb_share(first_relayer: HoprKeyIdent, ssa_index: u32) -> anyhow::Result<HoprSurb> {
        let ssa = SsaIndex::new(ssa_index).context("fixture: the SSA index must be non-zero")?;

        let mut bytes = surb_via(first_relayer, TWO_HOP)?.into_boxed().into_vec();
        let share_at = HoprSurb::SIZE - 1 - HoprEncryptedPartialSsaShare::SIZE;
        bytes[share_at..share_at + size_of::<SsaIndex>()].copy_from_slice(&ssa.get().to_be_bytes());

        let surb = HoprSurb::try_from(bytes.as_slice())?;

        // Guard the hand-rolled layout, as `surb_gen` does: a wrong offset would silently yield a
        // share-less SURB, or the wrong SSA, and make the tests below pass for the wrong reason.
        let share = surb.additional_data_receiver.encrypted_partial_ssa_share();
        assert!(!share.is_empty(), "fixture: the share must not read as empty");
        assert_eq!(
            Some((ssa, 0)),
            share.indices(),
            "fixture: wrong SSA or polynomial index"
        );
        assert_eq!(first_relayer, surb.first_relayer, "fixture: wrong first relayer");
        assert_eq!(
            0,
            surb.additional_data_receiver.generation(),
            "fixture: wrong generation"
        );

        Ok(surb)
    }

    /// A share-less `(id, SURB)` pair for the tier tests. The id is `[n; 8]`, so `n` names the entry in
    /// assertions (see [`drain_ids`]).
    fn plain_surb(n: u8) -> anyhow::Result<(HoprSurbId, HoprSurb)> {
        Ok(([n; 8], surb_via(HoprKeyIdent::from(1u32), TWO_HOP)?))
    }

    /// As [`plain_surb`], but carrying the share of SSA `n` (so `n` must be at least 1).
    fn share_surb(n: u8) -> anyhow::Result<(HoprSurbId, HoprSurb)> {
        Ok(([n; 8], surb_share(HoprKeyIdent::from(1u32), u32::from(n))?))
    }

    /// Pops everything left, regardless of validity, and names each entry by its repeated id byte.
    fn drain_ids(rb: &SurbRingBuffer<HoprSurb>) -> Vec<u8> {
        std::iter::from_fn(|| rb.pop_any().map(|popped| popped.id[0])).collect()
    }

    #[test]
    fn memory_surb_store_should_skip_surbs_whose_first_relayer_was_invalidated() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));

        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        // Two SURBs return via the dead relay, one via a healthy one; all are two-hop.
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(dead, TWO_HOP)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );

        store.invalidate_relayer(&dead);

        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .ok_or(anyhow::anyhow!("expected a usable SURB"))?;
        assert_eq!([3u8; 8], found.sender_id.surb_id(), "must skip past the dead relayer");
        assert_eq!(
            0, found.remaining,
            "the invalidated SURBs must be discarded, not left behind"
        );

        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none(),
            "no usable SURB should remain"
        );

        Ok(())
    }

    #[test]
    fn memory_surb_store_should_not_invalidate_surbs_with_a_direct_return_path() -> anyhow::Result<()> {
        // A single-element path means the "first relayer" is the final recipient, which needs no
        // payment channel — closing a channel to it must not discard the SURB.
        let recipient = HoprKeyIdent::from(1u32);

        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        store.insert_surbs(pseudonym, vec![([7u8; 8], surb_via(recipient, DIRECT)?)]);
        store.invalidate_relayer(&recipient);

        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .ok_or(anyhow::anyhow!("a direct-return-path SURB must stay usable"))?;
        assert_eq!([7u8; 8], found.sender_id.surb_id());

        Ok(())
    }

    #[test]
    fn memory_surb_store_should_reject_a_surb_with_a_malformed_chain_length() -> anyhow::Result<()> {
        // A chain length is hops + 1, so 0 is malformed. It must not pass as "direct" and thereby
        // skip the invalidation check.
        let relayer = HoprKeyIdent::from(1u32);

        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        store.insert_surbs(pseudonym, vec![([5u8; 8], surb_via(relayer, 0)?)]);
        store.invalidate_relayer(&relayer);

        assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none());

        Ok(())
    }

    #[test]
    fn memory_surb_store_should_make_a_relayer_usable_again_after_revalidation() -> anyhow::Result<()> {
        let relayer = HoprKeyIdent::from(1u32);

        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        store.insert_surbs(pseudonym, vec![([9u8; 8], surb_via(relayer, TWO_HOP)?)]);

        store.invalidate_relayer(&relayer);
        store.revalidate_relayer(&relayer);

        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .ok_or(anyhow::anyhow!("expected the revalidated SURB"))?;
        assert_eq!([9u8; 8], found.sender_id.surb_id());

        Ok(())
    }

    #[test]
    fn surb_store_config_should_default_to_fifo() {
        assert_eq!(SurbPopOrder::Fifo, SurbStoreConfig::default().pop_order);
        assert_eq!(SurbPopOrder::Fifo, SurbPopOrder::default());
    }

    /// LIFO was removed because PIX cannot work with it, so asking for it must be an error rather than
    /// a quiet fall back to FIFO.
    #[test]
    fn surb_pop_order_should_reject_lifo() -> anyhow::Result<()> {
        use std::str::FromStr;

        assert_eq!(
            SurbPopOrder::Fifo,
            SurbPopOrder::from_str("fifo").context("fifo must still parse")?
        );
        assert!(
            SurbPopOrder::from_str("lifo").is_err(),
            "LIFO was removed, so it must no longer parse"
        );

        Ok(())
    }

    /// The configuration path: `pop_order: lifo` fails to load as an unknown variant, while `fifo`,
    /// which existing configurations spell out, still loads. The config is deserialized from a map,
    /// which is all a configuration file is to serde, so no data-format crate is needed.
    #[cfg(feature = "serde")]
    #[test]
    fn surb_store_config_should_reject_a_lifo_pop_order() -> anyhow::Result<()> {
        use serde::{
            Deserialize,
            de::value::{Error, MapDeserializer},
        };

        let load = |pop_order: &'static str| {
            SurbStoreConfig::deserialize(MapDeserializer::<_, Error>::new([("pop_order", pop_order)].into_iter()))
        };

        assert_eq!(
            SurbPopOrder::Fifo,
            load("fifo").context("fifo must still load")?.pop_order
        );

        let Err(error) = load("lifo") else {
            anyhow::bail!("LIFO was removed, so a config asking for it must not load");
        };
        assert!(
            error.to_string().contains("unknown variant `lifo`"),
            "unexpected error: {error}"
        );

        Ok(())
    }

    /// Eviction removes the oldest, so the surviving set is {2,3,4}, which is then consumed oldest
    /// first (all within one generation).
    #[test]
    fn surb_ring_buffer_should_drop_oldest_items_when_capacity_is_reached() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(3);
        rb.push([([1u8; 8], 0)], 0);
        rb.push([([2u8; 8], 0)], 0);
        rb.push([([3u8; 8], 0)], 0);
        rb.push([([4u8; 8], 0)], 0);

        let expected: [HoprSurbId; 3] = [[2u8; 8], [3u8; 8], [4u8; 8]];
        for (i, expected_id) in expected.into_iter().enumerate() {
            let popped = rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?;
            assert_eq!(expected_id, popped.id, "unexpected id at index {i}");
            assert_eq!(expected.len() - 1 - i, popped.remaining, "unexpected remaining");
        }

        assert!(rb.pop_any().is_none(), "buffer should be drained");

        Ok(())
    }

    /// Two SURBs pushed as {1, 2} are handed out 1 then 2 — and the same order holds for a fresh
    /// batch pushed after the buffer drains. (That the configuration still reports FIFO is asserted
    /// separately by `surb_store_config_should_default_to_fifo`.)
    #[test]
    fn surb_ring_buffer_should_consume_oldest_first() -> anyhow::Result<()> {
        let expected: [HoprSurbId; 2] = [[1u8; 8], [2u8; 8]];
        let rb = SurbRingBuffer::new(5);

        assert_eq!(1, rb.push([([1u8; 8], 0)], 0).retained);
        assert_eq!(2, rb.push([([2u8; 8], 0)], 0).retained);

        let popped = rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?;
        assert_eq!(expected[0], popped.id);
        assert_eq!(1, popped.remaining);

        let popped = rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?;
        assert_eq!(expected[1], popped.id);
        assert_eq!(0, popped.remaining);

        // A fresh batch after draining is consumed in the same order.
        assert_eq!(2, rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 0).retained);
        assert_eq!(expected[0], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);
        assert_eq!(expected[1], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);

        Ok(())
    }

    #[test]
    fn surb_ring_buffer_should_skip_entries_failing_the_predicate() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(5);
        rb.push([([1u8; 8], 0), ([2u8; 8], 0), ([3u8; 8], 0)], 0);

        // Only the middle entry is acceptable, so the two rejected ones must be discarded.
        let popped = rb
            .pop_next_valid(|id, _| id == &[2u8; 8])
            .ok_or(anyhow::anyhow!("expected pop"))?;
        assert_eq!([2u8; 8], popped.id);

        // The rejected entries are gone, not merely skipped over.
        assert_eq!(1, popped.remaining);
        assert!(rb.pop_next_valid(|id, _| id == &[2u8; 8]).is_none());

        Ok(())
    }

    #[test]
    fn surb_ring_buffer_should_return_none_when_no_entry_satisfies_the_predicate() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(5);
        rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 0);

        assert!(rb.pop_next_valid(|_, _| false).is_none());
        // The buffer is fully drained by the exhaustive search.
        assert!(rb.pop_any().is_none());

        Ok(())
    }

    #[test]
    fn surb_ring_buffer_should_report_no_eviction_below_capacity() {
        let rb = SurbRingBuffer::new(4);

        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 0)
        );
        assert_eq!(
            SurbInsertOutcome {
                retained: 4,
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([([3u8; 8], 0), ([4u8; 8], 0)], 0)
        );
    }

    /// Overflow is otherwise entirely silent — the buffer drops its oldest entry and the caller sees
    /// only a successful push. The count is what lets the layers above notice that SURBs (and the
    /// PIX shares riding on them) are being destroyed on arrival, so it has to be exact.
    #[test]
    fn surb_ring_buffer_should_count_evictions_past_capacity() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(2);

        let outcome = rb.push([([1u8; 8], 0), ([2u8; 8], 0), ([3u8; 8], 0)], 0);
        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 1,
                evicted_shares: 0,
                superseded: 0
            },
            outcome,
            "a 3-element push into a 2-slot buffer drops exactly one, and it carried no share"
        );

        // The *oldest* is the one gone.
        let ids: Vec<_> = std::iter::from_fn(|| rb.pop_any().map(|p| p.id)).collect();
        assert!(
            !ids.contains(&[1u8; 8]),
            "the oldest entry must be the evicted one, got {ids:?}"
        );

        Ok(())
    }

    /// A buffer already at capacity evicts one per element pushed, however the pushes are grouped —
    /// the steady-state overflow that a counterparty producing faster than this side drains creates.
    #[test]
    fn surb_ring_buffer_should_count_evictions_across_separate_pushes() {
        let rb = SurbRingBuffer::new(2);
        assert_eq!(
            0,
            rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 0).evicted,
            "precondition: full"
        );

        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 1,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([([3u8; 8], 0)], 0)
        );
        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 2,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([([4u8; 8], 0), ([5u8; 8], 0)], 0)
        );
    }

    /// A newer generation drops the SURBs it supersedes, but those were already unusable — the
    /// creator re-planned its own return path. Counting them as evictions would report capacity
    /// pressure that does not exist, and the count feeds the eviction summary (and the
    /// counterparty-facing `num_evicted_surbs`) that exists to flag over-production. The same holds for
    /// a late older-generation batch, which is discarded without ever entering the buffer. They are
    /// not lost to the caller's bookkeeping, though: `superseded` carries the number, so that the
    /// Exit's flow estimate can book the wipe.
    #[test]
    fn surb_ring_buffer_should_not_count_superseded_generations_as_evictions() {
        let rb = SurbRingBuffer::new(2);
        assert_eq!(
            0,
            rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 0).evicted,
            "precondition: full at generation 0"
        );

        // A newer generation clears the full buffer before inserting: two SURBs go, none of them to
        // capacity pressure, and both are reported as superseded.
        assert_eq!(
            SurbInsertOutcome {
                retained: 1,
                evicted: 0,
                evicted_shares: 0,
                superseded: 2
            },
            rb.push([([3u8; 8], 0)], 1),
            "a supersede-and-clear is not an overflow, but the wiped stock is reported"
        );

        // A late batch from the superseded generation is dropped whole, again without overflowing;
        // the whole batch is reported as superseded, and the buffer is untouched.
        assert_eq!(
            SurbInsertOutcome {
                retained: 1,
                evicted: 0,
                evicted_shares: 0,
                superseded: 2
            },
            rb.push([([4u8; 8], 0), ([5u8; 8], 0)], 0),
            "a discarded older-generation batch is not an overflow, but its size is reported"
        );

        // An ordinary refill at the current generation supersedes nothing.
        assert_eq!(
            0,
            rb.push([([6u8; 8], 0)], 1).superseded,
            "an equal generation appends and supersedes nothing"
        );
    }

    /// The buffer grows with occupancy, so it does reallocate on the way up to its ceiling — that
    /// is the point of
    /// [`surb_ring_buffer_must_allocate_with_occupancy_not_capacity`]. What must not happen is
    /// churn *afterwards*: once a pseudonym has filled its buffer, an unbounded stream of
    /// pushes and pops must not keep reallocating. So the high-water mark is reached first and
    /// sampled there, rather than at construction.
    #[test]
    fn surb_ring_buffer_should_not_reallocate_under_steady_overflow() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(8);

        for i in 0..8u32 {
            rb.push([(((i as u64).to_be_bytes()), 0)], 0);
        }
        let settled_capacity = rb.allocated();
        assert!(settled_capacity >= 8, "8 SURBs must actually fit");

        for i in 0..1_000u32 {
            rb.push([(((i as u64).to_be_bytes()), 0)], 0);
            if i % 3 == 0 {
                rb.pop_any();
            }
            assert!(rb.len() <= 8, "length exceeded capacity");
        }

        assert_eq!(settled_capacity, rb.allocated(), "buffer reallocated");

        Ok(())
    }

    /// The pseudonym a buffer is filed under is chosen by whoever sent the packet, and
    /// `insert_surbs` mints a buffer for any pseudonym that arrives carrying a SURB. So the cost
    /// must track what a buffer holds, not what it is allowed to hold — otherwise an
    /// unauthenticated peer reserves `rb_capacity` worth of memory per pseudonym it invents.
    ///
    /// Guards against a swap back to a structure that sizes itself at construction.
    #[test]
    fn surb_ring_buffer_must_allocate_with_occupancy_not_capacity() {
        const CAPACITY: usize = 100_000;
        let rb = SurbRingBuffer::<u64>::new(CAPACITY);

        let empty = rb.allocated();
        assert!(empty < CAPACITY / 100, "a buffer holding nothing reserved for {empty}");

        for i in 0..10u64 {
            rb.push([([i as u8; 8], i)], 0);
        }

        let allocated = rb.allocated();
        assert!(allocated >= 10, "10 SURBs must actually fit");
        assert!(
            allocated < CAPACITY / 100,
            "10 SURBs reserved for {allocated} — allocation is tracking capacity, not occupancy"
        );
    }

    #[test]
    fn surb_ring_buffer_should_not_pop_if_id_does_not_match() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(5);

        rb.push([([1u8; 8], 0)], 0);

        assert!(rb.pop_one_if_has_id(&[2u8; 8]).is_none());
        assert_eq!(
            [1u8; 8],
            rb.pop_one_if_has_id(&[1u8; 8])
                .ok_or(anyhow::anyhow!("expected pop"))?
                .id
        );

        Ok(())
    }

    /// A reply opener whose contents don't matter — the tests only ask whether one is *present* —
    /// so it is built once and cloned for every SURB.
    fn cheap_opener() -> ReplyOpener {
        ReplyOpener {
            sender_key: SecretKey16::random(),
            shared_secrets: Vec::new(),
        }
    }

    /// Floods `flood` reply openers (ids `0..flood`) for one pseudonym into a fresh client store
    /// capped at `max_openers`, then forces moka's lazy size-driven evictions to land so the
    /// retained set is observable. Returns the store and its pseudonym.
    fn flooded_client(max_openers: usize, flood: u64) -> (MemorySurbStore, HoprPseudonym) {
        let client = MemorySurbStore::new(SurbStoreConfig {
            max_openers_per_pseudonym: max_openers,
            ..Default::default()
        });
        let pseudonym = HoprPseudonym::random();
        let opener = cheap_opener();
        for i in 0..flood {
            let id: HoprSurbId = i.to_be_bytes();
            client.insert_reply_opener(HoprSenderId::from_pseudonym_and_id(&pseudonym, id), opener.clone());
        }
        client.pseudonym_openers.run_pending_tasks();
        if let Some(inner) = client.pseudonym_openers.get(&pseudonym) {
            inner.run_pending_tasks();
        }
        (client, pseudonym)
    }

    /// Upload-only return-path model.
    ///
    /// One session pseudonym uploads hard: it keeps minting SURBs (one reply opener stored per SURB
    /// on the *client*, one SURB stored on the *exit*) while the exit barely replies, so nothing is
    /// consumed and both stores run to capacity and start evicting. `flood` pairs are pushed, then
    /// the exit answers `replies` times — each answer pops a SURB the way the exit would and tries
    /// to open it on the client. Returns how many of those replies land on a reply opener the client
    /// has already evicted, i.e. how many replies the client cannot decrypt.
    ///
    /// The two stores are separate instances with their own configs, mirroring the two ends: the
    /// client cares only about `max_openers` (its reply-opener cache), the exit only about
    /// `rb_capacity` (its SURB ring).
    fn undecryptable_replies_after_upload_flood(
        max_openers: usize,
        rb_capacity: usize,
        flood: usize,
        replies: usize,
    ) -> usize {
        let (client, pseudonym) = flooded_client(max_openers, flood as u64);
        let exit = MemorySurbStore::new(SurbStoreConfig {
            rb_capacity,
            ..Default::default()
        });
        // The exit's ring only reaches `rb_capacity` for an admitted pseudonym; unadmitted SURBs land
        // in the 16-cap quarantine, which a 200-reply flood would exhaust long before the test's
        // eviction math is exercised.
        exit.admit(&pseudonym, rb_capacity);

        // A direct return path (chain length 1) is always usable, so `find_surb` never skips one for
        // an unrelated reason — the only thing under test is the opener's presence. The SURB value is
        // invariant across the flood, so build it once and clone (`HoprSurb` is a memcpy).
        let surb = surb_via(HoprKeyIdent::from(1u32), DIRECT).expect("valid surb fixture");
        for i in 0..flood as u64 {
            exit.insert_surbs(pseudonym, vec![(i.to_be_bytes(), surb.clone())]);
        }

        (0..replies)
            .filter(|_| {
                let found = exit
                    .find_surb(SurbMatcher::Pseudonym(pseudonym))
                    .expect("the exit still holds SURBs to reply with");
                client.find_reply_opener(&found.sender_id).is_none()
            })
            .count()
    }

    /// Baseline: while the reply-opener cache has not overflowed, every reply opens. Confirms the
    /// two-store plumbing (matching pseudonym + SURB id) before the overflow tests read anything
    /// into an eviction.
    #[test]
    fn replies_stay_decryptable_while_the_opener_cache_has_not_overflowed() {
        const MAX_OPENERS: usize = 7000;
        // Flood == capacity: nothing is evicted.
        let undecryptable = undecryptable_replies_after_upload_flood(MAX_OPENERS, 1050, MAX_OPENERS, 200);
        assert_eq!(
            0, undecryptable,
            "no reply should be undecryptable before the cache overflows"
        );
    }

    /// The fix, at the store level: on overflow the reply-opener cache sheds the stalest openers and
    /// keeps the newest, matching the exit's newest-SURB ring (the `lru()` rationale is on
    /// [`MemorySurbStore::insert_reply_opener`]). This asserts that directly — after overflowing a
    /// 7 000-cap cache with 21 000 openers, the oldest ids are gone and the newest are present.
    #[test]
    fn a_sustained_upload_keeps_the_newest_reply_openers_and_sheds_the_stalest() {
        const MAX_OPENERS: usize = 7000;
        const FLOOD: u64 = 21_000;
        const EDGE: u64 = 1_050; // a slice at each end of the id range

        let (client, pseudonym) = flooded_client(MAX_OPENERS, FLOOD);
        let inner = client
            .pseudonym_openers
            .get(&pseudonym)
            .expect("the pseudonym's opener cache exists");

        let present =
            |lo: u64, hi: u64| -> u64 { (lo..hi).filter(|i| inner.contains_key(&i.to_be_bytes())).count() as u64 };

        assert_eq!(0, present(0, EDGE), "the stalest openers are shed");
        assert_eq!(
            EDGE,
            present(FLOOD - EDGE, FLOOD),
            "the freshest openers — the ones the exit's newest SURBs need — are kept"
        );
    }

    /// End-to-end at the store level: with the opener cache keeping its newest entries, a sustained
    /// upload no longer strands the return path at the deployed configuration. At production
    /// proportions (opener cache larger than the exit's SURB ring) every reply opens.
    ///
    /// The one case that still strands replies is a misconfiguration: an exit whose SURB ring is
    /// *larger* than the opener cache, so it pops the oldest SURBs whose openers fall outside the
    /// smaller opener window. It is neither deployed nor sane, and is asserted here to document the
    /// boundary of the fix rather than to endorse it. (Before the fix, every one of these cases
    /// stranded all `REPLIES`; see this test's history.)
    ///
    /// In the inverted case the exit retains the newest `rb_capacity` SURBs and the client the newest
    /// `max_openers` openers (`flood` overflows both), so the two ranges overlap only on the newest
    /// `max_openers` ids. The exit pops from the oldest end, so the first `rb_capacity - max_openers`
    /// pops fall outside that opener window; since `REPLIES <= rb_capacity - max_openers`
    /// (200 ≤ 14 000), every tested reply is undecryptable.
    #[rstest]
    #[case::production_fifo(7000, 1050, 21_000, 0)]
    #[case::inverted_fifo(1000, 15_000, 20_000, 200)]
    fn a_sustained_upload_keeps_the_return_path_alive_at_the_deployed_config(
        #[case] max_openers: usize,
        #[case] rb_capacity: usize,
        #[case] flood: usize,
        #[case] expected_undecryptable: usize,
    ) {
        const REPLIES: usize = 200;
        let undecryptable = undecryptable_replies_after_upload_flood(max_openers, rb_capacity, flood, REPLIES);
        assert_eq!(
            expected_undecryptable, undecryptable,
            "unexpected undecryptable-reply count at openers={max_openers}, rb={rb_capacity}"
        );
    }

    /// `pop_one_if_has_id` checks only the popping end, which is the front (oldest). Given {1, 2}, a
    /// match for the id behind it is not popped; the id at the front is.
    #[test]
    fn surb_ring_buffer_should_check_the_popping_end_for_an_exact_id() -> anyhow::Result<()> {
        let (other_end_id, popping_end_id) = ([2u8; 8], [1u8; 8]);
        let rb = SurbRingBuffer::new(5);
        rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 0);

        assert!(rb.pop_one_if_has_id(&other_end_id).is_none());
        assert_eq!(
            popping_end_id,
            rb.pop_one_if_has_id(&popping_end_id)
                .ok_or(anyhow::anyhow!("expected pop"))?
                .id
        );

        Ok(())
    }

    // --- generation-tagged consumption -----------------------------------------------------------

    #[test]
    fn surb_ring_buffer_should_drop_the_previous_generation_when_a_newer_one_arrives() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(64);
        rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 3);
        assert_eq!(2, rb.len());

        // A newer generation supersedes the old one: the buffer is cleared before inserting, so only
        // the new-generation SURB remains and it is what the next pop returns.
        rb.push([([9u8; 8], 0)], 4);
        assert_eq!(1, rb.len(), "the superseded generation must be dropped, not retained");
        assert_eq!(Some(4), rb.generation());

        let popped = rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?;
        assert_eq!([9u8; 8], popped.id, "only the new generation may be handed out");
        assert!(rb.pop_any().is_none(), "no stale SURB may remain");

        Ok(())
    }

    #[test]
    fn surb_ring_buffer_should_append_within_the_same_generation() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(64);
        rb.push([([1u8; 8], 0)], 7);
        rb.push([([2u8; 8], 0)], 7);
        assert_eq!(2, rb.len(), "same-generation batches accumulate");
        assert_eq!([1u8; 8], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);
        assert_eq!([2u8; 8], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);
        Ok(())
    }

    #[test]
    fn surb_ring_buffer_should_discard_a_stale_older_generation_batch() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(64);
        rb.push([([9u8; 8], 0)], 5);

        // A late/reordered batch from an older generation must not reintroduce stale SURBs.
        rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 4);
        assert_eq!(1, rb.len(), "the older-generation batch must be discarded");
        assert_eq!(Some(5), rb.generation());
        assert_eq!([9u8; 8], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);

        Ok(())
    }

    /// A generation is an RFC-1982 `u8` serial, so it wraps 255 -> 0. The wrap must trigger the same
    /// supersede-and-clear as any other newer generation, not be misread as an older batch.
    #[test]
    fn surb_ring_buffer_should_switch_generations_across_the_u8_wrap() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(64);
        rb.push([([1u8; 8], 0), ([2u8; 8], 0)], 255);
        assert_eq!(2, rb.len());

        // 0 is newer than 255 across the wrap: drop the old generation and switch to the new one.
        rb.push([([9u8; 8], 0)], 0);
        assert_eq!(
            1,
            rb.len(),
            "the wrapped-around newer generation must supersede the previous one"
        );
        assert_eq!(Some(0), rb.generation());
        assert_eq!([9u8; 8], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);
        assert!(rb.pop_any().is_none(), "no stale SURB may survive the wrap");

        Ok(())
    }

    /// Several return-path re-plans in a row, walking up to and across the wrap (253 -> 1). Each newer
    /// generation supersedes the one before, so the eldest is dropped at every step and the buffer
    /// holds only the newest batch — re-plans alone can never accumulate stale generations and so can
    /// never overflow capacity.
    #[test]
    fn surb_ring_buffer_should_supersede_across_consecutive_replans_including_the_wrap() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(64);

        for (i, generation) in [253u8, 254, 255, 0, 1].into_iter().enumerate() {
            rb.push([([i as u8; 8], 0)], generation);
            assert_eq!(
                1,
                rb.len(),
                "each re-plan must leave only its own batch, dropping the previous"
            );
            assert_eq!(Some(generation), rb.generation());
        }

        // Only the final generation's SURB (index 4, generation 1) survives.
        assert_eq!([4u8; 8], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);
        assert!(rb.pop_any().is_none());

        Ok(())
    }

    /// With several re-plans in flight at once, their batches can arrive out of order. The buffer
    /// keeps the highest generation it has seen and discards a later-arriving older batch, so the exit
    /// never falls back to a superseded path even when three generations touch the buffer.
    #[test]
    fn surb_ring_buffer_should_keep_the_highest_generation_when_replans_arrive_out_of_order() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(64);
        rb.push([([1u8; 8], 0)], 7); // generation 7
        rb.push([([2u8; 8], 0)], 9); // generation 9 (two re-plans later) supersedes 7
        rb.push([([3u8; 8], 0)], 8); // generation 8 arrives late, out of order -> discarded as older
        assert_eq!(1, rb.len(), "a late older-generation batch must not be reintroduced");
        assert_eq!(Some(9), rb.generation());
        assert_eq!([2u8; 8], rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);

        Ok(())
    }

    /// The shares a generation change takes out of play are reported, whether it clears the ring or
    /// refuses a late older batch.
    #[test]
    fn surb_ring_buffer_should_count_the_shares_a_generation_change_takes_out_of_play() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(8);
        rb.push([share_surb(1)?, plain_surb(2)?, share_surb(3)?], 3);

        let (outcome, replaced_shares, _) = rb.push_counting([plain_surb(4)?, share_surb(5)?, share_surb(6)?], 2);
        assert_eq!(
            (3, 2),
            (outcome.superseded, replaced_shares),
            "the late batch is refused"
        );

        let (outcome, replaced_shares, _) = rb.push_counting([share_surb(7)?], 4);
        assert_eq!(
            (3, 2),
            (outcome.superseded, replaced_shares),
            "the newer generation clears the ring"
        );
        assert_eq!(1, rb.len());

        Ok(())
    }

    /// The exit's discard decision must be defined right at the serial-space boundary. A batch a full
    /// half-space ahead (+128) is deliberately NOT taken as newer, so the exit keeps its current SURBs
    /// rather than switch to an ambiguously-ordered generation. This cannot arise while adjacent
    /// generations are in flight (the design's premise); the test pins the boundary so it stays
    /// intentional rather than accidental.
    #[test]
    fn surb_ring_buffer_should_not_switch_on_a_half_serial_space_jump() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(64);
        rb.push([([1u8; 8], 0)], 10);

        rb.push([([2u8; 8], 0)], 10u8.wrapping_add(128));
        assert_eq!(1, rb.len(), "a half-space jump must not be taken as newer");
        assert_eq!(
            Some(10),
            rb.generation(),
            "the current generation is retained at the boundary"
        );
        assert_eq!(
            [1u8; 8],
            rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id,
            "the exit keeps its current SURB rather than the ambiguous one"
        );

        Ok(())
    }

    /// A newer generation clears the buffer *before* inserting, so even a batch large enough to
    /// overflow capacity holds only new-generation SURBs — a superseded generation can never occupy a
    /// slot the live return path needs.
    #[test]
    fn surb_ring_buffer_should_clear_before_capacity_eviction_on_a_newer_generation() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(3);
        rb.push([([1u8; 8], 0), ([2u8; 8], 0), ([3u8; 8], 0)], 0); // fill to capacity at generation 0
        assert_eq!(3, rb.len());

        // Newer generation, a full batch: generation 0 is cleared first, then the new batch fills
        // from scratch — no generation-0 SURB survives to consume a slot.
        rb.push([([4u8; 8], 0), ([5u8; 8], 0), ([6u8; 8], 0)], 1);
        assert_eq!(3, rb.len(), "capacity is respected and no superseded SURB survives");
        assert_eq!(Some(1), rb.generation());
        for expected in [[4u8; 8], [5u8; 8], [6u8; 8]] {
            assert_eq!(expected, rb.pop_any().ok_or(anyhow::anyhow!("expected pop"))?.id);
        }

        Ok(())
    }

    #[test]
    fn generation_serial_should_wrap_around() {
        // RFC-1982: 0 is newer than 255, and 255 is not newer than 0.
        assert!(generation_is_newer(0, 255), "0 must be newer than 255 across the wrap");
        assert!(
            !generation_is_newer(255, 0),
            "255 must not be newer than 0 across the wrap"
        );
        assert!(generation_is_newer(4, 3));
        assert!(!generation_is_newer(3, 3), "a generation is not newer than itself");

        // The comparison window is half the serial space: +127 is still newer, but +128 sits on the
        // ambiguity boundary and is deliberately NOT treated as newer. This is the cap on how far the
        // sender may advance between two batches the exit actually sees; adjacent generations — the
        // only case in flight — are nowhere near it, so the exit's discard decision stays well-defined.
        assert!(
            generation_is_newer(10u8.wrapping_add(127), 10),
            "+127 is inside the window"
        );
        assert!(
            !generation_is_newer(10u8.wrapping_add(128), 10),
            "+128 is the boundary and must not read as newer"
        );
    }

    /// The sending-side generation serial starts at 0 for an unseen pseudonym and each bump advances
    /// it by one (the value the encoder stamps onto the next minted batch).
    #[test]
    fn memory_surb_store_generation_should_start_at_zero_and_advance_on_bump() {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        assert_eq!(
            0,
            store.current_generation(&pseudonym),
            "an unseen pseudonym starts at generation 0"
        );
        assert_eq!(
            1,
            store.bump_generation(&pseudonym),
            "the first bump returns the new generation 1"
        );
        assert_eq!(
            1,
            store.current_generation(&pseudonym),
            "current_generation reflects the last bump"
        );
        assert_eq!(2, store.bump_generation(&pseudonym), "each bump advances by one");
        assert_eq!(2, store.current_generation(&pseudonym));
    }

    /// End-to-end at the store: a newer generation for a pseudonym drops the SURBs held for the old
    /// one, so a return-path change takes effect on the next reply (one-packet recovery).
    #[test]
    fn memory_surb_store_should_switch_to_the_newest_generation() -> anyhow::Result<()> {
        let relayer = HoprKeyIdent::from(1u32);
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_gen(relayer, TWO_HOP, 0)?),
                ([2u8; 8], surb_gen(relayer, TWO_HOP, 0)?),
            ],
        );
        // The client re-plans the return path and mints a fresh batch at the next generation.
        store.insert_surbs(pseudonym, vec![([3u8; 8], surb_gen(relayer, TWO_HOP, 1)?)]);

        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .ok_or(anyhow::anyhow!("expected a usable SURB"))?;
        assert_eq!(
            [3u8; 8],
            found.sender_id.surb_id(),
            "must hand out the newest generation"
        );
        assert_eq!(0, found.remaining, "the superseded generation must have been dropped");
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none(),
            "no stale SURB may remain"
        );

        Ok(())
    }

    /// A batch is minted at a single generation by an honest creator, but it is parsed out of a
    /// counterparty-controlled payload. A batch whose SURBs disagree must not smuggle a superseded
    /// return path into the buffer the batch's generation labels: only the first SURB's generation
    /// is kept.
    #[test]
    fn memory_surb_store_should_reject_surbs_that_disagree_with_their_batch() -> anyhow::Result<()> {
        let relayer = HoprKeyIdent::from(1u32);
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        // The peer had already delivered a generation-0 batch that the mixed batch below supersedes.
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_gen(relayer, TWO_HOP, 0)?)]);

        let outcome = store.insert_surbs(
            pseudonym,
            vec![
                ([2u8; 8], surb_gen(relayer, TWO_HOP, 1)?),
                // Stale: belongs to the generation the batch itself supersedes.
                ([3u8; 8], surb_gen(relayer, TWO_HOP, 0)?),
            ],
        );
        assert_eq!(1, outcome.retained, "only the SURB matching the batch may be stored");
        assert_eq!(
            0, outcome.evicted,
            "a mismatched SURB is not capacity pressure and must not be reported as eviction"
        );
        assert_eq!(0, outcome.evicted_shares, "and it cannot have cost a share either");
        assert_eq!(
            2, outcome.superseded,
            "the generation-0 SURB the batch wiped and the mismatched one it refused are both gone from the buffer, \
             though the packet reported both of its SURBs as received"
        );

        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .ok_or(anyhow::anyhow!("expected a usable SURB"))?;
        assert_eq!(
            [2u8; 8],
            found.sender_id.surb_id(),
            "must hand out the SURB of the batch's own generation"
        );
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none(),
            "no SURB of a superseded generation may remain"
        );

        Ok(())
    }

    // --- share-bearing SURBs first -----------------------------------------------------------------

    /// The Entry emits the PIX shares of a cycle first and share-less SURBs after, and a share reaches
    /// the reconstructor only when its SURB is *used*. So shares go out ahead of share-less SURBs
    /// however the two were interleaved on arrival, each tier oldest first.
    #[test]
    fn surb_ring_buffer_should_pop_share_bearing_surbs_before_share_less_ones() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(8);
        // One batch, as a packet delivers them: each SURB is classified on its own.
        rb.push([plain_surb(1)?, share_surb(2)?, plain_surb(3)?, share_surb(4)?], 0);

        assert_eq!(vec![2, 4, 1, 3], drain_ids(&rb));

        Ok(())
    }

    /// A share-less SURB is only a return path, so it is what a full buffer gives up first, oldest
    /// first — even when a share-bearing SURB is older still.
    #[test]
    fn surb_ring_buffer_should_evict_share_less_surbs_before_shares() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(3);
        assert_eq!(
            SurbInsertOutcome {
                retained: 3,
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([share_surb(1)?, plain_surb(2)?, share_surb(3)?], 0)
        );

        assert_eq!(
            SurbInsertOutcome {
                retained: 3,
                evicted: 1,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([share_surb(4)?], 0),
            "the share-less SURB goes, not the older share, so no share is lost"
        );

        assert_eq!(vec![1, 3, 4], drain_ids(&rb));

        Ok(())
    }

    /// A share-bearing SURB is a return path *and* a share nothing can replace, so a share-less
    /// newcomer is refused rather than evict one. The refusal is capacity pressure all the same, so
    /// it is reported as an eviction — but not as a lost share, because none was lost.
    #[test]
    fn surb_ring_buffer_should_refuse_a_share_less_surb_rather_than_evict_a_share() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(2);
        rb.push([share_surb(1)?, share_surb(2)?], 0);

        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 1,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([plain_surb(3)?], 0)
        );

        assert_eq!(vec![1, 2], drain_ids(&rb), "both shares must survive");

        Ok(())
    }

    /// With nothing share-less left to give up, shares fall back to the historical rule: the oldest
    /// goes. That is the one case where an eviction destroys a share, and it is counted as such.
    #[test]
    fn surb_ring_buffer_should_evict_the_oldest_share_once_no_share_less_surbs_remain() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(2);
        rb.push([share_surb(1)?, share_surb(2)?], 0);

        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 1,
                evicted_shares: 1,
                superseded: 0
            },
            rb.push([share_surb(3)?], 0)
        );

        assert_eq!(vec![2, 3], drain_ids(&rb));

        Ok(())
    }

    /// The eviction order is applied per SURB, not per batch: a packet's SURBs can straddle the
    /// share to share-less transition, and each one meets the buffer as the one before left it.
    /// Of the two evictions in the second batch only the one that takes a share is a lost share.
    #[test]
    fn surb_ring_buffer_should_apply_the_eviction_order_to_each_surb_of_a_batch() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(2);

        // Share 3 evicts the share-less 1 that sits ahead of it.
        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 1,
                evicted_shares: 0,
                superseded: 0
            },
            rb.push([plain_surb(1)?, share_surb(2)?, share_surb(3)?], 0)
        );

        // Only shares are held now: the share-less 4 is refused, then share 5 evicts the oldest share.
        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 2,
                evicted_shares: 1,
                superseded: 0
            },
            rb.push([plain_surb(4)?, share_surb(5)?], 0)
        );

        assert_eq!(vec![3, 5], drain_ids(&rb));

        Ok(())
    }

    /// `remaining` counts the whole buffer, not the tier the SURB came from: the SURB distress flag is
    /// raised from it, and must not depend on how the held SURBs happen to be split between the tiers.
    #[test]
    fn surb_ring_buffer_should_report_remaining_across_both_tiers() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(8);
        rb.push([share_surb(1)?, plain_surb(2)?, plain_surb(3)?], 0);
        assert_eq!(3, rb.len());

        for expected_remaining in [2, 1, 0] {
            let popped = rb.pop_any().context("expected pop")?;
            assert_eq!(expected_remaining, popped.remaining);
        }

        Ok(())
    }

    /// The tier sizes are what `len` is made of, reported as `(share-bearing, share-less)`: the first
    /// is how many shares are still to be delivered, the second how many plain return paths sit
    /// behind them.
    #[test]
    fn surb_ring_buffer_should_report_the_size_of_each_tier() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(8);
        assert_eq!((0, 0), rb.tier_lens(), "an empty buffer holds nothing in either tier");

        rb.push([plain_surb(1)?, share_surb(2)?, plain_surb(3)?, plain_surb(4)?], 0);
        assert_eq!((1, 3), rb.tier_lens());
        assert_eq!(4, rb.len(), "the tiers add up to the buffer's length");

        // Shares are handed out first, so the share tier empties before the share-less one is touched.
        rb.pop_any().context("expected the share-bearing SURB")?;
        assert_eq!((0, 3), rb.tier_lens());
        rb.pop_any().context("expected a share-less SURB")?;
        assert_eq!((0, 2), rb.tier_lens());

        // A newer generation supersedes both tiers.
        rb.push([share_surb(5)?], 1);
        assert_eq!((1, 0), rb.tier_lens());

        Ok(())
    }

    /// The store exposes the split per pseudonym, so a layer that only holds a [`SurbStore`] can trace
    /// it; a pseudonym without a buffer has none to report.
    #[test]
    fn memory_surb_store_should_report_the_size_of_each_tier_per_pseudonym() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        assert_eq!(None, store.tier_lens(&pseudonym), "no SURBs, no buffer, no tiers");

        store.insert_surbs(pseudonym, vec![plain_surb(1)?, share_surb(2)?, plain_surb(3)?]);
        assert_eq!(Some((1, 2)), store.tier_lens(&pseudonym));
        assert_eq!(
            None,
            store.tier_lens(&HoprPseudonym::random()),
            "another pseudonym has its own buffer"
        );

        // The decoder holds the store behind an `Arc`, and the trait's defaulted method must still reach
        // the store's own implementation through it rather than answer `None`.
        let shared = Arc::new(store);
        assert_eq!(Some((1, 2)), SurbStore::tier_lens(&shared, &pseudonym));

        Ok(())
    }

    /// An exact-ID pop inspects only the end the next pop would take. That is now the share-bearing
    /// tier while it holds anything, so a share-less SURB is not poppable by ID ahead of a share.
    #[test]
    fn surb_ring_buffer_should_check_the_popping_end_of_the_next_tier_for_an_exact_id() -> anyhow::Result<()> {
        let (plain_id, share_id) = ([1u8; 8], [2u8; 8]);
        let rb = SurbRingBuffer::new(8);
        rb.push([plain_surb(1)?, share_surb(2)?], 0);

        assert!(
            rb.pop_one_if_has_id(&plain_id).is_none(),
            "the share-bearing SURB is next, so the share-less one is not"
        );
        assert_eq!(
            share_id,
            rb.pop_one_if_has_id(&share_id)
                .context("the share-bearing SURB is next")?
                .id
        );
        assert_eq!(
            plain_id,
            rb.pop_one_if_has_id(&plain_id)
                .context("with the share gone, the share-less SURB is next")?
                .id
        );

        Ok(())
    }

    /// A newer generation supersedes the SURBs of *both* tiers: a share-bearing SURB for the old return
    /// path is as unusable as a share-less one.
    #[test]
    fn surb_ring_buffer_should_clear_both_tiers_on_a_newer_generation() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::new(8);
        rb.push([plain_surb(1)?, share_surb(2)?], 0);
        assert_eq!(2, rb.len());

        rb.push([share_surb(3)?], 1);

        assert_eq!(1, rb.len(), "neither tier may keep a superseded SURB");
        assert_eq!(vec![3], drain_ids(&rb), "only the newer generation may be handed out");

        Ok(())
    }

    /// End-to-end at the store: SURBs are classified by the share sealed in them, so the one that
    /// carries a share is handed out first although it did not arrive first.
    #[test]
    fn memory_surb_store_should_hand_out_share_bearing_surbs_first() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();

        store.insert_surbs(pseudonym, vec![plain_surb(1)?, share_surb(2)?, plain_surb(3)?]);

        let first = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .context("expected a usable SURB")?;
        assert_eq!([2u8; 8], first.sender_id.surb_id(), "the share-bearing SURB goes first");
        assert_eq!(2, first.remaining);

        let mut order_seen = vec![first.sender_id.surb_id()[0]];
        while let Some(found) = store.find_surb(SurbMatcher::Pseudonym(pseudonym)) {
            order_seen.push(found.sender_id.surb_id()[0]);
        }
        assert_eq!(vec![2, 1, 3], order_seen);

        Ok(())
    }

    /// The classification reads the share block of the SURB's receiver-only data: an all-zero block
    /// is a share-less SURB, and anything else names the SSA its share belongs to.
    #[test]
    fn hopr_surb_share_info_should_treat_a_zero_share_as_share_less() -> anyhow::Result<()> {
        let relayer = HoprKeyIdent::from(1u32);

        assert_eq!(
            None,
            surb_via(relayer, TWO_HOP)?.ssa_index(),
            "a zeroed share block carries no share"
        );
        assert_eq!(SsaIndex::new(7), surb_share(relayer, 7)?.ssa_index());

        Ok(())
    }

    const REPORT_INTERVAL: Duration = Duration::from_secs(60);

    impl EvictionStats {
        /// Counts one eviction at the given time rather than now, and returns the closed interval's counts
        /// if it closed one. Most tests count evictions singly, against a clock they control.
        fn record_at(&self, cache: EvictedCache, cause: RemovalCause, now: Instant) -> Option<EvictionReport> {
            self.record_many_at(cache, cause, 1, now)
        }
    }

    fn eviction_stats(warn_threshold: u64) -> EvictionStats {
        EvictionStats::new(&SurbStoreConfig {
            eviction_report_interval: REPORT_INTERVAL,
            eviction_report_threshold: warn_threshold,
            ..Default::default()
        })
    }

    #[test]
    fn eviction_stats_should_not_report_before_the_interval_elapses() {
        let stats = eviction_stats(0);
        let t0 = Instant::now();
        for _ in 0..10 {
            assert!(
                stats
                    .record_at(EvictedCache::ReplyOpener, RemovalCause::Expired, t0)
                    .is_none()
            );
        }

        let just_before = t0 + REPORT_INTERVAL - Duration::from_millis(1);
        assert!(
            stats
                .record_at(EvictedCache::ReplyOpener, RemovalCause::Size, just_before)
                .is_none()
        );
    }

    #[test]
    fn eviction_stats_should_report_counts_per_cache_and_cause_once_the_interval_elapses() -> anyhow::Result<()> {
        let stats = eviction_stats(0);
        let t0 = Instant::now();
        for _ in 0..3 {
            stats.record_at(EvictedCache::ReplyOpener, RemovalCause::Expired, t0);
        }
        for _ in 0..2 {
            stats.record_at(EvictedCache::ReplyOpener, RemovalCause::Size, t0);
        }
        stats.record_at(EvictedCache::SurbRing, RemovalCause::Replaced, t0);
        stats.record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0);

        let report = stats
            .record_at(EvictedCache::Generation, RemovalCause::Expired, t0 + REPORT_INTERVAL)
            .context("the interval has elapsed, so a report is due")?;

        assert_eq!(
            report.counts(EvictedCache::ReplyOpener),
            EvictionCounts {
                expired: 3,
                size: 2,
                replaced: 0,
                ..Default::default()
            }
        );
        assert_eq!(
            report.counts(EvictedCache::SurbRing),
            EvictionCounts {
                expired: 0,
                size: 0,
                replaced: 1,
                ..Default::default()
            },
            "explicit removals are not evictions"
        );
        assert_eq!(
            report.counts(EvictedCache::Generation),
            EvictionCounts::default(),
            "the eviction that closes an interval belongs to the next one"
        );
        assert_eq!(report.counts(EvictedCache::ReplyOpenerBatch), EvictionCounts::default());

        let next = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0 + 2 * REPORT_INTERVAL)
            .context("second interval has elapsed")?;
        assert_eq!(
            next.counts(EvictedCache::Generation),
            EvictionCounts {
                expired: 1,
                size: 0,
                replaced: 0,
                ..Default::default()
            }
        );
        Ok(())
    }

    #[test]
    fn eviction_stats_should_start_a_fresh_interval_after_reporting() -> anyhow::Result<()> {
        let stats = eviction_stats(0);
        let t0 = Instant::now();
        let t1 = t0 + REPORT_INTERVAL;
        stats.record_at(EvictedCache::SurbRing, RemovalCause::Expired, t0);
        stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Expired, t1)
            .context("first report")?;

        assert!(
            stats
                .record_at(EvictedCache::SurbRing, RemovalCause::Expired, t1)
                .is_none(),
            "the new interval has only just started"
        );
        let report = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Expired, t1 + REPORT_INTERVAL)
            .context("second report")?;
        assert_eq!(
            report.counts(EvictedCache::SurbRing).total(),
            2,
            "only evictions since the last report count"
        );
        Ok(())
    }

    /// A push can drop many SURBs at once, and each is one eviction: `record_many` books them under
    /// the one lock instead of taking it once per SURB.
    #[test]
    fn eviction_stats_should_count_many_evictions_recorded_at_once() -> anyhow::Result<()> {
        let stats = eviction_stats(0);
        let t0 = Instant::now();
        stats.record_many_at(EvictedCache::RingPlain, RemovalCause::Size, 7, t0);
        stats.record_many_at(EvictedCache::RingPlain, RemovalCause::Size, 3, t0);
        stats.record_many_at(EvictedCache::RingShare, RemovalCause::Size, 2, t0);
        stats.record_many_at(EvictedCache::RingShare, RemovalCause::Explicit, 5, t0);
        stats.record_many_at(EvictedCache::SurbRing, RemovalCause::Size, 0, t0);

        let report = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0 + REPORT_INTERVAL)
            .context("the interval has elapsed, so a report is due")?;

        assert_eq!(
            report.counts(EvictedCache::RingPlain),
            EvictionCounts {
                expired: 0,
                size: 10,
                replaced: 0,
                ..Default::default()
            }
        );
        assert_eq!(
            report.counts(EvictedCache::RingShare),
            EvictionCounts {
                expired: 0,
                size: 2,
                replaced: 0,
                ..Default::default()
            },
            "explicit removals are not evictions, however many of them there are"
        );
        assert_eq!(
            report.counts(EvictedCache::SurbRing),
            EvictionCounts::default(),
            "recording zero evictions counts nothing"
        );
        Ok(())
    }

    /// `insert_surbs` reports every push, evictions or not, and most pushes evict nothing: a count of
    /// zero is not an eviction, so it neither takes the lock nor closes an interval.
    #[test]
    fn eviction_stats_should_ignore_a_count_of_zero() {
        let stats = eviction_stats(0);
        let t0 = Instant::now();
        assert!(
            stats
                .record_many_at(EvictedCache::RingPlain, RemovalCause::Size, 0, t0 + REPORT_INTERVAL)
                .is_none(),
            "nothing was evicted, so nothing closes the interval"
        );
        assert_eq!(
            EvictionCounts::default(),
            stats.state.lock().counts[EvictedCache::RingPlain as usize]
        );
    }

    /// The ring-buffer caches are new *values* of the `cache` label, so the metric names, their
    /// descriptions and their label keys — all that METRICS.md documents — are unchanged.
    #[test]
    fn evicted_cache_should_label_ring_overflows_by_tier() {
        assert_eq!("ring_plain", <&'static str>::from(EvictedCache::RingPlain));
        assert_eq!("ring_share", <&'static str>::from(EvictedCache::RingShare));
        assert_eq!("ring_share", EvictedCache::RingShare.to_string());
    }

    /// The interval counters are indexed by `cache as usize`, so every cache must be listed in
    /// [`EvictedCache::ALL`] exactly once, at the slot its discriminant names.
    #[test]
    fn evicted_cache_all_should_list_every_cache_at_its_own_slot() {
        let slots: Vec<usize> = EvictedCache::ALL.iter().map(|cache| *cache as usize).collect();
        assert_eq!((0..EvictedCache::ALL.len()).collect::<Vec<_>>(), slots);
    }

    /// A lost share is permanent, and the redundancy budget that absorbs losses is finite, so even
    /// one is worth a warning. Dropping share-less SURBs is routine under gate bypass (the sender
    /// outproduces what the Exit spends), so those keep the configured threshold like every other cache.
    #[rstest]
    #[case::a_single_lost_share(EvictedCache::RingShare, 1, true)]
    #[case::share_less_at_the_threshold(EvictedCache::RingPlain, 5, false)]
    #[case::share_less_above_the_threshold(EvictedCache::RingPlain, 6, true)]
    fn eviction_report_should_warn_about_any_lost_share_but_only_about_many_share_less_drops(
        #[case] cache: EvictedCache,
        #[case] evictions: u64,
        #[case] expected: bool,
    ) -> anyhow::Result<()> {
        let stats = eviction_stats(5);
        let t0 = Instant::now();
        stats.record_many_at(cache, RemovalCause::Size, evictions, t0);
        let report = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0 + REPORT_INTERVAL)
            .context("report due")?;

        assert_eq!(expected, report.exceeds_threshold(cache));

        let recorder = Arc::new(RecordingSubscriber::default());
        tracing::subscriber::with_default(recorder.clone(), || report.log());
        assert_eq!(u64::from(expected), recorder.warnings.load(Ordering::Relaxed));
        assert_eq!(u64::from(!expected), recorder.debugs.load(Ordering::Relaxed));
        Ok(())
    }

    #[rstest]
    #[case::at_threshold(5, false)]
    #[case::above_threshold(6, true)]
    fn eviction_report_should_flag_only_caches_above_the_warn_threshold(
        #[case] evictions: u64,
        #[case] expected: bool,
    ) -> anyhow::Result<()> {
        let stats = eviction_stats(5);
        let t0 = Instant::now();
        for _ in 0..evictions {
            stats.record_at(EvictedCache::ReplyOpener, RemovalCause::Expired, t0);
        }

        let report = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0 + REPORT_INTERVAL)
            .context("report due")?;

        assert_eq!(report.exceeds_threshold(EvictedCache::ReplyOpener), expected);
        assert!(!report.exceeds_threshold(EvictedCache::SurbRing));
        assert!(
            !report.exceeds_threshold(EvictedCache::RingPlain) && !report.exceeds_threshold(EvictedCache::RingShare),
            "a cache that saw nothing is never flagged, not even one whose threshold is zero"
        );
        Ok(())
    }

    /// Counts events per level; `enabled` is always true so the logging macros' bodies actually run.
    #[derive(Default)]
    struct RecordingSubscriber {
        warnings: AtomicU64,
        debugs: AtomicU64,
    }

    impl tracing::Subscriber for RecordingSubscriber {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            match *event.metadata().level() {
                tracing::Level::WARN => self.warnings.fetch_add(1, Ordering::Relaxed),
                tracing::Level::DEBUG => self.debugs.fetch_add(1, Ordering::Relaxed),
                _ => 0,
            };
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[test]
    fn eviction_report_should_log_one_line_per_cache_that_saw_evictions() -> anyhow::Result<()> {
        let stats = eviction_stats(5);
        let t0 = Instant::now();
        for _ in 0..6 {
            stats.record_at(EvictedCache::ReplyOpener, RemovalCause::Expired, t0);
        }
        stats.record_at(EvictedCache::SurbRing, RemovalCause::Size, t0);
        stats.record_many_at(EvictedCache::RingPlain, RemovalCause::Size, 2, t0);
        stats.record_at(EvictedCache::RingShare, RemovalCause::Size, t0);
        let report = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0 + REPORT_INTERVAL)
            .context("report due")?;

        let recorder = Arc::new(RecordingSubscriber::default());
        tracing::subscriber::with_default(recorder.clone(), || report.log());

        assert_eq!(
            recorder.warnings.load(Ordering::Relaxed),
            2,
            "the opener cache exceeded the threshold, and a lost share always warrants a warning"
        );
        assert_eq!(
            recorder.debugs.load(Ordering::Relaxed),
            2,
            "two caches saw evictions below the threshold; caches without evictions log nothing"
        );
        Ok(())
    }

    #[test]
    fn eviction_stats_should_log_when_a_real_eviction_closes_the_interval() -> anyhow::Result<()> {
        let stats = eviction_stats(0);
        {
            let mut state = stats.state.lock();
            state.started_at = Instant::now()
                .checked_sub(2 * REPORT_INTERVAL)
                .context("monotonic clock must be at least two intervals old")?;
            state.counts[EvictedCache::SurbRing as usize].expired += 1;
        }

        let recorder = Arc::new(RecordingSubscriber::default());
        tracing::subscriber::with_default(recorder.clone(), || {
            stats.record(EvictedCache::SurbRing, RemovalCause::Expired)
        });

        assert_eq!(recorder.warnings.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn memory_surb_store_should_count_evictions_from_every_cache() -> anyhow::Result<()> {
        // The opener and generation caches are floored at 1000 pseudonyms, and the quarantine at 64,
        // so 1500 distinct ones overflow all three. Fresh-pseudonym SURBs land in the quarantine: the
        // admitted cache is entered only through `admit`, which this flood never triggers, so what the
        // churn sheds is unadmitted rings — which is the point of the split.
        let store = MemorySurbStore::new(SurbStoreConfig {
            max_openers_per_pseudonym: 100,
            quarantine_max_pseudonyms: 100,
            ..Default::default()
        });
        let relayer = HoprKeyIdent::from(1u32);
        let opener = cheap_opener();
        for _ in 0..1500 {
            let pseudonym = HoprPseudonym::random();
            store.insert_reply_opener(
                HoprSenderId::from_pseudonym_and_id(&pseudonym, [0u8; 8]),
                opener.clone(),
            );
            store.insert_surbs(pseudonym, vec![([0u8; 8], surb_via(relayer, DIRECT)?)]);
            store.bump_generation(&pseudonym);
        }
        store.pseudonym_openers.run_pending_tasks();
        store.quarantine_surbs.run_pending_tasks();
        store.generations.run_pending_tasks();

        for cache in [
            EvictedCache::ReplyOpenerBatch,
            EvictedCache::QuarantineRing,
            EvictedCache::Generation,
        ] {
            let size_evictions = store.stats.state.lock().counts[cache as usize].size;
            assert!(
                size_evictions > 0,
                "{cache} overflowed, so its size evictions must be counted"
            );
        }
        Ok(())
    }

    /// Ring overflows go into the same per-interval summary as the other evictions, split by what
    /// they cost: a share-less SURB dropped or refused is only a return path (`ring_plain`), a
    /// share-bearing one dropped is a PIX share lost for good (`ring_share`).
    #[test]
    fn memory_surb_store_should_count_ring_overflows_by_tier() -> anyhow::Result<()> {
        // The ring capacity is floored at `MIN_SURB_RB_CAPACITY`, so that is the size to overflow.
        let capacity = MIN_SURB_RB_CAPACITY;
        let store = MemorySurbStore::new(SurbStoreConfig {
            rb_capacity: capacity,
            ..Default::default()
        });
        let pseudonym = HoprPseudonym::random();
        // The full-ring arithmetic below is admitted-ring arithmetic; unadmitted SURBs would cap out
        // at the quarantine's 16.
        store.admit(&pseudonym, capacity);
        let (plain, share) = (plain_surb(1)?, share_surb(2)?);

        // A full ring: all shares but for one share-less SURB. Nothing overflows yet.
        let mut fill = vec![share.clone(); capacity - 1];
        fill.push(plain.clone());
        assert_eq!(
            SurbInsertOutcome {
                retained: capacity,
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            store.insert_surbs(pseudonym, fill)
        );

        // The share-less SURB makes way for a share: a return path lost, no share.
        assert_eq!(
            SurbInsertOutcome {
                retained: capacity,
                evicted: 1,
                evicted_shares: 0,
                superseded: 0
            },
            store.insert_surbs(pseudonym, vec![share.clone()])
        );

        // Nothing but shares is held now, so two more shares evict the two oldest ones.
        assert_eq!(
            SurbInsertOutcome {
                retained: capacity,
                evicted: 2,
                evicted_shares: 2,
                superseded: 0
            },
            store.insert_surbs(pseudonym, vec![share.clone(); 2])
        );

        // Share-less newcomers are refused rather than evict a share: three more return paths lost.
        assert_eq!(
            SurbInsertOutcome {
                retained: capacity,
                evicted: 3,
                evicted_shares: 0,
                superseded: 0
            },
            store.insert_surbs(pseudonym, vec![plain; 3])
        );

        let report = store
            .stats
            .record_at(
                EvictedCache::SurbRing,
                RemovalCause::Explicit,
                Instant::now() + 2 * REPORT_INTERVAL,
            )
            .context("the interval has elapsed, so a report is due")?;
        assert_eq!(
            EvictionCounts {
                expired: 0,
                size: 4,
                replaced: 0,
                ..Default::default()
            },
            report.counts(EvictedCache::RingPlain),
            "one share-less SURB evicted and three refused"
        );
        assert_eq!(
            EvictionCounts {
                expired: 0,
                size: 2,
                replaced: 0,
                ..Default::default()
            },
            report.counts(EvictedCache::RingShare),
            "two shares lost"
        );
        assert!(
            report.exceeds_threshold(EvictedCache::RingShare) && !report.exceeds_threshold(EvictedCache::RingPlain),
            "any lost share warrants a warning, four dropped return paths do not"
        );

        Ok(())
    }

    /// The shares a newer generation clears are lost for good, and are booked as replaced.
    #[test]
    fn memory_surb_store_should_count_the_shares_a_newer_generation_replaces() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.insert_surbs(pseudonym, vec![share_surb(1)?, plain_surb(2)?, share_surb(3)?]);
        store.insert_surbs(
            pseudonym,
            vec![([4u8; 8], surb_gen(HoprKeyIdent::from(1u32), TWO_HOP, 1)?)],
        );

        let report = store
            .stats
            .record_at(
                EvictedCache::SurbRing,
                RemovalCause::Explicit,
                Instant::now() + 2 * REPORT_INTERVAL,
            )
            .context("the interval has elapsed, so a report is due")?;
        assert_eq!(
            EvictionCounts {
                expired: 0,
                size: 0,
                replaced: 2,
                ..Default::default()
            },
            report.counts(EvictedCache::RingShare)
        );
        Ok(())
    }

    /// The level the Exit's session layer keeps from what each packet reports (`evicted + superseded`
    /// per insert, one per pop, and the discards taken after a pop) follows the store through every exit, pop-time
    /// discards included.
    #[test]
    fn the_reported_surb_level_follows_the_store_also_for_discards_at_pop_time() -> anyhow::Result<()> {
        const CAPACITY: usize = MIN_SURB_RB_CAPACITY;
        let (relayer, pseudonym) = (HoprKeyIdent::from(1u32), HoprPseudonym::random());
        let store = MemorySurbStore::new(SurbStoreConfig {
            rb_capacity: CAPACITY,
            ..Default::default()
        });
        store.admit(&pseudonym, CAPACITY);

        let (mut level, mut next_id) = (0isize, 0u64);
        let mut insert = |count: usize, generation: u8| -> anyhow::Result<isize> {
            let batch = (0..count)
                .map(|_| {
                    next_id += 1;
                    Ok((next_id.to_be_bytes(), surb_gen(relayer, TWO_HOP, generation)?))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            let outcome = store.insert_surbs(pseudonym, batch);
            level += count as isize - (outcome.evicted + outcome.superseded) as isize;
            Ok(level)
        };
        let held = || store.tier_lens(&pseudonym).map(|(shares, plain)| shares + plain);

        assert_eq!(10, insert(10, 0)?, "a plain fill");
        assert_eq!(Some(10), held());
        assert_eq!(
            CAPACITY as isize,
            insert(CAPACITY, 0)?,
            "an overflow evicts the oldest ten"
        );
        assert_eq!(Some(CAPACITY), held());
        assert_eq!(5, insert(5, 1)?, "a newer generation wipes the stock");
        assert_eq!(Some(5), held());
        assert_eq!(5, insert(3, 0)?, "a stale older generation is refused whole");
        assert_eq!(Some(5), held());

        let popped = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .context("a SURB must be there to pop")?;
        let level = level - 1;
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&pseudonym),
            "a pop that discards nothing reports nothing"
        );
        assert_eq!(Some(level as usize), held(), "a successful pop is one SURB");
        assert_eq!(level as usize, popped.remaining, "and it reports what is left");

        store.invalidate_relayer(&relayer);
        assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none());
        // No SURB found, but the discards are there to be taken, once.
        let discarded = store.take_discarded_surbs(&pseudonym);
        assert_eq!(4, discarded.total(), "the pop discarded every remaining SURB");
        let level = level - discarded.total() as isize;
        assert_eq!(
            (0, Some(0)),
            (level, held()),
            "and the running level follows the store down"
        );

        Ok(())
    }

    #[test]
    fn memory_surb_store_should_count_size_evictions_of_flooded_reply_openers() {
        let (client, _) = flooded_client(MINIMUM_OPENERS_PER_PSEUDONYM, 3 * MINIMUM_OPENERS_PER_PSEUDONYM as u64);

        let size_evictions = client.stats.state.lock().counts[EvictedCache::ReplyOpener as usize].size;
        assert!(
            size_evictions > 0,
            "the flood overflowed the opener cache, so its size evictions must be counted"
        );
    }

    #[test]
    fn surb_store_config_should_reject_an_eviction_report_interval_below_the_minimum() {
        use validator::Validate;

        let too_low = SurbStoreConfig {
            eviction_report_interval: MINIMUM_EVICTION_REPORT_INTERVAL - Duration::from_millis(1),
            ..Default::default()
        };
        assert!(too_low.validate().is_err());
        assert!(SurbStoreConfig::default().validate().is_ok());
    }

    /// The range rules on the admission-control fields, checked without serde so they are exercised
    /// under the default feature set — the serde-gated companion below covers only the loading half.
    #[test]
    fn surb_store_config_should_reject_out_of_range_admission_fields() {
        use validator::Validate;

        // Every field at its boundary is valid. The budget's range rule spells its floor as a literal
        // (as every other range validator here does), so the assertions below — which reject one below
        // `QUARANTINE_SURB_BUDGET_FLOOR` and accept it exactly — are what pin the two together.
        assert!(
            SurbStoreConfig {
                quarantine_rb_capacity: MINIMUM_QUARANTINE_RB_CAPACITY,
                quarantine_max_pseudonyms: MINIMUM_QUARANTINE_PSEUDONYMS,
                quarantine_surb_budget: QUARANTINE_SURB_BUDGET_FLOOR,
                admitted_max_pseudonyms: 1,
                admitted_headroom_percent: 0,
                ..Default::default()
            }
            .validate()
            .is_ok(),
            "each admission field at its floor must validate"
        );

        for (name, cfg) in [
            (
                "quarantine_rb_capacity",
                SurbStoreConfig {
                    quarantine_rb_capacity: MINIMUM_QUARANTINE_RB_CAPACITY - 1,
                    ..Default::default()
                },
            ),
            (
                "quarantine_max_pseudonyms",
                SurbStoreConfig {
                    quarantine_max_pseudonyms: MINIMUM_QUARANTINE_PSEUDONYMS - 1,
                    ..Default::default()
                },
            ),
            (
                "quarantine_surb_budget",
                SurbStoreConfig {
                    quarantine_surb_budget: QUARANTINE_SURB_BUDGET_FLOOR - 1,
                    ..Default::default()
                },
            ),
            (
                "admitted_max_pseudonyms",
                SurbStoreConfig {
                    admitted_max_pseudonyms: 0,
                    ..Default::default()
                },
            ),
        ] {
            assert!(cfg.validate().is_err(), "{name} below its floor must be rejected");
        }

        // The lifetime uses a custom rule rather than a range, so it is checked on its own.
        assert!(
            SurbStoreConfig {
                quarantine_lifetime: MINIMUM_SURB_LIFETIME - Duration::from_millis(1),
                ..Default::default()
            }
            .validate()
            .is_err(),
            "a quarantine lifetime below the SURB lifetime floor must be rejected"
        );
    }

    // --- admission control -------------------------------------------------------------------------

    /// The issue's regression: a flood of fresh pseudonyms used to LRU-evict a live Session's ring out
    /// of the single SURB cache. Now the flood is confined to the quarantine — and the test is not
    /// vacuous about it: it first asserts the quarantine actually shed rings under the flood, and only
    /// then that the admitted ring survived.
    #[test]
    fn admitted_ring_survives_a_fresh_pseudonym_flood() -> anyhow::Result<()> {
        // The quarantine's own floor: the flood must be able to shed something.
        let store = MemorySurbStore::new(SurbStoreConfig {
            quarantine_max_pseudonyms: MINIMUM_QUARANTINE_PSEUDONYMS,
            ..Default::default()
        });
        let live = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        store.admit(&live, MIN_SURB_RB_CAPACITY);
        store.insert_surbs(live, vec![([7u8; 8], surb_via(relayer, DIRECT)?)]);

        // 65 fresh pseudonyms against a 64-entry quarantine: at least one quarantine ring must go.
        for i in 0..(MINIMUM_QUARANTINE_PSEUDONYMS + 1) {
            store.insert_surbs(
                HoprPseudonym::random(),
                vec![([i as u8; 8], surb_via(relayer, DIRECT)?)],
            );
        }
        store.quarantine_surbs.run_pending_tasks();
        store.admitted_surbs_per_pseudonym.run_pending_tasks();

        let shed = store.stats.state.lock().counts[EvictedCache::QuarantineRing as usize].size;
        assert!(
            shed > 0,
            "precondition: the flood must actually shed quarantine rings, got {shed}"
        );
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(live)).is_some(),
            "the admitted ring must survive a flood that shed {shed} quarantine rings"
        );

        Ok(())
    }

    /// The v1 budget refused admitted inserts, dropping live PIX shares to protect untrusted SURBs —
    /// the defect the two-class split exists to remove. With the quarantine budget saturated by
    /// churn, a second, legitimate Session's insert must still be accepted and retained.
    #[test]
    fn a_second_legitimate_session_can_still_insert_under_quarantine_pressure() -> anyhow::Result<()> {
        // 512 pseudonyms × 16 SURBs of fresh churn against the 4096 budget floor: the drain sheds
        // rings as it runs, so the counter ends wherever the last drain landed rather than at the
        // cap — the flood puts the quarantine under sustained pressure, and the store below pins the
        // counter to the cap so the admitted insert is decided against a saturated budget.
        let store = MemorySurbStore::new(SurbStoreConfig {
            quarantine_surb_budget: 4096,
            ..Default::default()
        });
        let relayer = HoprKeyIdent::from(1u32);
        let surb = surb_via(relayer, DIRECT).context("fixture SURB")?;
        for i in 0..512u32 {
            let batch: Vec<_> = (0..16u32)
                .map(|j| ([((i * 16 + j) % 256) as u8; 8], surb.clone()))
                .collect();
            store.insert_surbs(HoprPseudonym::random(), batch);
        }
        store.quarantine_surbs.run_pending_tasks();

        // Pin the counter at its cap: the point under test is an admitted insert decided while the
        // budget has nothing left, and reaching that state through churn alone is timing-dependent —
        // every drain the churn triggers hands the counter back headroom before the next insert.
        store
            .quarantine_budget
            .store(store.cfg.quarantine_surb_budget, Ordering::Relaxed);

        let second = HoprPseudonym::random();
        store.admit(&second, MIN_SURB_RB_CAPACITY);
        let outcome = store.insert_surbs(second, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);

        assert_eq!(
            1, outcome.retained,
            "an admitted insert must be retained, whatever the quarantine budget is doing"
        );
        assert_eq!(
            0,
            store
                .find_surb(SurbMatcher::Pseudonym(second))
                .context("expected a SURB")?
                .remaining,
            "and it must still be there to be spent"
        );

        Ok(())
    }

    /// The budget drain evicts whole rings as explicit removals, which the quarantine listener skips,
    /// so the drain is the only place that can refund what it sheds. Missing that decrement pinned the
    /// counter at the cap under exactly the fresh-pseudonym churn the budget exists to bound: the
    /// quarantine emptied out while the counter stayed full, and every later fresh SURB was refused
    /// for good. After a flood that drove the drain, the counter must read what the quarantine
    /// actually holds, and a fresh SURB must be accepted again.
    #[test]
    fn the_quarantine_budget_recovers_after_the_budget_drain_empties_the_quarantine() -> anyhow::Result<()> {
        // Full 16-SURB rings against the budget floor: 512 pseudonyms × 16 = 8192 unadmitted SURBs,
        // well past the 4096 budget, while staying inside the 1024-pseudonym cache — so every ring the
        // store sheds is shed by the budget drain, not by the cache's own LRU.
        let store = MemorySurbStore::new(SurbStoreConfig {
            quarantine_surb_budget: 4096,
            ..Default::default()
        });
        let relayer = HoprKeyIdent::from(1u32);
        let inserted = 512 * 16;

        // Sustained churn: the drain must run repeatedly and the counter must come back down every
        // time, not ratchet up to the cap.
        let surb = surb_via(relayer, DIRECT).context("fixture SURB")?;
        for i in 0..512u32 {
            let batch: Vec<_> = (0..16u32)
                .map(|j| ([((i * 16 + j) % 256) as u8; 8], surb.clone()))
                .collect();
            store.insert_surbs(HoprPseudonym::random(), batch);
        }
        store.quarantine_surbs.run_pending_tasks();

        // The counter is the only record of what the quarantine holds, so it must agree with the
        // rings actually resident — a pinned counter over-reports `surbs_held` and refuses forever.
        let resident: usize = store.quarantine_surbs.iter().map(|(_, rb)| rb.len()).sum();
        assert!(
            resident < inserted,
            "precondition: the budget drain must have shed rings, resident {resident} of {inserted}"
        );
        assert_eq!(
            resident,
            store.quarantine_budget.load(Ordering::Relaxed),
            "the budget counter must track the {resident} SURBs the quarantine actually holds"
        );

        // Whatever the drain left, a brand-new pseudonym must be able to write into the quarantine.
        let fresh = HoprPseudonym::random();
        let outcome = store.insert_surbs(fresh, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);
        assert_eq!(
            1, outcome.retained,
            "a fresh SURB must be accepted after the flood, not refused by a pinned counter"
        );
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(fresh)).is_some(),
            "the accepted SURB must still be spendable"
        );

        Ok(())
    }

    /// A lookup that discards every SURB it examines — here because their first relayer was
    /// invalidated — empties the ring and yields `None`. The refund used to sit behind that `None`
    /// short-circuit, so the discarded SURBs were never subtracted and the counter pinned at the cap
    /// the same way the drain leak pinned it.
    #[test]
    fn the_quarantine_budget_refunds_surbs_discarded_by_a_failing_lookup() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        // Two quarantine SURBs returning via a relayer that is invalidated before the lookup: both
        // are discarded and the lookup comes up empty.
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(relayer, TWO_HOP)?),
                ([2u8; 8], surb_via(relayer, TWO_HOP)?),
            ],
        );
        store.invalidate_relayer(&relayer);

        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none(),
            "precondition: the lookup must discard both SURBs and yield nothing"
        );
        assert_eq!(
            0,
            store.quarantine_budget.load(Ordering::Relaxed),
            "both discarded SURBs must be refunded to the budget"
        );
        assert_eq!(0, store.surbs_held(), "nothing of the pseudonym remains held");

        // The refund must leave the quarantine usable for the next pseudonym.
        let fresh = HoprPseudonym::random();
        let outcome = store.insert_surbs(fresh, vec![([3u8; 8], surb_via(relayer, DIRECT)?)]);
        assert_eq!(
            1, outcome.retained,
            "a fresh SURB must still be accepted after the discard emptied the budget"
        );

        Ok(())
    }

    /// The pop-time discards of a store whose relayer `relayer` is invalidated, with share-bearing and share-less
    /// SURBs.
    fn store_with_discardable_surbs(
        pseudonym: HoprPseudonym,
        relayer: HoprKeyIdent,
        shares: u32,
        plain: usize,
    ) -> anyhow::Result<MemorySurbStore> {
        let store = MemorySurbStore::default();
        store.admit(&pseudonym, 100);
        let batch = (1..=shares)
            .map(|n| Ok(([n as u8; 8], surb_share(relayer, n)?)))
            .chain((0..plain).map(|n| Ok(([100 + n as u8; 8], surb_via(relayer, TWO_HOP)?))))
            .collect::<anyhow::Result<Vec<_>>>()?;
        store.insert_surbs(pseudonym, batch);
        Ok(store)
    }

    #[test]
    fn a_pop_should_count_the_surbs_it_discards_per_tier() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let pseudonym = HoprPseudonym::random();
        let store = store_with_discardable_surbs(pseudonym, dead, 2, 3)?;
        // One share-less SURB survives, behind everything discarded.
        store.insert_surbs(pseudonym, vec![([200u8; 8], surb_via(alive, TWO_HOP)?)]);
        store.invalidate_relayer(&dead);

        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .context("the SURB of the healthy relayer must be found")?;
        assert_eq!([200u8; 8], found.sender_id.surb_id());
        assert_eq!(
            DiscardedSurbs { shares: 2, plain: 3 },
            store.take_discarded_surbs(&pseudonym),
            "a hit reports the discards made on the way to it"
        );

        let counts = store.stats.state.lock().counts;
        assert_eq!(2, counts[EvictedCache::RingShare as usize].discarded);
        assert_eq!(3, counts[EvictedCache::RingPlain as usize].discarded);
        assert_eq!(
            0,
            counts[EvictedCache::RingShare as usize].size,
            "and the existing causes keep their meaning"
        );
        Ok(())
    }

    #[test]
    fn a_pop_that_discards_everything_should_still_report_the_discards() -> anyhow::Result<()> {
        let dead = HoprKeyIdent::from(1u32);
        let pseudonym = HoprPseudonym::random();
        let store = store_with_discardable_surbs(pseudonym, dead, 1, 2)?;
        store.invalidate_relayer(&dead);

        assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none());
        assert_eq!(
            DiscardedSurbs { shares: 1, plain: 2 },
            store.take_discarded_surbs(&pseudonym),
            "a miss reports them too"
        );
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&pseudonym),
            "and each is reported once"
        );

        // A later pop that discards nothing adds nothing.
        assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none());
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&pseudonym));
        Ok(())
    }

    #[test]
    fn a_pop_should_never_discard_a_direct_return_surb() -> anyhow::Result<()> {
        let relayer = HoprKeyIdent::from(1u32);
        let pseudonym = HoprPseudonym::random();
        let store = MemorySurbStore::default();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(relayer, DIRECT)?),
                ([2u8; 8], surb_via(relayer, DIRECT)?),
            ],
        );
        store.invalidate_relayer(&relayer);

        for id in [1u8, 2] {
            let found = store
                .find_surb(SurbMatcher::Pseudonym(pseudonym))
                .context("a direct return path needs no channel")?;
            assert_eq!([id; 8], found.sender_id.surb_id());
        }
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&pseudonym));
        Ok(())
    }

    #[test]
    fn the_discards_should_be_kept_per_pseudonym() -> anyhow::Result<()> {
        let dead = HoprKeyIdent::from(1u32);
        let (first, second) = (HoprPseudonym::random(), HoprPseudonym::random());
        let store = store_with_discardable_surbs(first, dead, 0, 2)?;
        store.admit(&second, 100);
        store.insert_surbs(second, vec![([9u8; 8], surb_via(dead, TWO_HOP)?)]);
        store.invalidate_relayer(&dead);

        assert!(store.find_surb(SurbMatcher::Pseudonym(first)).is_none());
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&second));
        assert_eq!(2, store.take_discarded_surbs(&first).total());
        Ok(())
    }

    /// The quarantine ring reports its discards too, and the budget refund is not disturbed.
    #[test]
    fn a_pop_from_the_quarantine_should_report_its_discards() -> anyhow::Result<()> {
        let dead = HoprKeyIdent::from(1u32);
        let pseudonym = HoprPseudonym::random();
        let store = MemorySurbStore::default();
        store.insert_surbs(
            pseudonym,
            vec![([1u8; 8], surb_share(dead, 1)?), ([2u8; 8], surb_via(dead, TWO_HOP)?)],
        );
        assert!(store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none());
        store.invalidate_relayer(&dead);

        assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none());
        assert_eq!(
            0,
            store.quarantine_budget.load(Ordering::Relaxed),
            "the budget is refunded"
        );
        assert_eq!(
            DiscardedSurbs { shares: 1, plain: 1 },
            store.take_discarded_surbs(&pseudonym)
        );
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&pseudonym));
        Ok(())
    }

    /// A quarantine pop takes its ring clone before `admit` installs the entry and books its discards after `admit`
    /// folded the ring away: the steps of `find_surb` are replayed in that order, and the discards must reach the
    /// admitted ring once.
    #[test]
    fn a_quarantine_pop_racing_admission_should_not_lose_its_discards() -> anyhow::Result<()> {
        let dead = HoprKeyIdent::from(1u32);
        let pseudonym = HoprPseudonym::random();
        let store = MemorySurbStore::default();
        store.insert_surbs(
            pseudonym,
            vec![([1u8; 8], surb_share(dead, 1)?), ([2u8; 8], surb_via(dead, TWO_HOP)?)],
        );
        store.invalidate_relayer(&dead);

        // T1: no admitted entry yet, so it pops from a clone of the quarantine ring.
        assert!(store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none());
        let clone = store.quarantine_surbs.get(&pseudonym).context("quarantine ring")?;
        let (popped, discarded) = clone.pop_next_valid_counting(|_, surb, refuses| store.is_surb_usable(surb, refuses));
        assert!(popped.is_none());

        // T2: admits in full before T1 books anything.
        store.admit(&pseudonym, 100);
        assert!(store.quarantine_surbs.get(&pseudonym).is_none());

        // T1 resumes: books onto its clone, then re-checks.
        clone.add_unbooked_discards(discarded);
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&pseudonym),
            "lost without the re-check"
        );
        store.move_discards_of_admitted_quarantine_pop(&pseudonym, &clone);

        assert_eq!(
            DiscardedSurbs { shares: 1, plain: 1 },
            store.take_discarded_surbs(&pseudonym)
        );
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&pseudonym));
        assert_eq!(
            DiscardedSurbs::default(),
            clone.take_unbooked_discards(),
            "moved, not copied"
        );
        Ok(())
    }

    /// Admission folds the quarantine ring away, so its untaken discards must move with its SURBs.
    #[test]
    fn admission_should_carry_the_quarantine_discards_over_exactly_once() -> anyhow::Result<()> {
        let dead = HoprKeyIdent::from(1u32);
        let pseudonym = HoprPseudonym::random();
        let store = MemorySurbStore::default();
        store.insert_surbs(
            pseudonym,
            vec![([1u8; 8], surb_share(dead, 1)?), ([2u8; 8], surb_via(dead, TWO_HOP)?)],
        );
        store.invalidate_relayer(&dead);
        // The pop discards both and leaves the tally untaken.
        assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none());

        store.admit(&pseudonym, 100);
        assert!(
            store.quarantine_surbs.get(&pseudonym).is_none(),
            "the quarantine ring is folded away"
        );
        assert_eq!(
            DiscardedSurbs { shares: 1, plain: 1 },
            store.take_discarded_surbs(&pseudonym),
            "the tally survived the fold"
        );
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&pseudonym),
            "and is handed out once"
        );
        Ok(())
    }

    #[test]
    fn the_ring_should_report_what_a_pop_discards_whether_or_not_it_finds_a_surb() -> anyhow::Result<()> {
        let rb = SurbRingBuffer::<HoprSurb>::new(16);
        rb.push([plain_surb(1)?, share_surb(2)?, plain_surb(3)?], 0);

        let (popped, discarded) = rb.pop_next_valid_counting(|id, _, _| id == &[1u8; 8]);
        assert_eq!(
            Some([1u8; 8]),
            popped.map(|p| p.id),
            "the share-bearing SURB was discarded first"
        );
        assert_eq!(DiscardedSurbs { shares: 1, plain: 0 }, discarded);

        let (popped, discarded) = rb.pop_next_valid_counting(|_, _, _| false);
        assert!(popped.is_none());
        assert_eq!(DiscardedSurbs { shares: 0, plain: 1 }, discarded);
        Ok(())
    }

    #[test]
    fn the_eviction_summary_should_count_discards_apart_and_warn_on_a_discarded_share() -> anyhow::Result<()> {
        let stats = eviction_stats(10);
        let t0 = Instant::now();
        stats.record_discarded_at(EvictedCache::RingShare, 1, t0);
        stats.record_discarded_at(EvictedCache::RingPlain, 3, t0);
        assert!(stats.record_discarded_at(EvictedCache::RingPlain, 0, t0).is_none());

        let report = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0 + REPORT_INTERVAL)
            .context("the interval has elapsed, so a report is due")?;
        assert_eq!(
            EvictionCounts {
                discarded: 3,
                ..Default::default()
            },
            report.counts(EvictedCache::RingPlain)
        );
        assert!(
            report.exceeds_threshold(EvictedCache::RingShare),
            "a discarded share is a lost share, whatever the threshold"
        );
        assert!(
            !report.exceeds_threshold(EvictedCache::RingPlain),
            "a share-less one is routine"
        );
        Ok(())
    }

    /// Admission used to be bounded by `max_pseudonyms`, which the operator cannot raise past the
    /// Session census without also unbounding the reply openers. Admitted rings must outlive that
    /// value now: `max_pseudonyms` no longer sizes any receiving-side cache.
    #[test]
    fn admitted_pseudonyms_above_max_pseudonyms_do_not_degrade() -> anyhow::Result<()> {
        // `max_pseudonyms` is floored at 1000, so 1500 admissions must exceed it while staying well
        // under `admitted_max_pseudonyms`.
        let store = MemorySurbStore::new(SurbStoreConfig {
            max_pseudonyms: 100,
            admitted_max_pseudonyms: 2000,
            ..Default::default()
        });
        let relayer = HoprKeyIdent::from(1u32);

        for i in 0..1500 {
            let pseudonym = HoprPseudonym::random();
            store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
            store.insert_surbs(pseudonym, vec![([i as u8; 8], surb_via(relayer, DIRECT)?)]);
        }
        store.admitted_surbs_per_pseudonym.run_pending_tasks();

        let shed = store.stats.state.lock().counts[EvictedCache::SurbRing as usize].size;
        assert_eq!(
            0, shed,
            "1500 admitted pseudonyms must all be held; the admitted cache saw {shed} size evictions"
        );
        let readable = store
            .admitted_surbs_per_pseudonym
            .iter()
            .filter(|(_, rb)| rb.len() == 1)
            .count();
        assert_eq!(
            1500, readable,
            "every admitted ring must still be readable, not just the newest ones"
        );

        Ok(())
    }

    /// A ring that accumulated in quarantine before the Session over it was established must move
    /// into the admitted class on admission — at the admitted capacity, not the quarantine one — and
    /// the transfer must not double-count a single SURB.
    #[test]
    fn quarantine_surbs_should_be_promoted_on_admission() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        for i in 0..10 {
            store.insert_surbs(pseudonym, vec![([i as u8; 8], surb_via(relayer, DIRECT)?)]);
        }
        let before = store.surbs_held();
        assert_eq!(
            10,
            store
                .quarantine_surbs
                .get(&pseudonym)
                .context("precondition: ring in quarantine")?
                .len(),
            "precondition: the unadmitted ring holds all ten"
        );

        store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);

        let admitted = store
            .admitted_surbs_per_pseudonym
            .get(&pseudonym)
            .context("the admitted ring must exist after admission")?;
        assert_eq!(10, admitted.len(), "the promoted ring carries all ten SURBs");
        assert!(
            store.quarantine_surbs.get(&pseudonym).is_none(),
            "the quarantine entry must be gone"
        );
        assert_eq!(
            before,
            store.surbs_held(),
            "a promotion moves SURBs, it does not create or lose them"
        );

        Ok(())
    }

    /// A newer generation wipes the quarantined stock of an older one, so admission promotes only the newer SURBs.
    #[test]
    fn a_newer_generation_in_quarantine_leaves_only_its_own_surbs_to_admit() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        for i in 0..3 {
            store.insert_surbs(pseudonym, vec![([i as u8; 8], surb_gen(relayer, DIRECT, 0)?)]);
        }
        for i in 10..12 {
            store.insert_surbs(pseudonym, vec![([i as u8; 8], surb_gen(relayer, DIRECT, 1)?)]);
        }

        store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);

        assert_eq!(
            2,
            store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("the admitted ring must exist after admission")?
                .len(),
            "only the newer generation's SURBs are admitted"
        );
        Ok(())
    }

    /// Re-admitting a fixed pseudonym — a Session reopened on the same one — must not discard what
    /// the admitted ring already holds.
    #[test]
    fn admit_should_not_clobber_an_existing_admitted_ring() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);
        store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);

        assert_eq!(
            1,
            store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("the admitted ring must still exist")?
                .len(),
            "the second admission must have left the ring's contents alone"
        );
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_some(),
            "and the SURB must still be spendable"
        );

        Ok(())
    }

    /// A re-admission must widen the resident ring to the successor's target, not leave it at the
    /// predecessor's smaller ceiling.
    ///
    /// The failure this rules out: a teardown defers `retire` by a grace period, a successor Session on
    /// the same client-chosen pseudonym commits inside that window, and its `admit` finds the
    /// predecessor's entry — re-stamping the epoch but, before this fix, leaving the ring at the
    /// predecessor's capacity. A successor that announced a larger `announced_surb_target` then runs
    /// for its whole lifetime at the smaller ceiling, and once its balancer fills past it, `push` evicts
    /// — losing PIX shares permanently, with nothing but an `evicted` count to show for it.
    #[test]
    fn a_re_admission_must_raise_the_ring_ceiling_to_the_successors_target() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        // Targets chosen so the two admitted ceilings are 1.5× the target and well inside
        // [`SurbStoreConfig::rb_capacity`]: 200 → 300, 600 → 900.
        let small = 200;
        let large = 600;
        store.admit(&pseudonym, small);
        store.admit(&pseudonym, large);

        // More than `small × 1.5` (the predecessor's ceiling): under the old behaviour the ring would
        // still be capped at 300 and evict the excess.
        let fill: Vec<(HoprSurbId, HoprSurb)> = (0..500u64)
            .map(|i| Ok((i.to_be_bytes(), surb_via(relayer, DIRECT)?)))
            .collect::<anyhow::Result<_>>()?;
        assert_eq!(
            SurbInsertOutcome {
                retained: fill.len(),
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            store.insert_surbs(pseudonym, fill),
            "the successor's larger target must have raised the ring's ceiling, not been left at the predecessor's"
        );

        Ok(())
    }

    /// A re-admission must not *narrow* a ceiling a live Session may already be filling: capacity is
    /// monotone, so the effective ceiling is the largest target any admission of the pseudonym asked
    /// for.
    ///
    /// The mirror of the test above: `admit` raises with a `fetch_max`, so a successor announcing a
    /// *smaller* target than its predecessor leaves the wider ceiling in place. Lowering it would strand
    /// SURBs the live Session had already inserted — and make the ceiling depend on admission order.
    #[test]
    fn a_re_admission_must_not_lower_an_existing_ring_ceiling() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        let large = 600;
        let small = 200;
        store.admit(&pseudonym, large);
        store.admit(&pseudonym, small);

        // The narrower successor target would put the ceiling at 300; the fill below is past it, so any
        // eviction would prove the re-admission had narrowed the ring.
        let fill: Vec<(HoprSurbId, HoprSurb)> = (0..500u64)
            .map(|i| Ok((i.to_be_bytes(), surb_via(relayer, DIRECT)?)))
            .collect::<anyhow::Result<_>>()?;
        assert_eq!(
            SurbInsertOutcome {
                retained: fill.len(),
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            store.insert_surbs(pseudonym, fill),
            "a smaller successor target must not narrow the ceiling the predecessor already established"
        );

        Ok(())
    }

    /// An admitted insert that folds in a quarantine ring left by the race around `admit` reports what
    /// the fold-in took: SURBs of an older generation the admitted ring refuses were booked when their
    /// packets arrived, and only this outcome tells the decoder they left.
    #[test]
    fn the_admitted_arm_must_report_what_its_fold_in_superseded() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        let _token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
        let admitted = AdmittedRing::clone(
            &store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("the Session's admitted entry must exist")?,
        );
        store.insert_surbs_into_admitted(
            &pseudonym,
            admitted.clone(),
            vec![([1u8; 8], surb_via(relayer, DIRECT)?)],
            1,
        );

        // An insert that routed to the quarantine just before `admit` left an older generation there.
        store.push_into_quarantine(
            &pseudonym,
            vec![
                ([2u8; 8], surb_via(relayer, DIRECT)?),
                ([3u8; 8], surb_via(relayer, DIRECT)?),
            ],
            0,
        );

        let outcome =
            store.insert_surbs_into_admitted(&pseudonym, admitted, vec![([4u8; 8], surb_via(relayer, DIRECT)?)], 1);
        assert_eq!(
            SurbInsertOutcome {
                retained: 2,
                evicted: 0,
                evicted_shares: 0,
                superseded: 2
            },
            outcome,
            "the two quarantined SURBs the newer generation refused were booked when they arrived, so their leaving \
             must reach the decoder"
        );
        assert!(
            store.quarantine_surbs.get(&pseudonym).is_none(),
            "the fold-in drained the quarantine ring"
        );
        Ok(())
    }

    /// A Session that announces a *larger* target mid-life must get a ring wide enough to hold it.
    ///
    /// This is the gnosis_vpn-client shape (gnosis/gnosis_vpn#739): the client ramps its SURB
    /// balancer target from a ping tier (688) to the main tier (~6,900) a few seconds after the
    /// Session opens, and announces each step with a `BalancerTarget` keep-alive. `admit` ran once,
    /// at establishment, off the *first* target — so the ring was sized for 688 and stayed there
    /// while the Entry minted toward 6,900. Every SURB past the old ceiling was evicted, taking the
    /// PIX share it carried with it, and the Exit then ran dry exactly when the deposit confirmed.
    ///
    /// The property: raising the announced target raises the resident ring's ceiling, in place, with
    /// nothing held discarded — the same re-admission path a successor Session takes.
    #[test]
    fn a_raised_announced_target_must_widen_the_resident_ring() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        // The ping tier: 688 × 1.5 = 1,032 slots, which is what the exit held in the report.
        let ping_target = 688;
        let ping_capacity = store.admitted_ring_capacity(ping_target);
        assert_eq!(1_032, ping_capacity, "fixture: the ping-tier ceiling");

        let token = store.admit(&pseudonym, ping_target);

        // The Entry ramps to its main tier and announces it. Before the fix the ring stayed at 1,032.
        let main_target = 6_887;
        store.raise_admitted_capacity(&pseudonym, token, main_target);

        // A fill one SURB past the old ceiling but well inside the new one must be retained whole.
        let fill: Vec<(HoprSurbId, HoprSurb)> = (0..(ping_capacity as u64 + 1))
            .map(|i| Ok((i.to_be_bytes(), surb_via(relayer, DIRECT)?)))
            .collect::<anyhow::Result<_>>()?;
        assert_eq!(
            SurbInsertOutcome {
                retained: fill.len(),
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            store.insert_surbs(pseudonym, fill),
            "a raised announcement must widen the ring past the target the Session was admitted with"
        );

        Ok(())
    }

    /// A raise must widen only the admission it names.
    ///
    /// A pseudonym is client-chosen and reusable, and a teardown's retire is deferred, so a
    /// successor Session can be admitted on the same pseudonym while a stale announcement is still
    /// in flight. Widening whatever ring is resident there would size the successor's ring from its
    /// predecessor's ramp — and the reverse, a stale *smaller* target, is worse: the ceiling only
    /// ever grows, so the smallest target ever named would win for good.
    #[test]
    fn a_raise_must_not_widen_a_successors_ring() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        let stale = store.admit(&pseudonym, 200);
        let successor = store.admit(&pseudonym, 200);
        assert_ne!(stale, successor, "fixture: each admission mints its own number");

        store.raise_admitted_capacity(&pseudonym, stale, 6_887);

        // The predecessor's target would give a ring of 10,330; the successor's own 200 gives 300.
        let fill: Vec<(HoprSurbId, HoprSurb)> = (0..301u64)
            .map(|i| Ok((i.to_be_bytes(), surb_via(relayer, DIRECT)?)))
            .collect::<anyhow::Result<_>>()?;
        let outcome = store.insert_surbs(pseudonym, fill);
        assert_eq!(
            300, outcome.retained,
            "a stale raise must leave the successor's ring at the successor's own ceiling"
        );
        assert_eq!(
            1, outcome.evicted,
            "and the SURB past that ceiling must be the only one dropped"
        );

        Ok(())
    }

    /// The admitted arm: a batch for an admitted pseudonym must land in the entry `admit` installed,
    /// used as it stands — the real `admit` already promoted the quarantine ring and stamped it with
    /// the number the SessionManager threads back to `retire`. Calling `admit` again would mint a
    /// fresh number the manager's token no longer names, and the Session's deferred retire would then
    /// match nothing: the ring would leak until a teardown that never comes, and the retire would be
    /// booked as stale.
    ///
    /// The test drives the arm directly with the entry `admit` produced, and then checks the
    /// properties that matter: the epoch the manager holds is unchanged, the SURB landed in the
    /// admitted ring, and a retire with the manager's token still releases it.
    #[test]
    fn the_admitted_arm_must_reuse_the_admission_the_session_manager_holds() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        // The Session is established; `admit` mints the number the manager stores in the slot's
        // admission token and promotes anything the quarantine already held.
        let token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);

        // The insert finds the entry `admit` installed and hands the batch to the admitted arm with
        // it — the path the old code took through a second `admit`.
        let admitted = store
            .admitted_surbs_per_pseudonym
            .get(&pseudonym)
            .context("the Session's admitted entry must exist")?;
        // `AdmittedRing::clone`, not the deref'd ring's: the arm takes the whole entry, epoch and all.
        let admitted = AdmittedRing::clone(&admitted);
        let outcome =
            store.insert_surbs_into_admitted(&pseudonym, admitted, vec![([1u8; 8], surb_via(relayer, DIRECT)?)], 0);
        assert_eq!(
            SurbInsertOutcome {
                retained: 1,
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            outcome,
            "the batch must be retained in the admitted ring, not strained against the quarantine cap"
        );

        let admitted = store
            .admitted_surbs_per_pseudonym
            .get(&pseudonym)
            .context("the admitted entry must still exist")?;
        assert_eq!(
            token,
            admitted.epoch(),
            "the admission number the manager holds must be untouched — a second `admit` here would have minted a \
             fresh one its retire can never match"
        );
        assert_eq!(1, admitted.len(), "the racing batch must be held in the admitted ring");
        assert!(
            store.quarantine_surbs.get(&pseudonym).is_none(),
            "nothing may be left behind in the quarantine the promotion already drained"
        );

        // The teardown, carrying the manager's token, still releases the ring: the leak the second
        // `admit` would have caused is what this asserts away.
        store.retire(&pseudonym, token);
        assert!(
            store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none(),
            "the manager's own token must still retire the Session's ring"
        );

        Ok(())
    }

    /// Retiring a Session releases only what the admitted class holds: the SURBs go with the Session,
    /// but a pseudonym that was never admitted is untouched — as is anything still sitting in the
    /// quarantine, which expires on its own short TTI without any teardown bookkeeping.
    #[test]
    fn retire_should_release_only_the_admitted_class() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let other = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        let token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);
        store.insert_surbs(other, vec![([2u8; 8], surb_via(relayer, DIRECT)?)]);

        store.retire(&pseudonym, token);

        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_none(),
            "retired SURBs must not be handed out"
        );
        assert!(
            store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none(),
            "the admitted ring must be gone"
        );
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(other)).is_some(),
            "an unadmitted pseudonym's SURBs are not the retired Session's to release"
        );
        // Retiring again must be a no-op, not a panic: teardown paths can overlap.
        store.retire(&pseudonym, token);

        Ok(())
    }

    /// The regression test for the deferred-retire hazard: a teardown whose retire was pushed past the
    /// packet pipeline's SURB-resolution window must not destroy a ring a successor Session admitted
    /// on the same client-chosen pseudonym in the meantime.
    ///
    /// Re-admitting `pseudonym` between the first admission and the retire stands in for the successor;
    /// the stale token from the first admission then stands in for the retire the teardown defers.
    /// The successor's ring must survive it, contents and all — anything less and the successor would
    /// go on inserting its SURBs into the small un-admitted quarantine with nothing logged anywhere.
    #[test]
    fn a_stale_retire_must_not_clobber_a_successor_admissions_ring() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        let stale_token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);

        // The successor's admission, standing in for the Session that was established while the first
        // Session's teardown was still waiting out the SURB-resolution window. It mints a fresh token
        // and keeps what the admitted entry already holds, so the SURB below survives it.
        let successor_token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_some(),
            "the successor's SURB must resolve before the stale retire fires"
        );

        // Re-insert, since the probe above spent the ring's only SURB.
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);
        store.retire(&pseudonym, stale_token);

        assert_ne!(
            stale_token, successor_token,
            "two admissions of one pseudonym must not share a token, or no retire could tell them apart"
        );
        assert!(
            store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("the successor's admitted ring must still exist")?
                .epoch()
                == successor_token,
            "the stale retire must not have disturbed the successor's admission number"
        );
        assert_eq!(
            1,
            store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("the successor's admitted ring must still exist")?
                .len(),
            "the successor's SURB must still be held"
        );
        assert!(
            store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_some(),
            "and it must still be spendable — the deferred retire of the Session before it must not have invalidated \
             the successor's return path"
        );

        // The successor's own teardown, carrying its own token, still works.
        store.retire(&pseudonym, successor_token);
        assert!(
            store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none(),
            "a retire whose token matches the current admission must still release the ring"
        );

        Ok(())
    }

    /// Closing a Session retires the pseudonym's admitted SURB ring and nothing else: the sending-side
    /// reply openers and the SURB generation survive, so an Entry that reconnects under the same
    /// pseudonym can still open a reply sealed on a SURB it minted before the close, and its new
    /// SURBs carry a generation the Exit does not take for an older one.
    #[test]
    fn retiring_a_pseudonym_keeps_its_reply_openers_and_surb_generation() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let sender_id = HoprSenderId::from_pseudonym_and_id(&pseudonym, [7u8; 8]);

        store.insert_reply_opener(sender_id, cheap_opener());
        let generation = store.bump_generation(&pseudonym);
        let token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);

        store.retire(&pseudonym, token);
        store.pseudonym_openers.run_pending_tasks();

        assert!(
            store.find_reply_opener(&sender_id).is_some(),
            "a reply sealed on a SURB minted before the close must still open afterwards"
        );
        assert_eq!(
            generation.wrapping_add(1),
            store.bump_generation(&pseudonym),
            "the generation must carry on from where the closed Session left it"
        );
        Ok(())
    }

    /// A retire whose token names no admission must be a no-op: a rolled-back Session was never
    /// admitted, and its teardown still runs the retire through the same seam as every other teardown.
    #[test]
    fn a_retire_with_an_unknown_token_must_not_touch_any_ring() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        let token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);
        let wrong_token = store.admit(&HoprPseudonym::random(), MIN_SURB_RB_CAPACITY);

        store.retire(&pseudonym, wrong_token);

        assert!(
            store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("the admitted ring must still exist")?
                .epoch()
                == token,
            "a token minted for another pseudonym must not release this one's ring"
        );
        assert_eq!(
            1,
            store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("the admitted ring must still exist")?
                .len(),
            "and its SURB must still be held"
        );

        Ok(())
    }

    /// Only `admit` may create an admitted entry; an insert that finds none must route to the
    /// quarantine.
    ///
    /// The failure this rules out: a deferred `retire` removes the key between `insert_surbs`'
    /// admission test and its entry lookup, and an `or_insert_with` there would recreate the ring at
    /// epoch `0` — which no retire matches, so the entry leaks until size eviction. (The successor
    /// `admit` that later re-stamps it does raise its capacity, but the leak until size eviction is
    /// reason enough to route such a batch to the quarantine, where it belongs.)
    #[test]
    fn an_insert_must_not_create_an_admitted_entry() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        // A Session was admitted and retired before this batch arrived: the admitted entry is gone.
        let token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
        store.retire(&pseudonym, token);
        assert!(
            store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none(),
            "the retire must have removed the admitted entry"
        );

        let outcome = store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, DIRECT)?)]);

        assert_eq!(
            SurbInsertOutcome {
                retained: 1,
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            outcome,
            "the batch must be retained, in the quarantine"
        );
        assert!(
            store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none(),
            "an insert must never resurrect an admitted entry — only `admit` may create one"
        );
        assert!(
            store.quarantine_surbs.get(&pseudonym).is_some(),
            "the unadmitted batch belongs to the quarantine"
        );

        Ok(())
    }

    /// An insert whose admission lookup ran just before `admit` installed the entry pushes its batch
    /// into the quarantine — and must not leave it there. Once an admitted entry exists `find_surb`
    /// reads only the admitted ring, so a batch stranded in the quarantine would be invisible to the
    /// Session until a later admitted insert happened to fold it in, or the quarantine's TTI, cap or
    /// budget drain discarded it.
    ///
    /// The test stands in for that race by admitting first and then driving the quarantine arm
    /// directly, as the insert whose lookup came too early would.
    #[test]
    fn a_batch_routed_to_the_quarantine_just_before_admission_must_reach_the_admitted_ring() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        let token = store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
        let outcome = store.insert_surbs_into_quarantine(&pseudonym, vec![([1u8; 8], surb_via(relayer, DIRECT)?)], 0);

        assert_eq!(
            SurbInsertOutcome {
                retained: 1,
                evicted: 0,
                evicted_shares: 0,
                superseded: 0
            },
            outcome,
            "the outcome must report what the admitted ring holds once the batch is folded in"
        );
        assert!(
            store.quarantine_surbs.get(&pseudonym).is_none(),
            "the re-check must have folded the quarantine ring into the admitted one"
        );
        let admitted = store
            .admitted_surbs_per_pseudonym
            .get(&pseudonym)
            .context("the admitted entry must still exist")?;
        assert_eq!(1, admitted.len(), "the batch must now be held in the admitted ring");
        assert_eq!(
            token,
            admitted.epoch(),
            "the fold must leave the admission number alone"
        );
        assert_eq!(
            0,
            store.quarantine_budget.load(Ordering::Relaxed),
            "the folded SURB no longer counts against the quarantine budget"
        );
        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .context("the batch must be spendable by the admitted Session")?;
        assert_eq!([1u8; 8], found.sender_id.surb_id());

        Ok(())
    }

    /// The same race, run for real: an insert and the admission of its pseudonym on two threads. In
    /// every interleaving the batch must end up in the admitted ring and nothing in the quarantine —
    /// `admit` installs its entry before it promotes, and both the promotion and the quarantine push
    /// are serialised per key, so a push either precedes the promotion or is followed by a re-check
    /// that sees the entry.
    #[test]
    fn concurrent_insert_and_admission_must_never_strand_a_batch_in_the_quarantine() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let surb = surb_via(HoprKeyIdent::from(1u32), DIRECT)?;

        for round in 0..256u32 {
            let pseudonym = HoprPseudonym::random();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    store.insert_surbs(pseudonym, vec![([round as u8; 8], surb.clone())]);
                });
                s.spawn(|| {
                    start.wait();
                    store.admit(&pseudonym, MIN_SURB_RB_CAPACITY);
                });
            });

            assert_eq!(
                0,
                store.quarantine_surbs.get(&pseudonym).map_or(0, |ring| ring.len()),
                "round {round}: no SURB may be left behind in the quarantine"
            );
            assert_eq!(
                1,
                store
                    .admitted_surbs_per_pseudonym
                    .get(&pseudonym)
                    .context("the admitted entry must exist")?
                    .len(),
                "round {round}: the batch must be held in the admitted ring"
            );
        }
        assert_eq!(
            0,
            store.quarantine_budget.load(Ordering::Relaxed),
            "every batch was promoted, so the quarantine budget must be back at zero"
        );

        Ok(())
    }

    /// A lookup can empty a quarantine ring without removing its cache entry, so the quarantine can
    /// hold many rings that free no budget when shed. The drain must pass over those rather than spend
    /// its victims on them and then refuse a batch that shedding a ring which does hold SURBs would
    /// have made room for.
    #[test]
    fn the_budget_drain_must_not_spend_its_victims_on_emptied_rings() -> anyhow::Result<()> {
        // One ring may hold the whole budget, so a single pseudonym can exhaust it while hundreds of
        // others sit empty — several times the drain's 64 victims per pass.
        let store = MemorySurbStore::new(SurbStoreConfig {
            quarantine_surb_budget: 4096,
            quarantine_rb_capacity: 4096,
            ..Default::default()
        });
        let surb = surb_via(HoprKeyIdent::from(1u32), DIRECT)?;

        for i in 0..512u64 {
            let emptied = HoprPseudonym::random();
            store.insert_surbs(emptied, vec![(i.to_be_bytes(), surb.clone())]);
            store
                .find_surb(SurbMatcher::Pseudonym(emptied))
                .context("precondition: the SURB must resolve")?;
        }
        let full = HoprPseudonym::random();
        store.insert_surbs(full, (0..4096u64).map(|i| (i.to_be_bytes(), surb.clone())).collect());
        assert_eq!(
            store.cfg.quarantine_surb_budget,
            store.quarantine_budget.load(Ordering::Relaxed),
            "precondition: the one full ring exhausts the budget"
        );

        let fresh = HoprPseudonym::random();
        let outcome = store.insert_surbs(fresh, vec![([1u8; 8], surb.clone())]);

        assert_eq!(
            1, outcome.retained,
            "the drain must have shed the one ring holding SURBs, not refused the batch"
        );
        assert!(
            store.quarantine_surbs.get(&full).is_none(),
            "the full ring is the one the drain had to shed"
        );

        Ok(())
    }

    /// One pass of the drain sheds a bounded number of rings. When that frees less than the batch
    /// needs, the drain must keep going rather than refuse a batch it could still have made room for.
    #[test]
    fn the_budget_drain_must_keep_shedding_until_the_batch_fits() -> anyhow::Result<()> {
        // One SURB per ring: a pass of 64 rings frees 64 SURBs, less than the batch below needs. The
        // cache is sized well above the rings created, so only the drain sheds any.
        let store = MemorySurbStore::new(SurbStoreConfig {
            quarantine_surb_budget: 4096,
            quarantine_rb_capacity: 1,
            quarantine_max_pseudonyms: 8192,
            ..Default::default()
        });
        let surb = surb_via(HoprKeyIdent::from(1u32), DIRECT)?;

        for i in 0..4096u64 {
            store.insert_surbs(HoprPseudonym::random(), vec![(i.to_be_bytes(), surb.clone())]);
        }
        assert_eq!(
            store.cfg.quarantine_surb_budget,
            store.quarantine_budget.load(Ordering::Relaxed),
            "precondition: the rings exhaust the budget"
        );

        let fresh = HoprPseudonym::random();
        let batch: Vec<_> = (0..100u64).map(|i| (i.to_be_bytes(), surb.clone())).collect();
        let outcome = store.insert_surbs(fresh, batch);

        // A one-SURB ring keeps the newest of the batch and drops the rest; a refusal would have kept
        // none of it.
        assert_eq!(
            SurbInsertOutcome {
                retained: 1,
                evicted: 99,
                evicted_shares: 0,
                superseded: 0
            },
            outcome,
            "the drain must have freed room for the whole batch over several passes"
        );
        let resident: usize = store.quarantine_surbs.iter().map(|(_, ring)| ring.len()).sum();
        assert_eq!(
            resident,
            store.quarantine_budget.load(Ordering::Relaxed),
            "the budget counter must still track what the quarantine holds"
        );

        Ok(())
    }

    /// Probe replies resolve against unadmitted pseudonyms (a probe names whatever pseudonym it
    /// replies to), so `find_surb` must consult the quarantine — and must *not* promote what it finds
    /// there: which pseudonym deserves admission is decided by the Session lifecycle, and the matcher
    /// names a pseudonym the counterparty chose.
    #[test]
    fn find_surb_should_consult_quarantine_for_probe_replies() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        let relayer = HoprKeyIdent::from(1u32);

        store.insert_surbs(pseudonym, vec![([3u8; 8], surb_via(relayer, DIRECT)?)]);

        let found = store
            .find_surb(SurbMatcher::Pseudonym(pseudonym))
            .context("a quarantined SURB must still resolve")?;
        assert_eq!([3u8; 8], found.sender_id.surb_id());
        assert!(
            store.admitted_surbs_per_pseudonym.get(&pseudonym).is_none(),
            "a pop must not promote the pseudonym into the admitted class"
        );
        assert!(
            store.quarantine_surbs.get(&pseudonym).is_some(),
            "and the pseudonym stays in the quarantine it came from"
        );

        Ok(())
    }

    /// The new config fields each enforce their floor, and a configuration file that predates them —
    /// with none of the six present — still loads, because every one carries its own serde default
    /// under `deny_unknown_fields`.
    #[cfg(feature = "serde")]
    #[test]
    fn surb_store_config_should_reject_out_of_range_quarantine_and_budget_fields() -> anyhow::Result<()> {
        use serde::{
            Deserialize,
            de::value::{Error as SerdeError, MapDeserializer},
        };
        use validator::Validate;

        // The config is deserialized from a key-value map, which is all a configuration file is to
        // serde — the same approach `surb_store_config_should_reject_a_lifo_pop_order` uses. The map
        // values are typed the way a file would carry them: numbers as `u64`, durations as humantime
        // strings.
        let load = |pairs: Vec<(&'static str, u64)>| -> anyhow::Result<SurbStoreConfig> {
            // The range checks are validator rules, not serde ones: they run when the loaded config
            // is validated, exactly as a configuration file's would be.
            let cfg = SurbStoreConfig::deserialize(MapDeserializer::<_, SerdeError>::new(pairs.into_iter()))
                .context("config must load")?;
            cfg.validate().context("config must validate")?;
            Ok(cfg)
        };

        assert!(
            load(vec![("quarantine_rb_capacity", 0)]).is_err(),
            "a zero quarantine ring capacity cannot hold even one packet"
        );
        assert!(
            load(vec![("quarantine_max_pseudonyms", 63)]).is_err(),
            "below the quarantine pseudonym floor must be rejected"
        );
        assert!(
            load(vec![("quarantine_surb_budget", 4095)]).is_err(),
            "below the quarantine budget floor must be rejected"
        );
        assert!(
            load(vec![("admitted_max_pseudonyms", 0)]).is_err(),
            "an admitted cache of zero cannot hold even one session"
        );

        // Each field at its boundary must load and validate.
        load(vec![
            ("quarantine_rb_capacity", 1),
            ("quarantine_max_pseudonyms", 64),
            ("quarantine_surb_budget", 4096),
            ("admitted_max_pseudonyms", 1),
            ("admitted_headroom_percent", 0),
        ])
        .context("boundary values must load and validate")?;

        // A lifetime is validated by the custom rule floored at the SURB lifetime.
        let short = SurbStoreConfig {
            quarantine_lifetime: MINIMUM_SURB_LIFETIME - Duration::from_millis(1),
            ..Default::default()
        };
        assert!(
            short.validate().is_err(),
            "a quarantine lifetime below the SURB lifetime floor must be rejected"
        );

        // A file that predates the new fields must still load: every field is defaulted.
        let legacy = load(vec![("rb_capacity", 100_000), ("distress_threshold", 500)])
            .context("a pre-admission config must still load")?;
        assert_eq!(16, legacy.quarantine_rb_capacity, "the quarantine cap is defaulted");
        assert_eq!(
            10_000, legacy.admitted_max_pseudonyms,
            "the admitted census is defaulted"
        );
        assert_eq!(
            DEFAULT_PENDING_SURB_MAX_BYTES, legacy.pending_surb_max_bytes,
            "the pending-SURB byte budget is defaulted"
        );

        // The byte budget's floor is the map's real minimum, not one byte: a value below it would be
        // raised silently, so the validator rejects it rather than accepting a figure it ignores.
        assert!(
            load(vec![("pending_surb_max_bytes", 0)]).is_err(),
            "a zero pending-SURB budget must be rejected"
        );
        assert!(
            load(vec![("pending_surb_max_bytes", MINIMUM_PENDING_SURB_MAX_BYTES - 1)]).is_err(),
            "a budget below the floor must be rejected"
        );
        load(vec![("pending_surb_max_bytes", MINIMUM_PENDING_SURB_MAX_BYTES)])
            .context("a budget at the floor must load")?;

        // And a ceiling, so a typo cannot ask for an unbounded map.
        assert!(
            load(vec![("pending_surb_max_bytes", MAXIMUM_PENDING_SURB_MAX_BYTES + 1)]).is_err(),
            "a budget above the 4 GiB ceiling must be rejected"
        );
        assert!(
            load(vec![("pending_surb_max_bytes", u64::MAX)]).is_err(),
            "u64::MAX must be rejected, not accepted as an unbounded map"
        );
        load(vec![("pending_surb_max_bytes", MAXIMUM_PENDING_SURB_MAX_BYTES)])
            .context("a budget at the ceiling must load")?;

        Ok(())
    }

    /// The validator prints only its message, not the constants it checks, so an operator can fix a
    /// rejected value only if the message names the bounds in bytes.
    #[test]
    fn the_budget_rejection_should_name_both_bounds_in_bytes() -> anyhow::Result<()> {
        use validator::Validate;

        let rejected = SurbStoreConfig {
            pending_surb_max_bytes: 0,
            ..Default::default()
        };
        let message = rejected
            .validate()
            .err()
            .context("a zero budget must be rejected")?
            .to_string();
        for bound in [MINIMUM_PENDING_SURB_MAX_BYTES, MAXIMUM_PENDING_SURB_MAX_BYTES] {
            assert!(
                message.contains(&bound.to_string()),
                "the message must name {bound}: {message}"
            );
        }
        Ok(())
    }

    // ---- set-aside (silenced) relayers ----

    /// The ids, in pop order, of what `find_surb` hands out until the pseudonym runs dry.
    fn pop_ids(store: &MemorySurbStore, pseudonym: HoprPseudonym) -> Vec<u8> {
        std::iter::from_fn(|| store.find_surb(SurbMatcher::Pseudonym(pseudonym)))
            .map(|found| found.sender_id.surb_id()[0])
            .collect()
    }

    fn silenced_counts(store: &MemorySurbStore, cache: EvictedCache) -> u64 {
        store.stats.state.lock().counts[cache as usize].silenced
    }

    fn discarded_counts(store: &MemorySurbStore, cache: EvictedCache) -> u64 {
        store.stats.state.lock().counts[cache as usize].discarded
    }

    #[test]
    fn silencing_should_purge_every_ring_and_tier_with_exact_counts_and_keep_the_rest_in_order() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let (admitted, quarantined) = (HoprPseudonym::random(), HoprPseudonym::random());
        store.admit(&admitted, 100);

        store.insert_surbs(
            admitted,
            vec![
                ([1u8; 8], surb_share(dead, 1)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
                ([3u8; 8], surb_via(dead, TWO_HOP)?),
                ([4u8; 8], surb_share(alive, 2)?),
                ([5u8; 8], surb_via(dead, DIRECT)?),
                ([6u8; 8], surb_via(dead, TWO_HOP)?),
                ([7u8; 8], surb_share(dead, 3)?),
            ],
        );
        store.insert_surbs(
            quarantined,
            vec![
                ([11u8; 8], surb_share(dead, 1)?),
                ([12u8; 8], surb_via(dead, TWO_HOP)?),
                ([13u8; 8], surb_via(alive, TWO_HOP)?),
                ([14u8; 8], surb_via(dead, TWO_HOP)?),
            ],
        );
        assert_eq!(4, store.quarantine_budget.load(Ordering::Relaxed));

        let purged: HashMap<_, _> = store.silence_relayer(&dead).into_iter().collect();
        assert_eq!(2, purged.len());
        assert_eq!(DiscardedSurbs { shares: 2, plain: 2 }, purged[&admitted]);
        assert_eq!(DiscardedSurbs { shares: 1, plain: 2 }, purged[&quarantined]);

        assert_eq!(
            1,
            store.quarantine_budget.load(Ordering::Relaxed),
            "what left the quarantine is refunded"
        );
        assert_eq!(Some((1, 2)), store.tier_lens(&admitted));
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&admitted),
            "the caller books a purge, the tally must not"
        );
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&quarantined));
        assert_eq!(3, silenced_counts(&store, EvictedCache::RingShare));
        assert_eq!(4, silenced_counts(&store, EvictedCache::RingPlain));

        // The direct SURB stays, behind the share-bearing one, and the order of the rest is as it was.
        assert_eq!(vec![4, 2, 5], pop_ids(&store, admitted));
        assert_eq!(vec![13], pop_ids(&store, quarantined));
        Ok(())
    }

    fn answering_set(ids: &[HoprKeyIdent]) -> HashSet<HoprKeyIdent> {
        ids.iter().copied().collect()
    }

    #[test]
    fn a_corroborated_ring_is_purged_with_exact_counts_and_the_relayer_is_marked() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_share(dead, 1)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
                ([3u8; 8], surb_via(dead, TWO_HOP)?),
                ([4u8; 8], surb_via(dead, DIRECT)?),
            ],
        );

        let SetAsideOutcome::SetAside { purged, kept_rings, .. } =
            store.set_aside_relayer(&dead, &answering_set(&[alive]))
        else {
            anyhow::bail!("a corroborated ring must be purged");
        };
        assert_eq!(0, kept_rings);
        assert_eq!(vec![(pseudonym, DiscardedSurbs { shares: 1, plain: 1 })], purged);
        assert!(store.is_relayer_silenced(&dead));
        assert_eq!(1, silenced_counts(&store, EvictedCache::RingShare));
        assert_eq!(1, silenced_counts(&store, EvictedCache::RingPlain));
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&pseudonym),
            "the caller books a purge, the tally must not"
        );
        // The direct SURB through the "dead" id is no relayer's SURB, and stays.
        assert_eq!(vec![2, 4], pop_ids(&store, pseudonym));
        Ok(())
    }

    fn exact(pseudonym: HoprPseudonym, id: u8) -> SurbMatcher {
        SurbMatcher::Exact(HoprSenderId::from_pseudonym_and_id(&pseudonym, [id; 8]))
    }

    #[test]
    fn an_exact_pop_refuses_what_a_pseudonym_pop_refuses() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        store.set_aside_relayer(&dead, &answering_set(&[alive]));
        store.insert_surbs(pseudonym, vec![([3u8; 8], surb_via(dead, TWO_HOP)?)]);
        // The refused SURB is the head once the older one is gone.
        assert_eq!(
            [2u8; 8],
            store
                .find_surb(SurbMatcher::Pseudonym(pseudonym))
                .context("the SURB through the witness")?
                .sender_id
                .surb_id()
        );

        let (silenced, discarded) = (
            silenced_counts(&store, EvictedCache::RingPlain),
            discarded_counts(&store, EvictedCache::RingPlain),
        );
        assert!(
            store.find_surb(exact(pseudonym, 3)).is_none(),
            "a refused head is not handed out"
        );
        assert_eq!(
            DiscardedSurbs { shares: 0, plain: 1 },
            store.take_discarded_surbs(&pseudonym)
        );
        assert_eq!(silenced + 1, silenced_counts(&store, EvictedCache::RingPlain));
        assert_eq!(
            discarded,
            discarded_counts(&store, EvictedCache::RingPlain),
            "booked once, as silenced"
        );

        // An invalidated head.
        store.insert_surbs(
            pseudonym,
            vec![([4u8; 8], surb_via(HoprKeyIdent::from(3u32), TWO_HOP)?)],
        );
        store.invalidate_relayer(&HoprKeyIdent::from(3u32));
        let (silenced, discarded) = (
            silenced_counts(&store, EvictedCache::RingPlain),
            discarded_counts(&store, EvictedCache::RingPlain),
        );
        assert!(store.find_surb(exact(pseudonym, 4)).is_none());
        assert_eq!(
            DiscardedSurbs { shares: 0, plain: 1 },
            store.take_discarded_surbs(&pseudonym)
        );
        assert_eq!(discarded + 1, discarded_counts(&store, EvictedCache::RingPlain));
        assert_eq!(
            silenced,
            silenced_counts(&store, EvictedCache::RingPlain),
            "booked once, as discarded"
        );

        // A usable head is handed out.
        store.insert_surbs(pseudonym, vec![([5u8; 8], surb_via(alive, TWO_HOP)?)]);
        assert!(store.find_surb(exact(pseudonym, 5)).is_some());
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&pseudonym));
        Ok(())
    }

    #[test]
    fn an_uncorroborated_ring_is_untouched_and_the_relayer_is_not_marked() -> anyhow::Result<()> {
        let (dead, other, alive) = (
            HoprKeyIdent::from(1u32),
            HoprKeyIdent::from(2u32),
            HoprKeyIdent::from(3u32),
        );
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        // `alive` answers but holds no SURB here, `other` holds one and is silent too; a direct SURB through an
        // answering id is no witness either.
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_share(dead, 1)?),
                ([2u8; 8], surb_via(other, TWO_HOP)?),
                ([3u8; 8], surb_via(dead, TWO_HOP)?),
                ([4u8; 8], surb_via(alive, DIRECT)?),
            ],
        );

        assert_eq!(
            SetAsideOutcome::Uncorroborated { stock_rings: 1 },
            store.set_aside_relayer(&dead, &answering_set(&[alive]))
        );
        assert!(!store.is_relayer_silenced(&dead));
        assert_eq!(0, store.silenced_relayer_count());
        assert_eq!(Some((1, 3)), store.tier_lens(&pseudonym));
        assert_eq!(0, silenced_counts(&store, EvictedCache::RingShare));
        assert_eq!(0, silenced_counts(&store, EvictedCache::RingPlain));
        assert_eq!(vec![1, 2, 3, 4], pop_ids(&store, pseudonym), "nothing is refused");
        Ok(())
    }

    #[test]
    fn a_relayer_without_stock_is_not_marked() {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        assert_eq!(
            SetAsideOutcome::Uncorroborated { stock_rings: 0 },
            store.set_aside_relayer(&HoprKeyIdent::from(1u32), &answering_set(&[HoprKeyIdent::from(2u32)]))
        );
        assert_eq!(0, store.silenced_relayer_count());
    }

    #[test]
    fn a_quarantine_ring_is_corroborated_and_purged_and_its_budget_refunded() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let (silent_only, mixed) = (HoprPseudonym::random(), HoprPseudonym::random());
        store.insert_surbs(silent_only, vec![([1u8; 8], surb_via(dead, TWO_HOP)?)]);
        store.insert_surbs(
            mixed,
            vec![
                ([11u8; 8], surb_via(dead, TWO_HOP)?),
                ([12u8; 8], surb_share(dead, 1)?),
                ([13u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert_eq!(4, store.quarantine_budget.load(Ordering::Relaxed));

        let SetAsideOutcome::SetAside { purged, kept_rings, .. } =
            store.set_aside_relayer(&dead, &answering_set(&[alive]))
        else {
            anyhow::bail!("the mixed ring is corroborated");
        };
        assert_eq!(1, kept_rings);
        assert_eq!(vec![(mixed, DiscardedSurbs { shares: 1, plain: 1 })], purged);
        assert_eq!(2, store.quarantine_budget.load(Ordering::Relaxed));
        assert_eq!(Some((0, 1)), store.tier_lens(&silent_only));
        Ok(())
    }

    #[test]
    fn the_counts_returned_equal_what_left_the_rings() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let (admitted, quarantined) = (HoprPseudonym::random(), HoprPseudonym::random());
        store.admit(&admitted, 100);
        for (n, pseudonym) in [(0u8, admitted), (10u8, quarantined)] {
            store.insert_surbs(
                pseudonym,
                vec![
                    ([n + 1; 8], surb_share(dead, 1)?),
                    ([n + 2; 8], surb_via(alive, TWO_HOP)?),
                    ([n + 3; 8], surb_via(dead, TWO_HOP)?),
                    ([n + 4; 8], surb_via(dead, TWO_HOP)?),
                ],
            );
        }
        let held_before = store.surbs_held();
        let SetAsideOutcome::SetAside { purged, .. } = store.set_aside_relayer(&dead, &answering_set(&[alive])) else {
            anyhow::bail!("corroborated");
        };
        let counted: usize = purged.iter().map(|(_, d)| d.total()).sum();
        assert_eq!(6, counted);
        assert_eq!(held_before - counted, store.surbs_held());
        let stats = silenced_counts(&store, EvictedCache::RingShare) + silenced_counts(&store, EvictedCache::RingPlain);
        assert_eq!(counted as u64, stats);
        Ok(())
    }

    #[test]
    fn silencing_a_relayer_with_nothing_stored_purges_nothing() {
        let store = MemorySurbStore::default();
        assert!(store.silence_relayer(&HoprKeyIdent::from(1u32)).is_empty());
        assert!(store.is_relayer_silenced(&HoprKeyIdent::from(1u32)));
        assert_eq!(1, store.silenced_relayer_count());
    }

    #[test]
    fn surbs_arriving_after_the_purge_are_discarded_at_pop_and_booked_through_the_tally() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        store.silence_relayer(&dead);

        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_share(dead, 1)?),
                ([2u8; 8], surb_via(dead, TWO_HOP)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert_eq!(vec![3], pop_ids(&store, pseudonym));
        assert_eq!(
            DiscardedSurbs { shares: 1, plain: 1 },
            store.take_discarded_surbs(&pseudonym)
        );
        assert_eq!(1, silenced_counts(&store, EvictedCache::RingShare));
        assert_eq!(1, silenced_counts(&store, EvictedCache::RingPlain));
        let discarded = store.stats.state.lock().counts;
        assert_eq!(
            0,
            discarded[EvictedCache::RingShare as usize].discarded
                + discarded[EvictedCache::RingPlain as usize].discarded,
            "not counted as invalidated-relayer discards"
        );
        assert_eq!(
            0,
            discarded[EvictedCache::RingShare as usize].size + discarded[EvictedCache::RingPlain as usize].size,
            "and never as size evictions"
        );
        Ok(())
    }

    #[test]
    fn silencing_and_invalidation_are_independent_in_both_directions() -> anyhow::Result<()> {
        let relayer = HoprKeyIdent::from(1u32);
        let store = MemorySurbStore::default();
        let surb = surb_via(relayer, TWO_HOP)?;
        assert!(store.is_surb_usable(&surb, false));

        store.silence_relayer(&relayer);
        store.invalidate_relayer(&relayer);
        // A channel Open must not take the relayer out of the silenced set.
        store.revalidate_relayer(&relayer);
        assert!(store.is_relayer_silenced(&relayer));
        assert!(
            !store.is_surb_usable(&surb, true),
            "still refused in a ring marked for it, and no SURB passes as a probe"
        );
        assert!(
            store.is_surb_usable(&surb, false),
            "in a ring that is not marked it is used, whatever the node-wide list says"
        );

        // Un-silencing must not revalidate a relayer whose channel is closed.
        store.invalidate_relayer(&relayer);
        store.unsilence_relayer(&relayer);
        assert!(!store.is_relayer_silenced(&relayer));
        assert!(store.is_relayer_invalidated(&relayer));
        assert!(!store.is_surb_usable(&surb, false), "still invalidated");

        store.revalidate_relayer(&relayer);
        assert!(store.is_surb_usable(&surb, false));
        assert!(
            store.is_surb_usable(&surb_via(relayer, DIRECT)?, true),
            "direct paths are exempt"
        );
        Ok(())
    }

    #[test]
    fn unsilencing_restores_the_use_of_surbs_that_arrive_afterwards() -> anyhow::Result<()> {
        let relayer = HoprKeyIdent::from(1u32);
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.silence_relayer(&relayer);
        store.unsilence_relayer(&relayer);
        assert_eq!(0, store.silenced_relayer_count());
        store.insert_surbs(pseudonym, vec![([1u8; 8], surb_via(relayer, TWO_HOP)?)]);
        assert_eq!(vec![1], pop_ids(&store, pseudonym));
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&pseudonym));
        Ok(())
    }

    #[test]
    fn a_purge_racing_pops_books_every_surb_exactly_once() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        for _ in 0..30 {
            let store = MemorySurbStore::default();
            let pseudonym = HoprPseudonym::random();
            store.admit(&pseudonym, 1000);
            let total = 200usize;
            store.insert_surbs(
                pseudonym,
                (0..total)
                    .map(|n| {
                        let relayer = if n % 2 == 0 { dead } else { alive };
                        Ok(([(n % 250) as u8 + 1; 8], surb_via(relayer, TWO_HOP)?))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
            );
            let (purged, popped) = std::thread::scope(|scope| {
                let popper = scope.spawn(|| {
                    // Pops until dry; the silenced SURBs are discarded here, the live ones handed out.
                    std::iter::from_fn(|| store.find_surb(SurbMatcher::Pseudonym(pseudonym))).count()
                });
                let purger = scope.spawn(|| {
                    store
                        .silence_relayer(&dead)
                        .into_iter()
                        .map(|(_, d)| d.total())
                        .sum::<usize>()
                });
                (purger.join(), popper.join())
            });
            let (purged, popped) = (
                purged.map_err(|_| anyhow::anyhow!("purger"))?,
                popped.map_err(|_| anyhow::anyhow!("popper"))?,
            );
            // The popper may have run dry before the purge; the tally holds what the pop discarded after the set-aside.
            let tally = store.take_discarded_surbs(&pseudonym).total();
            let left = store.tier_lens(&pseudonym).map(|(s, p)| s + p).unwrap_or(0);
            assert_eq!(total, purged + tally + popped + left);
        }
        Ok(())
    }

    /// At capacity, a SURB through a relayer the ring refuses is turned away instead of evicting a usable one.
    #[test]
    fn a_full_ring_turns_away_a_surb_it_refuses() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        for shares in [true, false] {
            let surb = |n: u8, relayer| {
                if shares {
                    surb_share(relayer, u32::from(n))
                } else {
                    surb_via(relayer, TWO_HOP)
                }
            };
            let ring = SurbRingBuffer::<HoprSurb>::new(2);
            ring.push([([1u8; 8], surb(1, alive)?), ([2u8; 8], surb(2, alive)?)], 0);
            ring.force_silence(&dead, |s| is_through(s, &dead));

            let outcome = ring.push([([3u8; 8], surb(3, dead)?)], 0);
            assert_eq!(1, outcome.evicted);
            assert_eq!(usize::from(shares), outcome.evicted_shares);
            assert_eq!(2, outcome.retained);
            let ids: Vec<u8> = std::iter::from_fn(|| ring.pop_next_valid(|_, _| true))
                .map(|popped| popped.id[0])
                .collect();
            assert_eq!(vec![1, 2], ids, "shares: {shares}");
        }

        // Control: a newcomer the ring does not refuse still evicts the oldest share-less SURB.
        let ring = SurbRingBuffer::<HoprSurb>::new(2);
        ring.push(
            [
                ([1u8; 8], surb_via(alive, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
            0,
        );
        ring.force_silence(&dead, |s| is_through(s, &dead));
        let outcome = ring.push([([3u8; 8], surb_via(alive, TWO_HOP)?)], 0);
        assert_eq!((1, 0, 2), (outcome.evicted, outcome.evicted_shares, outcome.retained));
        let ids: Vec<u8> = std::iter::from_fn(|| ring.pop_next_valid(|_, _| true))
            .map(|popped| popped.id[0])
            .collect();
        assert_eq!(vec![2, 3], ids);
        Ok(())
    }

    /// What a full ring turns away for a relayer it refuses is booked as a set-aside loss, once, and not as overflow.
    #[test]
    fn a_full_ring_books_the_surb_it_turns_away_as_silenced() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.admit(&p, 10);
        assert_eq!(Some(16), store.admitted_ring_ceiling(&p));
        store.insert_surbs(p, vec![([0u8; 8], surb_via(dead, TWO_HOP)?)]);
        let fill = (1..16u8)
            .map(|n| Ok(([n; 8], surb_via(alive, TWO_HOP)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        assert_eq!(0, store.insert_surbs(p, fill).evicted);
        assert!(matches!(
            store.set_aside_relayer(&dead, &answering_set(&[alive])),
            SetAsideOutcome::SetAside { .. }
        ));
        assert_eq!(
            0,
            store
                .insert_surbs(p, vec![([20u8; 8], surb_via(alive, TWO_HOP)?)])
                .evicted
        );

        let purged = silenced_counts(&store, EvictedCache::RingPlain);
        let outcome = store.insert_surbs(p, vec![([21u8; 8], surb_via(dead, TWO_HOP)?)]);
        assert_eq!((1, 0, 16), (outcome.evicted, outcome.evicted_shares, outcome.retained));
        assert_eq!(purged + 1, silenced_counts(&store, EvictedCache::RingPlain));
        let counts = store.stats.state.lock().counts;
        assert_eq!(
            0,
            counts[EvictedCache::RingPlain as usize].size + counts[EvictedCache::RingShare as usize].size,
            "not overflow"
        );
        Ok(())
    }

    /// A SURB a pop refuses as malformed (chain length 0) does not vouch for a relayer.
    #[test]
    fn a_malformed_surb_does_not_corroborate() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.admit(&p, 100);
        store.insert_surbs(
            p,
            vec![([1u8; 8], surb_via(dead, TWO_HOP)?), ([2u8; 8], surb_via(alive, 0)?)],
        );
        assert!(matches!(
            store.set_aside_relayer(&dead, &answering_set(&[alive])),
            SetAsideOutcome::Uncorroborated { stock_rings: 1 }
        ));
        assert_eq!(Some((0, 2)), store.tier_lens(&p));
        assert!(marked_relayers_of(&store, &p).is_empty());
        Ok(())
    }

    /// A quarantine pop refunds the SURBs it removed (discards and the one it returns), and an exact-ID miss none.
    #[test]
    fn a_quarantine_pop_refunds_what_it_removed() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.insert_surbs(
            p,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert!(matches!(
            store.set_aside_relayer(&dead, &answering_set(&[alive])),
            SetAsideOutcome::SetAside { .. }
        ));
        assert_eq!(1, store.quarantine_budget.load(Ordering::Relaxed));

        store.insert_surbs(
            p,
            vec![
                ([3u8; 8], surb_via(dead, TWO_HOP)?),
                ([4u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert_eq!(3, store.quarantine_budget.load(Ordering::Relaxed));

        assert_eq!(
            Some(2),
            store
                .find_surb(SurbMatcher::Pseudonym(p))
                .map(|f| f.sender_id.surb_id()[0])
        );
        assert_eq!(2, store.quarantine_budget.load(Ordering::Relaxed));
        assert_eq!(
            Some(4),
            store
                .find_surb(SurbMatcher::Pseudonym(p))
                .map(|f| f.sender_id.surb_id()[0])
        );
        assert_eq!(
            0,
            store.quarantine_budget.load(Ordering::Relaxed),
            "the discard is refunded too"
        );

        store.insert_surbs(p, vec![([5u8; 8], surb_via(alive, TWO_HOP)?)]);
        assert!(store.find_surb(exact(p, 9)).is_none());
        assert_eq!(
            1,
            store.quarantine_budget.load(Ordering::Relaxed),
            "a miss refunds nothing"
        );
        Ok(())
    }

    /// Purges and inserts racing quarantine pops never leave the budget below what the ring holds.
    #[test]
    fn a_purge_racing_quarantine_pops_keeps_the_budget_exact() -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        for _ in 0..200 {
            let store = MemorySurbStore::new(SurbStoreConfig {
                quarantine_rb_capacity: 1000,
                ..Default::default()
            });
            let p = HoprPseudonym::random();
            store.insert_surbs(
                p,
                (0..400usize)
                    .map(|n| {
                        Ok((
                            [(n % 250) as u8 + 1; 8],
                            surb_via(if n % 2 == 0 { dead } else { alive }, TWO_HOP)?,
                        ))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?,
            );
            let later = (0..50u8)
                .map(|n| Ok(([n.wrapping_add(7); 8], surb_via(alive, TWO_HOP)?)))
                .collect::<anyhow::Result<Vec<_>>>()?;
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    for _ in 0..100 {
                        let _ = store.find_surb(SurbMatcher::Pseudonym(p));
                    }
                });
                scope.spawn(|| store.set_aside_relayer(&dead, &answering_set(&[alive])));
                scope.spawn(|| {
                    for surb in later {
                        store.insert_surbs(p, vec![surb]);
                    }
                });
            });
            let held = store.quarantine_surbs.get(&p).map_or(0, |ring| ring.len());
            assert_eq!(held, store.quarantine_budget.load(Ordering::Relaxed));
        }
        Ok(())
    }

    /// What the Session books from a purge is what leaves the store: with the level kept as the manager keeps it
    /// (`produced - consumed - evicted`), it equals what the store holds.
    #[test]
    fn the_purged_counts_are_exactly_what_left_the_store() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        let batch = (1..=10u8)
            .map(|n| Ok(([n; 8], surb_via(if n % 3 == 0 { dead } else { alive }, TWO_HOP)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let produced = batch.len() as u64;
        store.insert_surbs(pseudonym, batch);

        let evicted: u64 = store
            .silence_relayer(&dead)
            .into_iter()
            .inspect(|(purged_for, _)| assert_eq!(pseudonym, *purged_for))
            .map(|(_, d)| d.total() as u64)
            .sum();
        let held = store.tier_lens(&pseudonym).map(|(s, p)| (s + p) as u64).unwrap_or(0);
        assert_eq!(3, evicted);
        assert_eq!(held, produced - evicted);
        Ok(())
    }

    /// A quarantine ring that was set aside in is promoted into an admitted ring: it takes its mark along, so the
    /// SURBs of the relayer that were refused there are refused in the ring they join, and booked once.
    #[test]
    fn a_promoted_quarantine_ring_carries_its_marks() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert!(matches!(
            store.set_aside_relayer(&dead, &answering_set(&[alive])),
            SetAsideOutcome::SetAside { marked_rings: 1, .. }
        ));
        store.insert_surbs(pseudonym, vec![([3u8; 8], surb_via(dead, TWO_HOP)?)]);

        store.admit(&pseudonym, 100);
        assert!(store.quarantine_surbs.get(&pseudonym).is_none());
        assert!(
            store
                .admitted_surbs_per_pseudonym
                .get(&pseudonym)
                .context("admitted ring")?
                .ring
                .marks()
                .refuses(&dead),
            "the mark came along"
        );
        assert_eq!(
            vec![2],
            pop_ids(&store, pseudonym),
            "the SURB of the relayer is refused"
        );
        assert_eq!(
            DiscardedSurbs { shares: 0, plain: 1 },
            store.take_discarded_surbs(&pseudonym),
            "and booked once"
        );
        Ok(())
    }

    fn marked_relayers_of(store: &MemorySurbStore, pseudonym: &HoprPseudonym) -> Vec<(HoprKeyIdent, Instant)> {
        store
            .set_aside_relayers(pseudonym)
            .iter()
            .map(|entry| (entry.relayer, entry.since))
            .collect()
    }

    /// A pass that corroborates and purges the ring of P names the relayer for P with its instant; Q (uncorroborated)
    /// and R (no SURB of it) are named nothing. A pass on a ring that is marked already keeps the instant.
    #[test]
    fn only_a_ring_a_pass_marked_names_the_relayer_and_a_rerun_keeps_its_instant() -> anyhow::Result<()> {
        let (dead, alive, other) = (
            HoprKeyIdent::from(1u32),
            HoprKeyIdent::from(2u32),
            HoprKeyIdent::from(3u32),
        );
        let store = MemorySurbStore::default();
        let (p, q, r) = (
            HoprPseudonym::random(),
            HoprPseudonym::random(),
            HoprPseudonym::random(),
        );
        for pseudonym in [p, q, r] {
            store.admit(&pseudonym, 100);
        }
        store.insert_surbs(
            p,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        store.insert_surbs(
            q,
            vec![
                ([11u8; 8], surb_via(dead, TWO_HOP)?),
                ([12u8; 8], surb_via(other, TWO_HOP)?),
            ],
        );
        store.insert_surbs(r, vec![([21u8; 8], surb_via(alive, TWO_HOP)?)]);
        assert!(
            marked_relayers_of(&store, &p).is_empty(),
            "nothing is named before a pass"
        );

        let t0 = Instant::now();
        let outcome = store.set_aside(&dead, &answering_set(&[alive]), t0, SetAsideStance::Refuse);
        assert!(matches!(outcome, SetAsideOutcome::SetAside { .. }));
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p));
        assert!(
            marked_relayers_of(&store, &q).is_empty(),
            "Q's ring was not corroborated: no mark, no notice, though the relayer is set aside for P"
        );
        assert!(marked_relayers_of(&store, &r).is_empty(), "R holds none of its SURBs");

        // The pass is repeated while the relayer stays set aside; the window of P is the one it has.
        store.set_aside(
            &dead,
            &answering_set(&[alive]),
            t0 + Duration::from_secs(10),
            SetAsideStance::Refuse,
        );
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p), "the instant is kept");
        // A ring that becomes corroborated later is marked then, with its own instant.
        store.insert_surbs(q, vec![([13u8; 8], surb_via(alive, TWO_HOP)?)]);
        let t1 = t0 + Duration::from_secs(20);
        store.set_aside(&dead, &answering_set(&[alive]), t1, SetAsideStance::Refuse);
        assert_eq!(vec![(dead, t1)], marked_relayers_of(&store, &q));
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p));
        Ok(())
    }

    /// After a reinstatement that follows a give-up the ring keeps naming the relayer with the mark's instant, as a
    /// stance that refuses nothing; no pop changes it, and a second set-aside has a new instant.
    #[test]
    fn after_a_reinstatement_no_pop_names_the_relayer_and_a_second_set_aside_has_a_new_instant() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.admit(&p, 100);
        store.insert_surbs(
            p,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        let t0 = Instant::now();
        store.set_aside(&dead, &answering_set(&[alive]), t0, SetAsideStance::Refuse);
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p));

        store.unsilence_relayer(&dead);
        assert_eq!(
            vec![(dead, t0)],
            marked_relayers_of(&store, &p),
            "given up and reinstated: still named, with the instant of the mark"
        );
        // SURBs of the relayer arrive and are popped, as a late pass or a probe would.
        store.insert_surbs(
            p,
            vec![
                ([3u8; 8], surb_via(dead, TWO_HOP)?),
                ([4u8; 8], surb_via(dead, TWO_HOP)?),
                ([5u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert_eq!(vec![2, 3, 4, 5], {
            let mut ids = pop_ids(&store, p);
            ids.sort();
            ids
        });
        assert_eq!(
            vec![(dead, t0)],
            marked_relayers_of(&store, &p),
            "no pop changes the record"
        );

        store.insert_surbs(
            p,
            vec![
                ([6u8; 8], surb_via(dead, TWO_HOP)?),
                ([7u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        let t1 = t0 + Duration::from_secs(300);
        store.set_aside(&dead, &answering_set(&[alive]), t1, SetAsideStance::Refuse);
        assert_eq!(
            vec![(dead, t1)],
            marked_relayers_of(&store, &p),
            "a new set-aside, a new instant"
        );
        Ok(())
    }

    /// An invalidated relayer's discards, a retired admission and a ring that never held the relayer leave no mark.
    #[test]
    fn invalidation_and_retirement_leave_no_mark_and_the_marks_are_bounded_by_the_relayers_set_aside()
    -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let (p, invalid) = (HoprPseudonym::random(), HoprPseudonym::random());
        let token = store.admit(&p, 100);
        store.admit(&invalid, 100);
        store.invalidate_relayer(&HoprKeyIdent::from(9u32));
        store.insert_surbs(invalid, vec![([1u8; 8], surb_via(HoprKeyIdent::from(9u32), TWO_HOP)?)]);
        assert!(pop_ids(&store, invalid).is_empty());
        assert!(
            marked_relayers_of(&store, &invalid).is_empty(),
            "an invalidated relayer's discard marks nothing"
        );

        store.insert_surbs(
            p,
            vec![
                ([2u8; 8], surb_via(dead, TWO_HOP)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        store.set_aside(&dead, &answering_set(&[alive]), Instant::now(), SetAsideStance::Refuse);
        assert_eq!(1, marked_relayers_of(&store, &p).len());
        store.retire(&p, token);
        assert!(marked_relayers_of(&store, &p).is_empty(), "the mark goes with the ring");
        // Bounded by the marks themselves: at most one per relayer set aside, in the ring.
        Ok(())
    }

    /// Ring A holds the dead relayer's SURBs and a witness's, ring B only the dead relayer's (and a silent other's).
    /// The pass purges and marks A; B keeps everything, is not marked, and its pops discard nothing.
    #[test]
    fn a_ring_that_is_not_corroborated_keeps_using_the_relayer_while_a_corroborated_one_refuses_it()
    -> anyhow::Result<()> {
        let (dead, alive, other) = (
            HoprKeyIdent::from(1u32),
            HoprKeyIdent::from(2u32),
            HoprKeyIdent::from(3u32),
        );
        let store = MemorySurbStore::default();
        let (a, b) = (HoprPseudonym::random(), HoprPseudonym::random());
        store.admit(&a, 100);
        store.admit(&b, 100);
        store.insert_surbs(
            a,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        store.insert_surbs(
            b,
            vec![
                ([11u8; 8], surb_share(dead, 1)?),
                ([12u8; 8], surb_share(dead, 2)?),
                ([13u8; 8], surb_via(dead, TWO_HOP)?),
                ([14u8; 8], surb_via(dead, TWO_HOP)?),
                ([15u8; 8], surb_via(other, TWO_HOP)?),
            ],
        );

        let SetAsideOutcome::SetAside {
            purged,
            marked_rings,
            kept_rings,
            ..
        } = store.set_aside_relayer(&dead, &answering_set(&[alive]))
        else {
            anyhow::bail!("ring A is corroborated");
        };
        assert_eq!(vec![(a, DiscardedSurbs { shares: 0, plain: 1 })], purged);
        assert_eq!((1, 1), (marked_rings, kept_rings));
        assert!(store.is_relayer_silenced(&dead));

        // One pop on B hands out the first SURB (a share, through the dead relayer) and discards nothing.
        let found = store.find_surb(SurbMatcher::Pseudonym(b)).context("a SURB of B")?;
        assert_eq!(dead, found.surb.first_relayer);
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&b));
        assert_eq!(
            Some((1, 3)),
            store.tier_lens(&b),
            "B's counts are unchanged except for what was popped"
        );
        assert_eq!(vec![12, 13, 14, 15], {
            let mut ids = pop_ids(&store, b);
            ids.sort();
            ids
        });
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&b));
        // A refuses the relayer: what arrives there is booked and not handed out.
        store.insert_surbs(a, vec![([3u8; 8], surb_via(dead, TWO_HOP)?)]);
        assert_eq!(vec![2], pop_ids(&store, a));
        assert_eq!(DiscardedSurbs { shares: 0, plain: 1 }, store.take_discarded_surbs(&a));
        Ok(())
    }

    #[test]
    fn a_later_pass_marks_and_purges_a_ring_that_has_become_corroborated() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let (a, b) = (HoprPseudonym::random(), HoprPseudonym::random());
        for p in [a, b] {
            store.admit(&p, 100);
        }
        store.insert_surbs(
            a,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        store.insert_surbs(
            b,
            vec![([11u8; 8], surb_via(dead, TWO_HOP)?), ([12u8; 8], surb_share(dead, 1)?)],
        );
        let answering = answering_set(&[alive]);
        store.set_aside_relayer(&dead, &answering);
        assert_eq!(Some((1, 1)), store.tier_lens(&b));

        // B gets a SURB of the witness (the Session fills its ring): the next pass purges and marks it.
        store.insert_surbs(b, vec![([13u8; 8], surb_via(alive, TWO_HOP)?)]);
        let SetAsideOutcome::SetAside {
            purged,
            marked_rings,
            kept_rings,
            ..
        } = store.set_aside_relayer(&dead, &answering)
        else {
            anyhow::bail!("both rings are corroborated now");
        };
        assert_eq!(vec![(b, DiscardedSurbs { shares: 1, plain: 1 })], purged);
        assert_eq!((2, 0), (marked_rings, kept_rings));
        assert_eq!(Some((0, 1)), store.tier_lens(&b));
        // A pass that finds nothing new purges nothing.
        let SetAsideOutcome::SetAside { purged, .. } = store.set_aside_relayer(&dead, &answering) else {
            anyhow::bail!("still marked");
        };
        assert!(purged.is_empty());
        Ok(())
    }

    /// A pass never clears a mark: a stale witness says nothing about the ring. The relayer's SURBs still in the ring
    /// stay and are refused at pop; the outcome still says the ring is marked.
    #[test]
    fn a_pass_that_finds_no_witness_keeps_the_mark_of_a_marked_ring_and_leaves_an_unmarked_one_unmarked()
    -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let (marked, unmarked) = (HoprPseudonym::random(), HoprPseudonym::random());
        store.admit(&marked, 100);
        store.admit(&unmarked, 100);
        store.insert_surbs(
            marked,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        store.set_aside_relayer(&dead, &answering_set(&[alive]));
        store.insert_surbs(marked, vec![([3u8; 8], surb_via(dead, TWO_HOP)?)]);
        store.insert_surbs(unmarked, vec![([11u8; 8], surb_via(dead, TWO_HOP)?)]);

        // The witness is not fresh at this pass.
        let SetAsideOutcome::SetAside {
            purged,
            marked_rings,
            kept_rings,
            ..
        } = store.set_aside_relayer(&dead, &answering_set(&[]))
        else {
            anyhow::bail!("the first ring is still marked");
        };
        assert!(purged.is_empty());
        assert_eq!((1, 1), (marked_rings, kept_rings));
        assert_eq!(Some((0, 2)), store.tier_lens(&marked), "kept");
        assert_eq!(vec![2], pop_ids(&store, marked), "and still refused at pop");
        assert_eq!(
            DiscardedSurbs { shares: 0, plain: 1 },
            store.take_discarded_surbs(&marked)
        );
        assert_eq!(vec![11], pop_ids(&store, unmarked), "the unmarked ring uses it");
        // Nothing marked at all: the outcome is Uncorroborated.
        store.unsilence_relayer(&dead);
        store.insert_surbs(marked, vec![([4u8; 8], surb_via(dead, TWO_HOP)?)]);
        assert_eq!(
            SetAsideOutcome::Uncorroborated { stock_rings: 1 },
            store.set_aside_relayer(&dead, &answering_set(&[]))
        );
        Ok(())
    }

    /// A fold between the passes (see the note on `admit`): the pass finds no admitted ring, `admit` folds the
    /// quarantine ring into a new one, and the pass then finds the quarantine ring gone: nothing is purged or
    /// booked and the admitted ring is unmarked. The next pass marks and purges it, once.
    #[test]
    fn a_fold_between_the_two_passes_loses_nothing_and_the_next_pass_purges_once() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_share(dead, 1)?),
                ([2u8; 8], surb_via(dead, TWO_HOP)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        let witnesses = HashSet::from([alive]);
        let scan = |ring: &SurbRingBuffer<HoprSurb>| {
            ring.set_aside_scan(
                &dead,
                Instant::now(),
                SetAsideStance::Refuse,
                |surb| is_through(surb, &dead),
                |surb| is_through_any(surb, &witnesses),
            )
        };

        // The admitted pass: no admitted ring yet. The quarantine pass has taken its clone of the ring.
        assert_eq!(0, store.admitted_surbs_per_pseudonym.iter().count());
        let clone = store.quarantine_surbs.get(&pseudonym).context("quarantine ring")?;
        // The fold.
        store.admit(&pseudonym, 100);
        assert!(store.quarantine_surbs.get(&pseudonym).is_none());
        // The quarantine pass resumes on its clone: nothing is left in it.
        assert!(matches!(scan(&clone), RingScan::NoStock { marked: false }));
        assert!(!store.is_relayer_silenced(&dead));
        let admitted = store
            .admitted_surbs_per_pseudonym
            .get(&pseudonym)
            .context("admitted ring")?
            .ring;
        assert!(!admitted.marks().refuses(&dead), "the admitted ring is unmarked");
        assert_eq!(Some((1, 2)), store.tier_lens(&pseudonym), "nothing was purged");
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&pseudonym),
            "nor booked"
        );

        // The next pass.
        let SetAsideOutcome::SetAside { purged, .. } = store.set_aside_relayer(&dead, &witnesses.clone()) else {
            anyhow::bail!("the admitted ring is corroborated");
        };
        assert_eq!(vec![(pseudonym, DiscardedSurbs { shares: 1, plain: 1 })], purged);
        assert!(admitted.marks().refuses(&dead));
        let SetAsideOutcome::SetAside { purged, .. } = store.set_aside_relayer(&dead, &witnesses) else {
            anyhow::bail!("still marked");
        };
        assert!(purged.is_empty(), "booked once");
        Ok(())
    }

    /// The other order: the fold reads the quarantine ring's marks, then a pass marks and purges that ring. The ring
    /// the SURBs go into is unmarked, and the next pass marks it without purging or booking again.
    #[test]
    fn a_mark_landing_after_the_fold_read_the_marks_is_set_right_by_the_next_pass() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let witnesses = HashSet::from([alive]);
        let quarantine = SurbRingBuffer::<HoprSurb>::new(100);
        quarantine.push(
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
            0,
        );
        let target = SurbRingBuffer::<HoprSurb>::new(100);
        let scan = |ring: &SurbRingBuffer<HoprSurb>| {
            ring.set_aside_scan(
                &dead,
                Instant::now(),
                SetAsideStance::Refuse,
                |surb| is_through(surb, &dead),
                |surb| is_through_any(surb, &witnesses),
            )
        };

        // The fold reads the marks (none), a pass marks and purges the quarantine ring, the fold takes what is left.
        target.merge_marks(&quarantine.marks(), |_, stance| Some(*stance), is_through);
        let RingScan::Purged(first) = scan(&quarantine) else {
            anyhow::bail!("the quarantine ring is corroborated");
        };
        assert_eq!(DiscardedSurbs { shares: 0, plain: 1 }, first);
        let (generation, held) = quarantine.take_all();
        target.push(held, generation.unwrap_or(0));
        assert!(!target.marks().refuses(&dead), "the mark did not come along");

        // The next pass finds the target corroborated and no SURB of the relayer to purge: it marks, and counts nothing
        // again.
        target.push(vec![([3u8; 8], surb_via(dead, TWO_HOP)?)], 0);
        let RingScan::Purged(second) = scan(&target) else {
            anyhow::bail!("the target ring is corroborated");
        };
        assert_eq!(
            DiscardedSurbs { shares: 0, plain: 1 },
            second,
            "only what arrived since"
        );
        assert!(target.marks().refuses(&dead));
        Ok(())
    }

    #[test]
    fn unsilencing_clears_the_mark_of_every_ring() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let (admitted, quarantined) = (HoprPseudonym::random(), HoprPseudonym::random());
        store.admit(&admitted, 100);
        for p in [admitted, quarantined] {
            store.insert_surbs(
                p,
                vec![
                    ([1u8; 8], surb_via(dead, TWO_HOP)?),
                    ([2u8; 8], surb_via(alive, TWO_HOP)?),
                ],
            );
        }
        let SetAsideOutcome::SetAside { marked_rings, .. } = store.set_aside_relayer(&dead, &answering_set(&[alive]))
        else {
            anyhow::bail!("corroborated");
        };
        assert_eq!(2, marked_rings);
        store.unsilence_relayer(&dead);
        assert!(!store.is_relayer_silenced(&dead));
        for p in [admitted, quarantined] {
            store.insert_surbs(p, vec![([3u8; 8], surb_via(dead, TWO_HOP)?)]);
            assert_eq!(vec![2, 3], pop_ids(&store, p));
            assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&p));
        }
        Ok(())
    }

    #[test]
    fn an_invalidated_relayer_is_no_witness() -> anyhow::Result<()> {
        let (dead, closed) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(closed, TWO_HOP)?),
            ],
        );
        store.invalidate_relayer(&closed);
        assert_eq!(
            SetAsideOutcome::Uncorroborated { stock_rings: 1 },
            store.set_aside_relayer(&dead, &answering_set(&[closed]))
        );
        assert_eq!(Some((0, 2)), store.tier_lens(&pseudonym));
        Ok(())
    }

    #[test]
    fn a_generation_bump_that_clears_a_ring_keeps_its_marks() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        store.set_aside_relayer(&dead, &answering_set(&[alive]));

        // A newer generation replaces everything the ring holds.
        store.insert_surbs(
            pseudonym,
            vec![
                ([5u8; 8], surb_gen(dead, TWO_HOP, 1)?),
                ([6u8; 8], surb_gen(alive, TWO_HOP, 1)?),
            ],
        );
        assert_eq!(
            vec![6],
            pop_ids(&store, pseudonym),
            "the relayer is still refused in this ring"
        );
        Ok(())
    }

    #[test]
    fn a_second_silence_after_a_reinstatement_books_only_the_new_arrivals() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert_eq!(1, store.silence_relayer(&dead)[0].1.total());
        store.unsilence_relayer(&dead);

        store.insert_surbs(
            pseudonym,
            vec![
                ([3u8; 8], surb_via(dead, TWO_HOP)?),
                ([4u8; 8], surb_share(dead, 1)?),
                ([5u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        let second = store.silence_relayer(&dead);
        assert_eq!(vec![(pseudonym, DiscardedSurbs { shares: 1, plain: 1 })], second);
        assert_eq!(2, store.tier_lens(&pseudonym).map(|(s, p)| s + p).unwrap_or(0));
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&pseudonym));
        Ok(())
    }

    #[test]
    fn the_eviction_summary_should_count_silenced_apart_and_warn_on_a_silenced_share() -> anyhow::Result<()> {
        let stats = eviction_stats(10);
        let t0 = Instant::now();
        stats.record_silenced_at(EvictedCache::RingShare, 1, t0);
        stats.record_silenced_at(EvictedCache::RingPlain, 3, t0);
        assert!(stats.record_silenced_at(EvictedCache::RingPlain, 0, t0).is_none());

        let report = stats
            .record_at(EvictedCache::SurbRing, RemovalCause::Explicit, t0 + REPORT_INTERVAL)
            .context("the interval has elapsed, so a report is due")?;
        assert_eq!(
            EvictionCounts {
                silenced: 3,
                ..Default::default()
            },
            report.counts(EvictedCache::RingPlain)
        );
        assert!(report.exceeds_threshold(EvictedCache::RingShare));
        assert!(!report.exceeds_threshold(EvictedCache::RingPlain));
        Ok(())
    }

    // ---- the hold ----

    /// What a pass at `now` with the given stance and witnesses did, through the real store.
    fn pass(
        store: &MemorySurbStore,
        relayer: HoprKeyIdent,
        witnesses: &[HoprKeyIdent],
        now: Instant,
        stance: SetAsideStance,
    ) -> SetAsideOutcome {
        store.set_aside(&relayer, &answering_set(witnesses), now, stance)
    }

    fn counts(outcome: &[(HoprPseudonym, DiscardedSurbs)], pseudonym: &HoprPseudonym) -> DiscardedSurbs {
        outcome
            .iter()
            .find(|(p, _)| p == pseudonym)
            .map(|(_, d)| *d)
            .unwrap_or_default()
    }

    /// A ring with the dead relayer's SURBs (a share, a plain) and a healthy relayer's.
    fn ring_with_dead_and_alive(
        dead: HoprKeyIdent,
        alive: HoprKeyIdent,
    ) -> anyhow::Result<(MemorySurbStore, HoprPseudonym)> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.admit(&pseudonym, 100);
        store.insert_surbs(
            pseudonym,
            vec![
                ([1u8; 8], surb_share(dead, 1)?),
                ([2u8; 8], surb_via(dead, TWO_HOP)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
                ([4u8; 8], surb_share(alive, 2)?),
            ],
        );
        Ok((store, pseudonym))
    }

    #[test]
    fn a_hold_pass_moves_the_relayers_surbs_aside_and_books_nothing() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        let t0 = Instant::now();
        let SetAsideOutcome::SetAside {
            purged,
            held,
            marked_rings,
            kept_rings,
        } = pass(&store, dead, &[alive], t0, SetAsideStance::Hold)
        else {
            anyhow::bail!("the ring is corroborated");
        };
        assert!(purged.is_empty(), "nothing is purged");
        assert_eq!(DiscardedSurbs { shares: 1, plain: 1 }, counts(&held, &p));
        assert_eq!((1, 0), (marked_rings, kept_rings));
        assert_eq!(
            Some((1, 1)),
            store.tier_lens(&p),
            "the tiers keep the healthy relayer's"
        );
        assert_eq!(Some((1, 1)), store.held_lens(&p));
        assert_eq!(4, store.surbs_held(), "held SURBs are still held");
        assert_eq!(
            0,
            silenced_counts(&store, EvictedCache::RingShare) + silenced_counts(&store, EvictedCache::RingPlain)
        );
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&p));
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p));
        assert!(store.is_relayer_silenced(&dead));

        // A pass again keeps the instant and moves nothing.
        let SetAsideOutcome::SetAside { held, .. } = pass(
            &store,
            dead,
            &[alive],
            t0 + Duration::from_secs(5),
            SetAsideStance::Hold,
        ) else {
            anyhow::bail!("still corroborated");
        };
        assert!(held.is_empty());
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p));
        Ok(())
    }

    #[test]
    fn pushes_during_the_hold_go_aside_and_pops_use_them_only_as_a_last_resort() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold);
        store.insert_surbs(
            p,
            vec![
                ([5u8; 8], surb_via(dead, TWO_HOP)?),
                ([6u8; 8], surb_share(dead, 3)?),
                ([7u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        assert_eq!(
            Some((1, 2)),
            store.tier_lens(&p),
            "the healthy relayer's SURBs are in the tiers"
        );
        assert_eq!(Some((2, 2)), store.held_lens(&p), "the dead relayer's are kept aside");
        // The tiers first (shares before plain), then the held ones: shares before plain, oldest first.
        assert_eq!(vec![4, 3, 7, 1, 6, 2, 5], pop_ids(&store, p));
        assert_eq!(
            DiscardedSurbs::default(),
            store.take_discarded_surbs(&p),
            "a last-resort pop is a pop, nothing is discarded"
        );
        Ok(())
    }

    /// SURBs of three relayers arrive interleaved, one relayer is held, some SURBs are popped, more arrive during the
    /// hold and the relayer is taken back: popping everything gives what is left in arrival order, share-bearing
    /// first. A hold never moves a SURB past another.
    #[test]
    fn taking_the_relayer_back_restores_the_arrival_order_in_both_tiers() -> anyhow::Result<()> {
        let relayers = [
            HoprKeyIdent::from(1u32),
            HoprKeyIdent::from(2u32),
            HoprKeyIdent::from(3u32),
        ];
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.admit(&p, 200);
        // What arrives, in order: (id, relayer index, carries a share).
        let batch = |range: std::ops::Range<u8>| -> Vec<(u8, usize, bool)> {
            range.map(|n| (n, n as usize % 3, n % 4 < 2)).collect()
        };
        let push = |entries: &[(u8, usize, bool)]| -> anyhow::Result<()> {
            let surbs = entries
                .iter()
                .map(|(n, r, share)| {
                    Ok((
                        [*n; 8],
                        if *share {
                            surb_share(relayers[*r], *n as u32)?
                        } else {
                            surb_via(relayers[*r], TWO_HOP)?
                        },
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            store.insert_surbs(p, surbs);
            Ok(())
        };
        let first = batch(1..25);
        push(&first)?;
        // Relayer 1 is held (witnesses: relayers 0 and 2).
        pass(
            &store,
            relayers[1],
            &[relayers[0], relayers[2]],
            Instant::now(),
            SetAsideStance::Hold,
        );
        let mut popped = Vec::new();
        for _ in 0..5 {
            popped.push(
                store
                    .find_surb(SurbMatcher::Pseudonym(p))
                    .context("a SURB")?
                    .sender_id
                    .surb_id()[0],
            );
        }
        let second = batch(25..49);
        push(&second)?;
        assert_eq!(0, store.take_discarded_surbs(&p).total());
        let returned = store.unsilence_relayer(&relayers[1]);
        let back: usize = returned.iter().map(|r| r.counts.total()).sum();
        assert_eq!(
            first
                .iter()
                .chain(&second)
                .filter(|(n, r, _)| *r == 1 && !popped.contains(n))
                .count(),
            back
        );
        assert_eq!(Some((0, 0)), store.held_lens(&p));

        // What would be left without the hold, in the order a pop gives it: shares by arrival, then plain by arrival.
        let all: Vec<_> = first
            .iter()
            .chain(&second)
            .filter(|(n, ..)| !popped.contains(n))
            .collect();
        let expected: Vec<u8> = all
            .iter()
            .filter(|(_, _, share)| *share)
            .chain(all.iter().filter(|(_, _, share)| !*share))
            .map(|(n, ..)| *n)
            .collect();
        assert_eq!(expected, pop_ids(&store, p));
        Ok(())
    }

    #[test]
    fn a_refuse_pass_after_a_hold_drops_what_was_held_and_what_came_later_keeps_the_instant_and_books_once()
    -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        let t0 = Instant::now();
        pass(&store, dead, &[alive], t0, SetAsideStance::Hold);
        store.insert_surbs(p, vec![([5u8; 8], surb_via(dead, TWO_HOP)?)]);

        let t1 = t0 + Duration::from_secs(10);
        let SetAsideOutcome::SetAside { purged, held, .. } = pass(&store, dead, &[alive], t1, SetAsideStance::Refuse)
        else {
            anyhow::bail!("corroborated");
        };
        assert!(held.is_empty());
        assert_eq!(
            DiscardedSurbs { shares: 1, plain: 2 },
            counts(&purged, &p),
            "held and later arrivals"
        );
        assert_eq!(Some((0, 0)), store.held_lens(&p));
        assert_eq!(Some((1, 1)), store.tier_lens(&p));
        assert_eq!(
            vec![(dead, t0)],
            marked_relayers_of(&store, &p),
            "the instant of the hold is kept"
        );
        assert_eq!(1, silenced_counts(&store, EvictedCache::RingShare));
        assert_eq!(2, silenced_counts(&store, EvictedCache::RingPlain));

        // A second refuse pass finds nothing more; SURBs that arrive are refused at pop and booked once there.
        let SetAsideOutcome::SetAside { purged, .. } = pass(&store, dead, &[alive], t1, SetAsideStance::Refuse) else {
            anyhow::bail!("still marked");
        };
        assert!(purged.is_empty());
        store.insert_surbs(p, vec![([6u8; 8], surb_via(dead, TWO_HOP)?)]);
        assert_eq!(vec![4, 3], pop_ids(&store, p));
        assert_eq!(DiscardedSurbs { shares: 0, plain: 1 }, store.take_discarded_surbs(&p));
        Ok(())
    }

    /// At the give-up the ring is not corroborated any more: it stays held, with what it holds, and a later pass that
    /// finds a witness gives it up.
    #[test]
    fn a_ring_that_is_not_corroborated_at_the_give_up_stays_held_and_is_given_up_later() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        let t0 = Instant::now();
        pass(&store, dead, &[alive], t0, SetAsideStance::Hold);
        let SetAsideOutcome::SetAside {
            purged, marked_rings, ..
        } = pass(&store, dead, &[], t0 + Duration::from_secs(10), SetAsideStance::Refuse)
        else {
            anyhow::bail!("the ring is still marked");
        };
        assert!(purged.is_empty());
        assert_eq!(1, marked_rings);
        assert_eq!(Some((1, 1)), store.held_lens(&p), "still held");
        let SetAsideOutcome::SetAside { purged, .. } = pass(
            &store,
            dead,
            &[alive],
            t0 + Duration::from_secs(20),
            SetAsideStance::Refuse,
        ) else {
            anyhow::bail!("corroborated again");
        };
        assert_eq!(DiscardedSurbs { shares: 1, plain: 1 }, counts(&purged, &p));
        assert_eq!(Some((0, 0)), store.held_lens(&p));
        Ok(())
    }

    /// After a give-up and a reinstatement the ring still names the relayer with the mark's instant and refuses
    /// nothing; a new set-aside replaces the naming with a new instant. A hold that is taken back leaves nothing.
    #[test]
    fn after_a_give_up_and_a_reinstatement_the_ring_names_the_relayer_and_refuses_nothing() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        let t0 = Instant::now();
        pass(&store, dead, &[alive], t0, SetAsideStance::Hold);
        pass(
            &store,
            dead,
            &[alive],
            t0 + Duration::from_secs(10),
            SetAsideStance::Refuse,
        );
        assert!(store.unsilence_relayer(&dead).is_empty(), "nothing was held to go back");
        assert_eq!(
            vec![(dead, t0)],
            marked_relayers_of(&store, &p),
            "named, with the instant of the hold"
        );
        store.insert_surbs(p, vec![([5u8; 8], surb_via(dead, TWO_HOP)?)]);
        assert_eq!(vec![4, 3, 5], pop_ids(&store, p), "nothing is refused or held");
        assert_eq!(DiscardedSurbs::default(), store.take_discarded_surbs(&p));

        let t1 = t0 + Duration::from_secs(60);
        store.insert_surbs(
            p,
            vec![
                ([6u8; 8], surb_via(dead, TWO_HOP)?),
                ([7u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        pass(&store, dead, &[alive], t1, SetAsideStance::Hold);
        assert_eq!(
            vec![(dead, t1)],
            marked_relayers_of(&store, &p),
            "a new set-aside, a new instant"
        );
        assert_eq!(Some((0, 1)), store.held_lens(&p));
        // Taken back from a hold: the naming goes too.
        let returned = store.unsilence_relayer(&dead);
        assert_eq!(1, returned.len());
        assert_eq!((p, t1), (returned[0].pseudonym, returned[0].since));
        assert_eq!(DiscardedSurbs { shares: 0, plain: 1 }, returned[0].counts);
        assert!(marked_relayers_of(&store, &p).is_empty());
        Ok(())
    }

    #[test]
    fn a_generation_bump_clears_what_is_held_and_keeps_the_mark() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold);
        let outcome = store.insert_surbs(
            p,
            vec![
                ([5u8; 8], surb_gen(dead, TWO_HOP, 1)?),
                ([6u8; 8], surb_gen(alive, TWO_HOP, 1)?),
            ],
        );
        assert_eq!(
            4, outcome.superseded,
            "the held SURBs are superseded like the rest, counted once"
        );
        assert_eq!(Some((0, 1)), store.tier_lens(&p));
        assert_eq!(
            Some((0, 1)),
            store.held_lens(&p),
            "the one of the new generation is held: the mark stayed"
        );
        assert_eq!(vec![6, 5], pop_ids(&store, p));
        Ok(())
    }

    #[test]
    fn overflow_evicts_held_surbs_before_tier_surbs_of_the_same_class() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let ring = SurbRingBuffer::<HoprSurb>::new(5);
        ring.push(
            vec![
                ([1u8; 8], surb_via(alive, TWO_HOP)?),
                ([2u8; 8], surb_via(dead, TWO_HOP)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
                ([4u8; 8], surb_share(dead, 1)?),
                ([5u8; 8], surb_share(alive, 2)?),
            ],
            0,
        );
        let witnesses = HashSet::from([alive]);
        assert!(matches!(
            ring.set_aside_scan(
                &dead,
                Instant::now(),
                SetAsideStance::Hold,
                |surb| is_through(surb, &dead),
                |surb| is_through_any(surb, &witnesses),
            ),
            RingScan::Held(DiscardedSurbs { shares: 1, plain: 1 })
        ));
        // Full. A plain newcomer evicts the oldest held plain SURB (2), not the oldest plain one in the tiers (1).
        let out = ring.push(vec![([6u8; 8], surb_via(alive, TWO_HOP)?)], 0);
        assert_eq!(1, out.evicted);
        assert_eq!(
            ((1, 3), (1, 0)),
            (ring.tier_lens(), ring.held_lens()),
            "the held plain SURB went"
        );
        // Nothing plain is held now: the next newcomer costs the oldest plain SURB of the tiers (1).
        ring.push(vec![([7u8; 8], surb_via(alive, TWO_HOP)?)], 0);
        assert_eq!(((1, 3), (1, 0)), (ring.tier_lens(), ring.held_lens()));
        let mut order = Vec::new();
        while let Some(popped) = ring.pop_next_valid(|_, _| true) {
            order.push(popped.id[0]);
        }
        assert_eq!(
            vec![5, 3, 6, 7, 4],
            order,
            "1 and 2 are gone; the held share comes last"
        );
        // A share newcomer, no plain SURB: the oldest share evicted is the held one.
        let ring = SurbRingBuffer::<HoprSurb>::new(2);
        ring.push(
            vec![([1u8; 8], surb_share(dead, 1)?), ([2u8; 8], surb_share(alive, 2)?)],
            0,
        );
        ring.set_aside_scan(
            &dead,
            Instant::now(),
            SetAsideStance::Hold,
            |surb| is_through(surb, &dead),
            |surb| is_through_any(surb, &witnesses),
        );
        let out = ring.push(vec![([3u8; 8], surb_share(alive, 3)?)], 0);
        assert_eq!((1, 1), (out.evicted, out.evicted_shares));
        assert_eq!(((2, 0), (0, 0)), (ring.tier_lens(), ring.held_lens()));
        Ok(())
    }

    #[test]
    fn promotion_carries_the_held_surbs_and_the_mark() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.insert_surbs(
            p,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_share(dead, 1)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        let t0 = Instant::now();
        pass(&store, dead, &[alive], t0, SetAsideStance::Hold);
        assert_eq!(Some((1, 1)), store.held_lens(&p));

        store.admit(&p, 100);
        assert!(store.quarantine_surbs.get(&p).is_none());
        assert_eq!(Some((0, 1)), store.tier_lens(&p));
        assert_eq!(
            Some((1, 1)),
            store.held_lens(&p),
            "the held SURBs are held in the admitted ring"
        );
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p));
        // And are given back there.
        let returned = store.unsilence_relayer(&dead);
        assert_eq!(1, returned.len());
        assert_eq!(Some((1, 2)), store.tier_lens(&p));
        Ok(())
    }

    /// An `admit` of an unmarked quarantine ring does not wait for the take-back walk that holds the list.
    #[test]
    fn a_promotion_without_marks_does_not_wait_for_a_take_back() -> anyhow::Result<()> {
        let store = MemorySurbStore::default();
        let pseudonym = HoprPseudonym::random();
        store.insert_surbs(
            pseudonym,
            vec![([1u8; 8], surb_via(HoprKeyIdent::from(1u32), TWO_HOP)?)],
        );

        // A take-back walk holds this lock for its whole length.
        let walk = store.silenced_relayers.write();
        let (done, admitted) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                store.admit(&pseudonym, 100);
                let _ = done.send(());
            });
            let finished = admitted.recv_timeout(Duration::from_secs(10));
            drop(walk);
            assert!(
                finished.is_ok(),
                "an unmarked quarantine ring must not wait for the walk"
            );
        });
        assert_eq!(vec![1], pop_ids(&store, pseudonym));
        Ok(())
    }

    /// A promotion races a reinstatement: the promotion has taken the quarantine ring out of its cache, the
    /// reinstatement walks the rings and misses it. The reinstatement left the node-wide list first, so the
    /// promotion merges no hold for the relayer and pushes the held SURBs it carries into the tiers.
    #[test]
    fn a_reinstatement_between_the_take_and_the_merge_of_a_promotion_leaves_no_mark() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.insert_surbs(
            p,
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([3u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold);

        // The admitted ring is in the cache before the fold takes the quarantine ring.
        store.admit(&p, 100);
        // `admit` folded it already; build the race on a fresh pseudonym instead, by hand.
        let q = HoprPseudonym::random();
        store.insert_surbs(
            q,
            vec![
                ([11u8; 8], surb_via(dead, TWO_HOP)?),
                ([13u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold);
        let admitted = AdmittedRing::new(SurbRingBuffer::new(100), 1);
        store.admitted_surbs_per_pseudonym.insert(q, admitted.clone());
        let taken = store.take_quarantine_ring(&q).context("the quarantine ring")?;
        // The reinstatement walks the rings: the admitted one is empty, the quarantine ring is not in any cache.
        store.unsilence_relayer(&dead);
        // The promotion resumes.
        store.fold_taken_into(taken, &admitted.ring);
        assert!(
            !admitted.ring.marks().refuses(&dead) && !admitted.ring.marks().holds(&dead),
            "no mark"
        );
        assert_eq!(
            Some((0, 2)),
            store.tier_lens(&q),
            "the held SURB went back into the tiers"
        );
        assert_eq!(Some((0, 0)), store.held_lens(&q));
        Ok(())
    }

    /// The same race with a refusal: the merge keeps the name of the purged relayer, as the sweep would, and refuses
    /// nothing.
    #[test]
    fn a_reinstatement_between_the_take_and_the_merge_of_a_promotion_keeps_naming_a_purged_relayer()
    -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let q = HoprPseudonym::random();
        store.insert_surbs(
            q,
            vec![
                ([11u8; 8], surb_via(dead, TWO_HOP)?),
                ([13u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        let t0 = Instant::now();
        pass(&store, dead, &[alive], t0, SetAsideStance::Refuse);
        let admitted = AdmittedRing::new(SurbRingBuffer::new(100), 1);
        store.admitted_surbs_per_pseudonym.insert(q, admitted.clone());
        let taken = store.take_quarantine_ring(&q).context("the quarantine ring")?;
        store.unsilence_relayer(&dead);
        store.fold_taken_into(taken, &admitted.ring);

        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &q));
        store.insert_surbs(q, vec![([15u8; 8], surb_via(dead, TWO_HOP)?)]);
        assert_eq!(vec![13, 15], pop_ids(&store, q), "the name refuses nothing");
        store.sweep_stale_marks(t0 + NAMED_FOR + Duration::from_secs(1));
        assert!(marked_relayers_of(&store, &q).is_empty());
        Ok(())
    }

    /// And in the other order: the promotion merged first, the reinstatement walks the admitted ring afterwards.
    #[test]
    fn a_reinstatement_after_the_merge_of_a_promotion_clears_the_merged_mark_and_returns_the_held_surbs()
    -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let q = HoprPseudonym::random();
        store.insert_surbs(
            q,
            vec![
                ([11u8; 8], surb_via(dead, TWO_HOP)?),
                ([13u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold);
        let admitted = AdmittedRing::new(SurbRingBuffer::new(100), 1);
        store.admitted_surbs_per_pseudonym.insert(q, admitted.clone());
        let taken = store.take_quarantine_ring(&q).context("the quarantine ring")?;
        store.fold_taken_into(taken, &admitted.ring);
        assert!(admitted.ring.marks().holds(&dead));
        store.unsilence_relayer(&dead);
        assert!(admitted.ring.marks().is_empty());
        assert_eq!((Some((0, 2)), Some((0, 0))), (store.tier_lens(&q), store.held_lens(&q)));
        Ok(())
    }

    /// The second line of defence: a mark whose relayer is not in the node-wide list is cleared by the sweep, and its
    /// held SURBs go back; a naming-only stance older than two minutes is forgotten.
    #[test]
    fn the_sweep_clears_a_stale_mark_returns_its_held_surbs_and_forgets_old_names() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        let t0 = Instant::now();
        pass(&store, dead, &[alive], t0, SetAsideStance::Hold);
        // A live mark is left alone.
        assert!(store.sweep_stale_marks(t0 + Duration::from_secs(1)).is_empty());
        assert_eq!(Some((1, 1)), store.held_lens(&p));
        // The relayer leaves the list behind the mark's back.
        store.silenced_relayers.write().remove(&dead);
        let returned = store.sweep_stale_marks(t0 + Duration::from_secs(2));
        assert_eq!(1, returned.len());
        assert_eq!(DiscardedSurbs { shares: 1, plain: 1 }, returned[0].counts);
        assert_eq!((p, t0), (returned[0].pseudonym, returned[0].since));
        assert!(marked_relayers_of(&store, &p).is_empty());
        assert_eq!(Some((0, 0)), store.held_lens(&p));
        assert_eq!(Some((2, 2)), store.tier_lens(&p));

        // A name lasts two minutes from the mark.
        pass(&store, dead, &[alive], t0, SetAsideStance::Refuse);
        store.unsilence_relayer(&dead);
        assert_eq!(vec![(dead, t0)], marked_relayers_of(&store, &p));
        store.sweep_stale_marks(t0 + Duration::from_secs(120));
        assert_eq!(1, marked_relayers_of(&store, &p).len());
        store.sweep_stale_marks(t0 + Duration::from_secs(121));
        assert!(marked_relayers_of(&store, &p).is_empty());
        Ok(())
    }

    /// Every SURB is counted exactly once, when it leaves the store: pushed, held, overflowed, superseded, popped,
    /// purged by the give-up, or still there.
    #[test]
    fn every_surb_is_counted_once_when_it_leaves_the_store() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.admit(&p, 100);
        let ring = store.admitted_surbs_per_pseudonym.get(&p).context("ring")?.ring;
        let mut pushed = 0usize;
        let mut push = |ids: std::ops::Range<u8>, via_dead: bool| -> anyhow::Result<SurbInsertOutcome> {
            let surbs = ids
                .map(|n| {
                    Ok((
                        [n; 8],
                        surb_via(if via_dead && n % 2 == 0 { dead } else { alive }, TWO_HOP)?,
                    ))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            pushed += surbs.len();
            Ok(store.insert_surbs(p, surbs))
        };
        let mut left = 0usize;
        left += push(1..21, true)?.evicted;
        let SetAsideOutcome::SetAside { held, .. } = pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold)
        else {
            anyhow::bail!("corroborated");
        };
        assert_eq!(10, counts(&held, &p).total(), "moved, not lost");
        assert_eq!(20, store.surbs_held());
        left += push(21..31, true)?.evicted;
        // Pops in the tiers.
        for _ in 0..4 {
            store.find_surb(SurbMatcher::Pseudonym(p)).context("a SURB")?;
            left += 1;
        }
        // Give-up.
        let SetAsideOutcome::SetAside { purged, .. } =
            pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Refuse)
        else {
            anyhow::bail!("corroborated");
        };
        left += counts(&purged, &p).total();
        assert_eq!(
            15,
            counts(&purged, &p).total(),
            "10 held and 5 that arrived during the hold"
        );
        // A newer generation clears the rest.
        let superseded = store
            .insert_surbs(p, vec![([40u8; 8], surb_gen(alive, TWO_HOP, 1)?)])
            .superseded;
        left += superseded;
        assert_eq!(pushed, left);
        assert_eq!(1, ring.len());
        Ok(())
    }

    /// `remaining` is what a reply can use, the two tiers: held SURBs count towards the capacity, not towards the
    /// distress and out-of-SURBs signals.
    #[test]
    fn remaining_counts_the_tiers_and_not_the_held_surbs() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let p = HoprPseudonym::random();
        store.admit(&p, 100);
        store.insert_surbs(
            p,
            (1..=10u8)
                .map(|n| Ok(([n; 8], surb_via(if n % 5 == 0 { dead } else { alive }, TWO_HOP)?)))
                .collect::<anyhow::Result<Vec<_>>>()?,
        );
        pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold);
        assert_eq!(Some((0, 2)), store.held_lens(&p), "a fifth is held");
        // 8 usable: the pop reports what is usable after it.
        let first = store.find_surb(SurbMatcher::Pseudonym(p)).context("a SURB")?;
        assert_eq!(7, first.remaining);
        for expected in (0..7).rev() {
            assert_eq!(
                expected,
                store.find_surb(SurbMatcher::Pseudonym(p)).context("a SURB")?.remaining
            );
        }
        // Only held SURBs are left: the last-resort pops report nothing left, down to the last held one.
        for _ in 0..2 {
            assert_eq!(
                0,
                store
                    .find_surb(SurbMatcher::Pseudonym(p))
                    .context("a held SURB")?
                    .remaining
            );
        }
        assert!(store.find_surb(SurbMatcher::Pseudonym(p)).is_none());
        Ok(())
    }

    /// A promotion that merges a Hold mark into an admitted ring with its own SURBs through the relayer moves them
    /// aside as a hold pass would: no pop hands one out while others are there, and the take-back returns them all
    /// in order.
    #[test]
    fn a_hold_merged_by_a_promotion_holds_the_admitted_rings_own_surbs_through_the_relayer() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let store = MemorySurbStore::default();
        let q = HoprPseudonym::random();
        store.insert_surbs(
            q,
            vec![
                ([11u8; 8], surb_via(dead, TWO_HOP)?),
                ([13u8; 8], surb_via(alive, TWO_HOP)?),
            ],
        );
        pass(&store, dead, &[alive], Instant::now(), SetAsideStance::Hold);
        // The admitted ring has SURBs through the relayer of its own, and no mark.
        let admitted = AdmittedRing::new(SurbRingBuffer::new(100), 1);
        admitted.ring.push(
            vec![
                ([1u8; 8], surb_via(dead, TWO_HOP)?),
                ([2u8; 8], surb_via(alive, TWO_HOP)?),
            ],
            0,
        );
        store.admitted_surbs_per_pseudonym.insert(q, admitted.clone());
        let taken = store.take_quarantine_ring(&q).context("the quarantine ring")?;
        store.fold_taken_into(taken, &admitted.ring);

        assert!(admitted.ring.marks().holds(&dead));
        assert_eq!(
            ((0, 2), (0, 2)),
            (admitted.ring.tier_lens(), admitted.ring.held_lens()),
            "both of R's SURBs aside"
        );
        // No pop hands out a SURB through R while others are there.
        assert_eq!(
            2,
            store
                .find_surb(SurbMatcher::Pseudonym(q))
                .context("a SURB")?
                .sender_id
                .surb_id()[0]
        );
        assert_eq!(
            13,
            store
                .find_surb(SurbMatcher::Pseudonym(q))
                .context("a SURB")?
                .sender_id
                .surb_id()[0]
        );
        // The take-back returns them all, the ring's own first (a promotion re-stamps what it moves).
        store.insert_surbs(q, vec![([20u8; 8], surb_via(alive, TWO_HOP)?)]);
        let returned = store.unsilence_relayer(&dead);
        assert_eq!(DiscardedSurbs { shares: 0, plain: 2 }, returned[0].counts);
        assert_eq!(vec![1, 11, 20], pop_ids(&store, q));
        Ok(())
    }

    /// A stale `Refuse` mark (its relayer is no longer in the node-wide list) becomes a naming-only stance: the ring
    /// purged the relayer and keeps naming it to the end of its window, and refuses nothing.
    #[test]
    fn the_sweep_turns_a_stale_refusal_into_a_name() -> anyhow::Result<()> {
        let (dead, alive) = (HoprKeyIdent::from(1u32), HoprKeyIdent::from(2u32));
        let (store, p) = ring_with_dead_and_alive(dead, alive)?;
        let t0 = Instant::now();
        pass(&store, dead, &[alive], t0, SetAsideStance::Refuse);
        store.silenced_relayers.write().remove(&dead);
        assert!(store.sweep_stale_marks(t0 + Duration::from_secs(1)).is_empty());
        assert_eq!(
            vec![(dead, t0)],
            marked_relayers_of(&store, &p),
            "still named, with the instant of the mark"
        );
        store.insert_surbs(p, vec![([5u8; 8], surb_via(dead, TWO_HOP)?)]);
        assert_eq!(vec![4, 3, 5], pop_ids(&store, p), "and refuses nothing");
        // It is forgotten after its window, not before.
        store.sweep_stale_marks(t0 + Duration::from_secs(120));
        assert_eq!(1, marked_relayers_of(&store, &p).len());
        store.sweep_stale_marks(t0 + Duration::from_secs(121));
        assert!(marked_relayers_of(&store, &p).is_empty());
        Ok(())
    }
}
