//! Node-level PIX Exit instruments.
//!
//! The bookkeeping that drives these lives in [`crate::supervision::telemetry`] and is compiled
//! unconditionally; this module is only the emission boundary. Everything here is a thin
//! `pub(crate) fn` over a `lazy_static!` instrument, taking a closed enum rather than a string so
//! that no call site can invent a label value.
//!
//! # Prefix
//!
//! These use `hopr_pix_*` rather than the `hopr_session_pix_*` of their per-Session siblings, and
//! the difference is not cosmetic. `hopr-types`' `meter_for_metric` routes an instrument to a meter
//! provider by *name prefix*, and hoprd gives `hopr_session_*` an OTLP-only provider *when a
//! `hopr_session` interval override is configured* in `HOPRD_METRIC_EXPORT_INTERVAL` — see
//! `OTLP.md`, which recommends exactly that and records that such series are not exposed on the
//! Prometheus `/metrics` endpoint. These aggregates are the ones an operator dashboards and alerts
//! on, so they belong on `/metrics`, alongside the existing `hopr_pix_share_insert_failures`.
//!
//! The per-Session gauges keep their spelling and their OTLP route. They answer a different
//! question for a different consumer.
//!
//! # Metric contract
//!
//! | Metric | Type | Unit | Updated at | Labels |
//! | --- | --- | --- | --- | --- |
//! | `hopr_pix_sessions_active` | MultiGauge | Sessions | supervisor turn (census delta) | `gate_mode` = `predeposit\|funded` |
//! | `hopr_pix_cycles_active` | MultiGauge | cycles | supervisor turn (census delta) | `phase` = `awaiting_commitment\|awaiting_deposit\|recovering\|paid_tail` |
//! | `hopr_pix_predeposit_exposure_packets` | SimpleGauge | packets | supervisor turn (census delta) | — |
//! | `hopr_pix_share_debt_packets` | SimpleGauge | packets | supervisor turn (census delta) | — |
//! | `hopr_pix_share_debt_max_packets` | SimpleGauge | packets | supervisor turn (high-water mark of the above) | — |
//! | `hopr_pix_live_cycle_bytes` | SimpleGauge | bytes | admission reservation / release | — |
//! | `hopr_pix_held_shares` | SimpleGauge | shares | progress notification delivery and progress behind the front, at most once a second; cycle retirement and Session close (recomputed) | — |
//! | `hopr_pix_cycle_bytes_reserved_total` | SimpleCounter | bytes | admission reservation | — |
//! | `hopr_pix_cycle_bytes_released_total` | SimpleCounter | bytes | reservation release | — |
//! | `hopr_pix_cycles_total` | MultiCounter | cycles | supervisor transition (event-counted) | `event` = `requested\|committed\|funded\|recovered\|failed` |
//! | `hopr_pix_ssa_requests_resent_total` | SimpleCounter | requests | supervisor re-send of an unanswered successor `SsaRequest` | — |
//! | `hopr_pix_opening_ssa_requests_resent_total` | SimpleCounter | requests | supervisor re-send of an unanswered opening `SsaRequest` | — |
//! | `hopr_pix_admission_rejections_total` | MultiCounter | refusals | incoming Start path | `reason` — see [`PixAdmissionRejection`] |
//! | `hopr_pix_egress_packets_total` | MultiCounter | packets | supervisor turn (delta-counted from the gate) | `mode` = `predeposit\|funded` |
//! | `hopr_pix_gate_blocks_total` | MultiCounter | episodes | first refusal of an episode | `reason` = `predeposit_exhausted\|share_lag\|closed` |
//! | `hopr_pix_gate_block_seconds` | MultiHistogram | seconds | episode end | `reason` = `predeposit_exhausted\|share_lag` |
//! | `hopr_pix_shares_total` | MultiCounter | shares | validated progress (delta-counted) | `kind` = `useful\|surplus` |
//! | `hopr_pix_cycle_egress_packets` | MultiHistogram | packets | cycle finalization | `outcome` = `recovered\|failed` |
//! | `hopr_pix_cycle_useful_share_fraction` | MultiHistogram | ratio | cycle finalization | `outcome` |
//! | `hopr_pix_cycle_accepted_share_fraction` | MultiHistogram | ratio | cycle finalization | `outcome` |
//! | `hopr_pix_sessions_stalled` | MultiGauge | Sessions | stall begins / ends | `cause` = `surb_starved\|share_starved` |
//! | `hopr_pix_cycle_phase_seconds` | MultiHistogram | seconds | cycle leaves a phase | `phase` — same set as `hopr_pix_cycles_active` |
//! | `hopr_pix_deposits_confirmed_uhopr_total` | SimpleCounter | µHOPR | deposit confirmed | — |
//! | `hopr_pix_deposits_recovered_uhopr_total` | SimpleCounter | µHOPR | cycle finalization (recovered) | — |
//! | `hopr_pix_pool_queue_wait_seconds` | SimpleHistogram | seconds | PIX pool job ends | — |
//! | `hopr_pix_pool_execution_seconds` | MultiHistogram | seconds | PIX pool job ends | `operation` = `commitment_ingest\|commitment_generation` |
//! | `hopr_pix_closures_total` | MultiCounter | Sessions | supervisor close | `reason` — see [`SessionPixCloseReason`] |
//! | `hopr_pix_fill_backoff_total` | MultiCounter | occasions | fill withheld / stall onset | `reason` = `surb_reserve\|stalled` |
//! | `hopr_pix_resumptions_total` | MultiCounter | occasions | data plane ends and the Session is detached / an Entry takes a held Session over / the resume window runs out / a takeover is refused | `event` = `detached\|taken_over\|window_expired\|refused` |
//!
//! A *detached* Session (see `hopr_pix_resumptions_total`) is still a live PIX Session: its supervisor
//! and cycles carry on, so `hopr_pix_sessions_active` and `hopr_pix_cycles_active` count it for the
//! whole resume window, and its per-Session lifecycle state stays `Active` rather than `Closing`
//! until the window ends.
//!
//! The last three are per-Session events rather than node aggregates, but they belong on this prefix
//! because neither is labelled by a Session. Their per-Session siblings
//! (`hopr_session_pix_gate_mode`, `_recovery_progress`, `_fill_rate`) stay on the OTLP route.
//!
//! # The keep-alive reserve hold, which is not on this prefix
//!
//! The hold the Exit's egress takes while its SURB stock is at the keep-alive reserve is a
//! [`SurbReserveHoldEpisode`](crate::supervision::telemetry::SurbReserveHoldEpisode), not a
//! [`PixGateBlockEpisode`](crate::supervision::telemetry::PixGateBlockEpisode): it sits *before*
//! the PIX gate and so also fires without PIX. Its instruments are in [`crate::telemetry::surb`],
//! on the `hopr_surb_*` prefix, which keeps its Prometheus reader under every configuration (see
//! the prefix note above).
//!
//! Not to be confused with `hopr_pix_fill_backoff_total{reason="surb_reserve"}` in this module's
//! table: that counts keep-alives the Exit withheld from its own fill schedule, while the pair
//! above counts data packets it held for the Entry. Both rise during an SURB shortage.
//!
//! The live-set gauges are **delta-counted** from a recomputed census and the counters are
//! **event-counted** at the transition that changes the source-of-truth state. Neither is derived
//! from a heap estimate or inferred from logs.
//!
//! Two things the per-cycle histograms do *not* cover, both deliberate. A Session closed outright —
//! `UnverifiableShares` is the case that does this — retires without a per-cycle verdict for its
//! remaining cycles, so those are counted in `hopr_pix_cycles_total{event="failed"}` but are not
//! summarized here; `sum(cycle_summaries) <= cycles_total{recovered} + cycles_total{failed}` is
//! therefore the expected relation rather than equality. And a cycle whose dimensions leave a ratio
//! undefined is skipped rather than observed as zero, which would read as total failure.
//!
//! # Operator queries
//!
//! *Funded versus unfunded Sessions.* A node whose Sessions are mostly unfunded is one whose Entries
//! are not depositing:
//!
//! ```promql
//! sum by (gate_mode) (hopr_pix_sessions_active)
//! ```
//!
//! *Rising predeposit exposure.* Service given away and not yet converted into paid service. It is
//! bounded per Session by `max_predeposit_packets`, so a sustained climb means the *number* of
//! unfunded fronts is climbing:
//!
//! ```promql
//! hopr_pix_predeposit_exposure_packets
//! # alert: sustained above what this Exit is willing to donate
//! avg_over_time(hopr_pix_predeposit_exposure_packets[15m]) > 1e6
//! ```
//!
//! *Share debt.* Packets funded fronts have been served beyond what their returned shares and
//! unproven packets have earned. Each funded Session contributes at most `max_served_without_progress`, and its
//! egress parks when it does. A full reading does not always mean the Entry is behind: a front that has spent its
//! quota reads full too, and packets carried over from its predecessor count towards that quota.
//! The value is sampled on supervisor turns, so with fill off a Session whose Entry has gone silent can keep its last
//! value for up to `max_recovery_idle`. `hopr_pix_share_debt_max_packets` is the highest value seen at a supervisor
//! turn since start, reset only on restart:
//!
//! ```promql
//! hopr_pix_share_debt_packets
//! hopr_pix_share_debt_max_packets
//! ```
//!
//! *Where the lifecycle is stuck.* Cycles piling up in one phase name the stalled step — commitments
//! not arriving, deposits not clearing, or recovery not progressing:
//!
//! ```promql
//! sum by (phase) (hopr_pix_cycles_active)
//! ```
//!
//! *Live-cycle memory utilisation, against capacity refusals.* The pair is the point: a node at its
//! ceiling *and* refusing peers is under-provisioned, whereas refusals without utilisation are a
//! misconfigured `max_live_cycle_bytes`:
//!
//! ```promql
//! hopr_pix_live_cycle_bytes
//! rate(hopr_pix_admission_rejections_total{reason="live_cycle_capacity"}[5m])
//! ```
//!
//! *Healthy-but-full versus bad peers.* Splitting refusals by reason is what makes the two
//! distinguishable, since both are `NoSlotsAvailable` on the wire:
//!
//! ```promql
//! sum by (reason) (rate(hopr_pix_admission_rejections_total[5m]))
//! ```
//!
//! *Cycle outcome rate.* Raw counters, so the ratio is the dashboard's to compute — a continuously
//! averaged ratio would hide the volume it was computed over:
//!
//! ```promql
//! sum by (event) (rate(hopr_pix_cycles_total[10m]))
//! rate(hopr_pix_cycles_total{event="failed"}[10m])
//!   / rate(hopr_pix_cycles_total{event="requested"}[10m])
//! ```
//!
//! *Successor requests the Entry is not answering.* Re-sends per successor requested: a ratio near zero is every
//! successor admitted on its first request, and one that climbs is Entries whose gate is shut for longer than the
//! Exit asks early — lossy multi-hop return paths, or Entries that never admit at all. It is deliberately its own
//! counter rather than a `hopr_pix_cycles_total` event, whose `requested` term a re-send must not touch:
//!
//! ```promql
//! rate(hopr_pix_ssa_requests_resent_total[10m])
//!   / rate(hopr_pix_cycles_total{event="requested"}[10m])
//! ```
//!
//! *Egress against accepted shares.* The coverage question, from raw counter rates so the dashboard
//! computes the ratio over a window it chooses. A funded Exit should see the two move together; a
//! rising packets-per-share ratio is service running ahead of what is coming back:
//!
//! ```promql
//! sum(rate(hopr_pix_egress_packets_total[5m]))
//!   / sum(rate(hopr_pix_shares_total[5m]))
//! # and the split that says whether the Entry is serving surplus or nothing at all
//! sum by (kind) (rate(hopr_pix_shares_total[5m]))
//! ```
//!
//! *Where egress is blocked, and for how long.* Episodes rather than refused packets, so this is a
//! rate of stalls and not of retries:
//!
//! ```promql
//! sum by (reason) (rate(hopr_pix_gate_blocks_total[5m]))
//! histogram_quantile(0.95, sum by (le, reason) (rate(hopr_pix_gate_block_seconds_bucket[15m])))
//! ```
//!
//! *Paid-cycle recovery distribution.* The failed population is the interesting one — a median near
//! one means cycles are dying just short of recovering, which is a different problem from cycles
//! that never started:
//!
//! ```promql
//! histogram_quantile(0.5, sum by (le) (
//!   rate(hopr_pix_cycle_useful_share_fraction_bucket{outcome="failed"}[1h])))
//! # what a cycle costs, by how it ended
//! histogram_quantile(0.9, sum by (le, outcome) (
//!   rate(hopr_pix_cycle_egress_packets_bucket[1h])))
//! ```
//!
//! *Why fill is stalled, right now.* One series instead of correlating a fill-backoff rate against
//! a gate-block rate: `surb_starved` is an Exit that cannot send because the Entry is not supplying
//! SURBs, `share_starved` is one sending into a cycle that has stopped advancing.
//!
//! ```promql
//! sum by (cause) (hopr_pix_sessions_stalled)
//! # as a share of the Sessions that could be stalled
//! sum(hopr_pix_sessions_stalled) / sum(hopr_pix_sessions_active)
//! ```
//!
//! *Where the time goes.* The phase census above says how many cycles are stuck; this says for how
//! long, which is what separates a slow Entry (`awaiting_commitment`) from a slow chain
//! (`awaiting_deposit`) from a starved return path (`recovering`):
//!
//! ```promql
//! histogram_quantile(0.9, sum by (le, phase) (rate(hopr_pix_cycle_phase_seconds_bucket[1h])))
//! ```
//!
//! The phase boundaries are the supervisor's, so `recovering` includes the wait behind an earlier
//! member of the same batch. That matches `hopr_pix_cycles_active{phase="recovering"}`, which counts
//! queued cycles too. Only phases that *ended* are observed, so a cycle still live when its Session
//! ends contributes nothing.
//!
//! *Stranded deposit value.* What the Entries paid for and this Exit did not recover. Compared as
//! cumulative totals rather than as rates, like the reservation-leak query below: a cycle confirms
//! now and recovers an hour later, so the two counters do not move together over a short window.
//!
//! ```promql
//! (hopr_pix_deposits_confirmed_uhopr_total - hopr_pix_deposits_recovered_uhopr_total) / 1e6
//! # what fraction of what was paid for is being lost
//! 1 - hopr_pix_deposits_recovered_uhopr_total / hopr_pix_deposits_confirmed_uhopr_total
//! ```
//!
//! A Session released mid-flight drops its recovered value but keeps its confirmed value — see
//! [`EventScope`](super::super::supervision::telemetry) — so this over-states the loss rather than
//! hiding it.
//!
//! *Closure rate by reason*, from the bounded per-reason counter:
//!
//! ```promql
//! sum by (reason) (rate(hopr_pix_closures_total[10m]))
//! ```
//!
//! *Why fill is not keeping up.* `surb_reserve` is an Exit that cannot send because the Entry is
//! not supplying SURBs; `stalled` is one sending into a cycle that has stopped advancing:
//!
//! ```promql
//! sum by (reason) (rate(hopr_pix_fill_backoff_total[5m]))
//! ```
//!
//! *Reservation leaks.* The two cumulative byte counters must converge once the live set drains; a
//! permanent gap with no live cycles is a reservation that was never returned:
//!
//! ```promql
//! hopr_pix_cycle_bytes_reserved_total - hopr_pix_cycle_bytes_released_total
//!   # should equal hopr_pix_live_cycle_bytes
//! ```

use std::time::Duration;

use crate::{
    pix_pool::PixPoolOperation,
    supervision::{
        GateBlockReason, SessionPixCloseReason,
        telemetry::{
            PixAdmissionRejection, PixCycleEvent, PixCycleOutcome, PixCyclePhase, PixGateBlock, PixGateMode,
            PixShareKind, PixStallCause,
        },
    },
};

/// What became of a funded PIX Session whose data plane ended, as `hopr_pix_resumptions_total`
/// labels it.
///
/// A Session that ends its data plane while its cycle is paid for is *detached* rather than torn
/// down, and then is either taken over by the Entry reconnecting under the same pseudonym, or runs
/// out its resume window and takes today's drain-or-close path. A takeover the Exit declines is
/// counted too, because it is the one a reconnecting client sees as a refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum PixResumption {
    /// The data plane ended and the control plane was kept for the resume window.
    Detached,
    /// A request under the same pseudonym took the Session's control plane over.
    TakenOver,
    /// The resume window ran out with no takeover; the Session was drained or closed.
    WindowExpired,
    /// A request found a held Session and was refused: it was not eligible, or lost a race.
    Refused,
}

/// Why PIX fill sent less than its planned rate, as `hopr_pix_fill_backoff_total` labels it.
///
/// Lives here rather than with the label enums in `supervision::telemetry` because neither producer
/// is the supervisor, and that module is compiled without this feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum PixFillBackoff {
    /// The estimated SURB level was below `fill.min_surb_reserve`, so the packet was withheld.
    /// Counted per withheld packet.
    SurbReserve,
    /// The cycle being filled for stopped progressing for `max_recovery_idle`, so the planner
    /// dropped back to its heartbeat. Counted once per stall, not once per tick.
    Stalled,
}

lazy_static::lazy_static! {
    static ref METRIC_PIX_SESSIONS_ACTIVE: hopr_api::types::telemetry::MultiGauge = hopr_api::types::telemetry::MultiGauge::new(
        "hopr_pix_sessions_active",
        "Incoming PIX sessions currently supervised by this Exit, by front-gate mode",
        &["gate_mode"]
    ).unwrap();
    static ref METRIC_PIX_CYCLES_ACTIVE: hopr_api::types::telemetry::MultiGauge = hopr_api::types::telemetry::MultiGauge::new(
        "hopr_pix_cycles_active",
        "SSA cycles currently retained by PIX supervisors, by phase (excludes recovered tombstones)",
        &["phase"]
    ).unwrap();
    static ref METRIC_PIX_PREDEPOSIT_EXPOSURE: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
        "hopr_pix_predeposit_exposure_packets",
        "Packets served by currently unfunded PIX fronts and not yet converted into funded service"
    ).unwrap();
    static ref METRIC_PIX_SHARE_DEBT: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
        "hopr_pix_share_debt_packets",
        "Packets served by funded PIX fronts beyond what their returned shares and unproven packets have earned; each Session contributes at most max_served_without_progress"
    ).unwrap();
    static ref METRIC_PIX_SHARE_DEBT_MAX: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
        "hopr_pix_share_debt_max_packets",
        "Highest hopr_pix_share_debt_packets seen at a supervisor turn since start; reset only on restart"
    ).unwrap();
    static ref METRIC_PIX_LIVE_CYCLE_BYTES: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
        "hopr_pix_live_cycle_bytes",
        "Reconstructor-cycle bytes currently reserved against the node's max_live_cycle_bytes"
    ).unwrap();
    static ref METRIC_PIX_HELD_SHARES: hopr_api::types::telemetry::SimpleGauge = hopr_api::types::telemetry::SimpleGauge::new(
        "hopr_pix_held_shares",
        "Shares held by the part builders of live PIX cycles on this Exit, until their polynomial reconstructs"
    ).unwrap();
    static ref METRIC_PIX_CYCLE_BYTES_RESERVED: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_pix_cycle_bytes_reserved_total",
        "Reconstructor-cycle bytes ever reserved at PIX session admission"
    ).unwrap();
    static ref METRIC_PIX_CYCLE_BYTES_RELEASED: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_pix_cycle_bytes_released_total",
        "Reconstructor-cycle bytes ever returned to the node's live-cycle budget"
    ).unwrap();
    static ref METRIC_PIX_CYCLES_TOTAL: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_cycles_total",
        "SSA cycle lifecycle transitions observed by PIX supervisors, by event",
        &["event"]
    ).unwrap();
    static ref METRIC_PIX_SSA_REQUESTS_RESENT: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_pix_ssa_requests_resent_total",
        "Successor SsaRequests the PIX supervisor asked to have sent again because the Entry had not answered them"
    ).unwrap();
    static ref METRIC_PIX_OPENING_SSA_REQUESTS_RESENT: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_pix_opening_ssa_requests_resent_total",
        "Opening SsaRequests the PIX supervisor asked to have sent again because the Entry had not answered them"
    ).unwrap();
    static ref METRIC_PIX_ADMISSION_REJECTIONS: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_admission_rejections_total",
        "Incoming PIX sessions refused before establishment, by reason",
        &["reason"]
    ).unwrap();
    static ref METRIC_PIX_EGRESS_PACKETS: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_egress_packets_total",
        "Exit-to-Entry data packets admitted by PIX egress gates, by what paid for them",
        &["mode"]
    ).unwrap();
    static ref METRIC_PIX_GATE_BLOCKS: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_gate_blocks_total",
        "PIX egress block episodes entered, by reason (counted once per episode, not per refused packet)",
        &["reason"]
    ).unwrap();
    static ref METRIC_PIX_GATE_BLOCK_SECONDS: hopr_api::types::telemetry::MultiHistogram = hopr_api::types::telemetry::MultiHistogram::new(
        "hopr_pix_gate_block_seconds",
        "How long PIX egress stayed blocked, from first refusal until service resumed or the session closed",
        vec![0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 15.0, 60.0, 300.0],
        &["reason"]
    ).unwrap();
    static ref METRIC_PIX_SHARES_TOTAL: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_shares_total",
        "Supervisor-validated SSA shares newly accepted by this Exit, by whether they advanced reconstruction",
        &["kind"]
    ).unwrap();
    static ref METRIC_PIX_CYCLE_EGRESS_PACKETS: hopr_api::types::telemetry::MultiHistogram = hopr_api::types::telemetry::MultiHistogram::new(
        "hopr_pix_cycle_egress_packets",
        "Packets served while one SSA cycle held the accounting front, observed once when it finalized",
        vec![256.0, 1024.0, 4096.0, 16384.0, 65536.0, 262144.0, 1048576.0],
        &["outcome"]
    ).unwrap();
    static ref METRIC_PIX_CYCLE_USEFUL_SHARE_FRACTION: hopr_api::types::telemetry::MultiHistogram = hopr_api::types::telemetry::MultiHistogram::new(
        "hopr_pix_cycle_useful_share_fraction",
        "How far an SSA cycle got towards recovery, as useful shares over target, observed once at finalization",
        vec![0.05, 0.25, 0.5, 0.75, 0.9, 0.99, 1.0],
        &["outcome"]
    ).unwrap();
    static ref METRIC_PIX_CYCLE_ACCEPTED_SHARE_FRACTION: hopr_api::types::telemetry::MultiHistogram = hopr_api::types::telemetry::MultiHistogram::new(
        "hopr_pix_cycle_accepted_share_fraction",
        "Shares accepted for an SSA cycle over its useful-share target, observed once at finalization; exceeds one for a conforming Entry's surplus",
        vec![0.05, 0.25, 0.5, 0.75, 0.9, 1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0],
        &["outcome"]
    ).unwrap();
    static ref METRIC_PIX_SESSIONS_STALLED: hopr_api::types::telemetry::MultiGauge = hopr_api::types::telemetry::MultiGauge::new(
        "hopr_pix_sessions_stalled",
        "PIX sessions whose fill is currently not keeping up, by cause",
        &["cause"]
    ).unwrap();
    static ref METRIC_PIX_CYCLE_PHASE_SECONDS: hopr_api::types::telemetry::MultiHistogram = hopr_api::types::telemetry::MultiHistogram::new(
        "hopr_pix_cycle_phase_seconds",
        "How long an SSA cycle spent in one supervisor phase, observed when it leaves that phase",
        vec![1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 3600.0, 14400.0],
        &["phase"]
    ).unwrap();
    static ref METRIC_PIX_DEPOSITS_CONFIRMED: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_pix_deposits_confirmed_uhopr_total",
        "Deposit value confirmed for SSA cycles of this Exit, in uHOPR (1e-6 HOPR)"
    ).unwrap();
    static ref METRIC_PIX_DEPOSITS_RECOVERED: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_pix_deposits_recovered_uhopr_total",
        "Deposit value this Exit actually unlocked by fully recovering the cycle, in uHOPR (1e-6 HOPR)"
    ).unwrap();
    static ref METRIC_PIX_CLOSURES_TOTAL: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_closures_total",
        "Sessions closed by the PIX supervisor, by reason",
        &["reason"]
    ).unwrap();
    static ref METRIC_PIX_FILL_BACKOFF_TOTAL: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_fill_backoff_total",
        "Times PIX fill held back, by reason",
        &["reason"]
    ).unwrap();
    static ref METRIC_PIX_RESUMPTIONS_TOTAL: hopr_api::types::telemetry::MultiCounter = hopr_api::types::telemetry::MultiCounter::new(
        "hopr_pix_resumptions_total",
        "PIX Sessions detached when their data plane ended, taken over by a reconnecting Entry, expired from the resume window, or refused a takeover, by event",
        &["event"]
    ).unwrap();
    static ref METRIC_PIX_POOL_QUEUE_WAIT: hopr_api::types::telemetry::SimpleHistogram = hopr_api::types::telemetry::SimpleHistogram::new(
        "hopr_pix_pool_queue_wait_seconds",
        "Time PIX commitment work waited for a thread of the PIX pool",
        vec![0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 15.0]
    ).unwrap();
    static ref METRIC_PIX_POOL_EXECUTION: hopr_api::types::telemetry::MultiHistogram = hopr_api::types::telemetry::MultiHistogram::new(
        "hopr_pix_pool_execution_seconds",
        "Time PIX commitment work ran on the PIX pool, by operation",
        vec![0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 15.0],
        &["operation"]
    ).unwrap();
}

/// Counts one event of the detach and takeover lifecycle.
pub(crate) fn record_resumption(event: PixResumption) {
    METRIC_PIX_RESUMPTIONS_TOTAL.increment(&[event.to_string().as_str()]);
}

/// Observes one job of the PIX pool: how long it waited for a thread, and how long it ran.
pub(crate) fn record_pix_pool_job(operation: PixPoolOperation, queue_wait: Duration, execution: Duration) {
    METRIC_PIX_POOL_QUEUE_WAIT.observe(queue_wait.as_secs_f64());
    METRIC_PIX_POOL_EXECUTION.observe(&[operation.to_string().as_str()], execution.as_secs_f64());
}

/// Moves `hopr_pix_sessions_active` for one gate mode by a signed delta.
pub(crate) fn add_sessions_active(mode: PixGateMode, delta: i64) {
    METRIC_PIX_SESSIONS_ACTIVE.increment(&[mode.to_string().as_str()], delta as f64);
}

/// Moves `hopr_pix_cycles_active` for one phase by a signed delta.
pub(crate) fn add_cycles_active(phase: PixCyclePhase, delta: i64) {
    METRIC_PIX_CYCLES_ACTIVE.increment(&[phase.to_string().as_str()], delta as f64);
}

/// Moves `hopr_pix_predeposit_exposure_packets` by a signed delta.
pub(crate) fn add_predeposit_exposure(delta: i128) {
    METRIC_PIX_PREDEPOSIT_EXPOSURE.increment(delta as f64);
}

/// Moves `hopr_pix_share_debt_packets` by a signed delta.
pub(crate) fn add_share_debt(delta: i128) {
    METRIC_PIX_SHARE_DEBT.increment(delta as f64);
}

/// Publishes the high-water mark of the share debt; sampled once per supervisor turn, never lowered.
pub(crate) fn set_share_debt_max(peak: u64) {
    METRIC_PIX_SHARE_DEBT_MAX.set(peak as f64);
}

/// Counts `count` cycles undergoing one lifecycle transition.
pub(crate) fn add_cycles_total(event: PixCycleEvent, count: u64) {
    METRIC_PIX_CYCLES_TOTAL.increment_by(&[event.to_string().as_str()], count);
}

/// Counts `count` re-sends of an unanswered successor `SsaRequest`.
///
/// Not a [`PixCycleEvent`]: those are lifecycle transitions with enumerated label values, and a
/// re-send moves no cycle through any of them.
pub(crate) fn add_ssa_requests_resent(count: u64) {
    METRIC_PIX_SSA_REQUESTS_RESENT.increment_by(count);
}

/// Counts `count` re-sends of an unanswered opening `SsaRequest`.
///
/// Apart from [`add_ssa_requests_resent`]: a lost first request is a different fault from a successor
/// the Entry has not yet admitted.
pub(crate) fn add_opening_ssa_requests_resent(count: u64) {
    METRIC_PIX_OPENING_SSA_REQUESTS_RESENT.increment_by(count);
}

/// Counts one incoming PIX Session refused before establishment.
pub(crate) fn record_admission_rejection(reason: PixAdmissionRejection) {
    METRIC_PIX_ADMISSION_REJECTIONS.increment(&[reason.to_string().as_str()]);
}

/// Counts a reservation of `bytes` against the node's live-cycle budget.
///
/// The live gauge is moved *by* `bytes` rather than set to the reserving caller's view of the
/// outstanding total. Session initiations are processed concurrently, so two reservations can
/// compute their totals and publish them in either order — and a `set` of the older total would
/// leave the gauge disagreeing with the budget it is meant to describe until the next mutation
/// happened to correct it. An add commutes, so the gauge is right whatever the order.
///
/// That makes the gauge a sum of its own history rather than a reading of the atomic, which is
/// sound only because the two mutations are exactly paired: `CycleBudgetReservation::release` is
/// idempotent and `Drop`-backed, so every reservation is returned exactly once. The cumulative
/// counters are what let an operator check that from outside — see the module's query on leaks.
pub(crate) fn record_cycle_bytes_reserved(bytes: u64) {
    METRIC_PIX_CYCLE_BYTES_RESERVED.increment_by(bytes);
    METRIC_PIX_LIVE_CYCLE_BYTES.increment(bytes as f64);
}

/// Publishes the shares the reconstructor's live part builders hold right now.
///
/// The reservation gauge above is the adversarial bound a cycle is admitted against; this is the
/// occupancy a conforming Entry actually produces, which the emission window bounds at
/// `SHARE_EMISSION_WINDOW × (threshold − 1)` per cycle on lossless, in-order delivery. Read together
/// they say how much of the budget is in use rather than merely reserved.
pub(crate) fn set_held_shares(count: usize) {
    METRIC_PIX_HELD_SHARES.set(count as f64);
}

/// How often the node-wide held-shares reading is recomputed at most.
///
/// Computing it walks every live cycle on the node and takes each of its part locks, and the point it
/// is refreshed from, a delivered progress notification, comes once per acknowledgement batch per
/// Session. Unbounded, that is work quadratic in the Sessions on the action driver, ahead of the
/// lifecycle actions it carries.
const HELD_SHARES_REFRESH_PERIOD: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether the held-shares gauge is due for a refresh, node-wide; claims the refresh if it is.
pub(crate) fn held_shares_refresh_due() -> bool {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    static LAST_MS_PLUS_ONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let now = u64::try_from(EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis())
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1);
    let period = u64::try_from(HELD_SHARES_REFRESH_PERIOD.as_millis()).unwrap_or(u64::MAX);
    LAST_MS_PLUS_ONE
        .fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |last| (last == 0 || now.saturating_sub(last) >= period).then_some(now),
        )
        .is_ok()
}

/// Counts `count` packets admitted by a PIX egress gate in one mode.
pub(crate) fn add_egress_packets(mode: PixGateMode, count: u64) {
    METRIC_PIX_EGRESS_PACKETS.increment_by(&[mode.to_string().as_str()], count);
}

/// Counts one block episode beginning.
pub(crate) fn record_gate_block(reason: PixGateBlock) {
    METRIC_PIX_GATE_BLOCKS.increment(&[reason.to_string().as_str()]);
}

/// Records how long one block episode lasted.
///
/// Only the two resumable reasons are observed. A `closed` gate never resumes, so its "duration"
/// would be the interval between a Session being torn down and its last writer noticing — which
/// says nothing about egress pressure and would drag the histogram's tail for a reason that is not
/// a stall at all.
pub(crate) fn record_gate_block_duration(reason: GateBlockReason, seconds: f64) {
    METRIC_PIX_GATE_BLOCK_SECONDS.observe(&[reason.to_string().as_str()], seconds);
}

/// Counts `count` newly accepted shares of one kind.
pub(crate) fn add_shares_total(kind: PixShareKind, count: u64) {
    METRIC_PIX_SHARES_TOTAL.increment_by(&[kind.to_string().as_str()], count);
}

/// Observes one finalized cycle's coverage across the three per-cycle histograms.
///
/// All three are labelled by outcome and observed from one summary, so a dashboard can compare the
/// same cycle's cost against what it recovered without joining series. A `None` fraction is one the
/// cycle's dimensions leave undefined and is skipped — see the caller.
pub(crate) fn record_cycle_summary(
    outcome: PixCycleOutcome,
    egress_packets: u64,
    useful_fraction: Option<f64>,
    accepted_fraction: Option<f64>,
) {
    let outcome = outcome.to_string();
    METRIC_PIX_CYCLE_EGRESS_PACKETS.observe(&[outcome.as_str()], egress_packets as f64);
    if let Some(fraction) = useful_fraction {
        METRIC_PIX_CYCLE_USEFUL_SHARE_FRACTION.observe(&[outcome.as_str()], fraction);
    }
    if let Some(fraction) = accepted_fraction {
        METRIC_PIX_CYCLE_ACCEPTED_SHARE_FRACTION.observe(&[outcome.as_str()], fraction);
    }
}

/// Moves the stalled-Session count for `cause` by `delta`.
pub(crate) fn add_sessions_stalled(cause: PixStallCause, delta: i64) {
    METRIC_PIX_SESSIONS_STALLED.increment(&[cause.to_string().as_str()], delta as f64);
}

/// Observes how long one cycle spent in `phase`.
pub(crate) fn record_cycle_phase_duration(phase: PixCyclePhase, seconds: f64) {
    METRIC_PIX_CYCLE_PHASE_SECONDS.observe(&[phase.to_string().as_str()], seconds);
}

/// Adds `uhopr` of deposit value confirmed for a cycle.
pub(crate) fn add_deposits_confirmed(uhopr: u64) {
    METRIC_PIX_DEPOSITS_CONFIRMED.increment_by(uhopr);
}

/// Adds `uhopr` of deposit value unlocked by a cycle recovering.
///
/// Always at most its confirmed sibling; the difference is value the Exit was paid for and did not
/// recover, which nothing refunds.
pub(crate) fn add_deposits_recovered(uhopr: u64) {
    METRIC_PIX_DEPOSITS_RECOVERED.increment_by(uhopr);
}

/// Counts a Session closed by the PIX supervisor, labelled by why.
///
/// Takes the enum rather than a `&str` so that bounded cardinality is a property of the signature,
/// and so the label has one spelling.
pub(crate) fn record_pix_closure(reason: SessionPixCloseReason) {
    METRIC_PIX_CLOSURES_TOTAL.increment(&[reason.to_string().as_str()]);
}

/// Counts one occasion on which PIX fill held back, labelled by why.
pub(crate) fn record_pix_fill_backoff(reason: PixFillBackoff) {
    METRIC_PIX_FILL_BACKOFF_TOTAL.increment(&[reason.to_string().as_str()]);
}

/// Counts `bytes` returned to the node's live-cycle budget.
pub(crate) fn record_cycle_bytes_released(bytes: u64) {
    METRIC_PIX_CYCLE_BYTES_RELEASED.increment_by(bytes);
    METRIC_PIX_LIVE_CYCLE_BYTES.decrement(bytes as f64);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every PIX aggregate must be free of identifying labels.
    ///
    /// The deny-list is the point rather than the allow-list: a future instrument added to this
    /// module with a `session_id`, an SSA index or a peer address would reintroduce exactly the
    /// unbounded cardinality (#8305) these aggregates exist to avoid, and it would do so silently —
    /// the series would look correct until the node had seen ~2000 of whatever it names.
    #[test]
    fn no_aggregate_is_labelled_by_an_identifier() {
        const DENIED: &[&str] = &[
            "session_id",
            "ssa_id",
            "ssa_index",
            "pseudonym",
            "peer",
            "peerid",
            "address",
            "safe_address",
            "deposit_address",
            "target",
            "error",
        ];

        let labelled: Vec<(String, Vec<&str>)> = vec![
            (METRIC_PIX_SESSIONS_ACTIVE.name(), METRIC_PIX_SESSIONS_ACTIVE.labels()),
            (METRIC_PIX_CYCLES_ACTIVE.name(), METRIC_PIX_CYCLES_ACTIVE.labels()),
            (METRIC_PIX_CYCLES_TOTAL.name(), METRIC_PIX_CYCLES_TOTAL.labels()),
            (
                METRIC_PIX_ADMISSION_REJECTIONS.name(),
                METRIC_PIX_ADMISSION_REJECTIONS.labels(),
            ),
            (METRIC_PIX_EGRESS_PACKETS.name(), METRIC_PIX_EGRESS_PACKETS.labels()),
            (METRIC_PIX_GATE_BLOCKS.name(), METRIC_PIX_GATE_BLOCKS.labels()),
            (
                METRIC_PIX_GATE_BLOCK_SECONDS.name(),
                METRIC_PIX_GATE_BLOCK_SECONDS.labels(),
            ),
            (METRIC_PIX_SHARES_TOTAL.name(), METRIC_PIX_SHARES_TOTAL.labels()),
            (
                METRIC_PIX_CYCLE_EGRESS_PACKETS.name(),
                METRIC_PIX_CYCLE_EGRESS_PACKETS.labels(),
            ),
            (
                METRIC_PIX_CYCLE_USEFUL_SHARE_FRACTION.name(),
                METRIC_PIX_CYCLE_USEFUL_SHARE_FRACTION.labels(),
            ),
            (
                METRIC_PIX_CYCLE_ACCEPTED_SHARE_FRACTION.name(),
                METRIC_PIX_CYCLE_ACCEPTED_SHARE_FRACTION.labels(),
            ),
            (METRIC_PIX_SESSIONS_STALLED.name(), METRIC_PIX_SESSIONS_STALLED.labels()),
            (
                METRIC_PIX_CYCLE_PHASE_SECONDS.name(),
                METRIC_PIX_CYCLE_PHASE_SECONDS.labels(),
            ),
            (METRIC_PIX_CLOSURES_TOTAL.name(), METRIC_PIX_CLOSURES_TOTAL.labels()),
            (
                METRIC_PIX_RESUMPTIONS_TOTAL.name(),
                METRIC_PIX_RESUMPTIONS_TOTAL.labels(),
            ),
            (
                METRIC_PIX_FILL_BACKOFF_TOTAL.name(),
                METRIC_PIX_FILL_BACKOFF_TOTAL.labels(),
            ),
        ];

        for (name, labels) in labelled {
            for label in labels {
                assert!(
                    !DENIED.contains(&label),
                    "{name} is labelled by {label:?}, which is unbounded"
                );
            }
        }
    }

    #[test]
    fn aggregates_are_exported_through_hopr_metrics() -> anyhow::Result<()> {
        use anyhow::Context;

        add_sessions_active(PixGateMode::Funded, 3);
        add_cycles_active(PixCyclePhase::Recovering, 2);
        add_cycles_total(PixCycleEvent::Requested, 5);
        add_ssa_requests_resent(2);
        add_opening_ssa_requests_resent(1);
        set_held_shares(3);
        add_share_debt(2);
        set_share_debt_max(2);
        record_admission_rejection(PixAdmissionRejection::LiveCycleCapacity);
        record_cycle_bytes_reserved(1024);
        add_egress_packets(PixGateMode::Predeposit, 7);
        record_gate_block(PixGateBlock::ShareLag);
        record_gate_block_duration(GateBlockReason::ShareLag, 0.25);
        add_shares_total(PixShareKind::Surplus, 11);
        record_cycle_summary(PixCycleOutcome::Failed, 4096, Some(0.5), Some(0.75));
        record_pix_closure(SessionPixCloseReason::RecoveryIdle);
        record_pix_fill_backoff(PixFillBackoff::SurbReserve);
        record_resumption(PixResumption::TakenOver);
        add_deposits_confirmed(1_500_000);
        add_deposits_recovered(1_000_000);
        record_cycle_phase_duration(PixCyclePhase::AwaitingDeposit, 12.5);
        add_sessions_stalled(PixStallCause::ShareStarved, 1);

        let text = hopr_api::types::telemetry::gather_all_metrics().context("gathering registered metrics")?;

        // Only the *presence* of a series with the right label is asserted, not its value: the
        // registry is process-wide and shared with every other test in this binary, so an exact
        // figure here would be a cross-test dependency rather than a fact about this module.
        for expected in [
            "hopr_pix_sessions_active{gate_mode=\"funded\"}",
            "hopr_pix_cycles_active{phase=\"recovering\"}",
            "hopr_pix_cycles_total{event=\"requested\"}",
            "hopr_pix_ssa_requests_resent_total",
            "hopr_pix_opening_ssa_requests_resent_total",
            "hopr_pix_held_shares",
            "hopr_pix_share_debt_packets",
            "hopr_pix_share_debt_max_packets",
            "hopr_pix_admission_rejections_total{reason=\"live_cycle_capacity\"}",
            "hopr_pix_live_cycle_bytes",
            "hopr_pix_cycle_bytes_reserved_total",
            "hopr_pix_egress_packets_total{mode=\"predeposit\"}",
            "hopr_pix_gate_blocks_total{reason=\"share_lag\"}",
            "hopr_pix_gate_block_seconds",
            "hopr_pix_shares_total{kind=\"surplus\"}",
            "hopr_pix_cycle_egress_packets",
            "hopr_pix_cycle_useful_share_fraction",
            "hopr_pix_cycle_accepted_share_fraction",
            "hopr_pix_sessions_stalled{cause=\"share_starved\"}",
            "hopr_pix_cycle_phase_seconds",
            "hopr_pix_deposits_confirmed_uhopr_total",
            "hopr_pix_deposits_recovered_uhopr_total",
            "hopr_pix_closures_total{reason=\"recovery_idle\"}",
            "hopr_pix_fill_backoff_total{reason=\"surb_reserve\"}",
            "hopr_pix_resumptions_total{event=\"taken_over\"}",
        ] {
            assert!(text.contains(expected), "{expected} was not exported:\n{text}");
        }
        Ok(())
    }
}
