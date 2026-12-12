use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use hopr_protocol_session::SessionMessageDiscriminants;

pub use crate::balancer::{AtomicSurbFlowEstimator, BalancerStateValues};
use crate::{Capability, HoprSessionConfig, SessionId, types::SESSION_SOCKET_CAPACITY};

// Bounded node-level PIX Exit aggregates, kept apart from the per-Session instruments above because
// they answer a different question for a different consumer and reach a different exporter.
//
// A `//` comment rather than a `///` doc on purpose: rustdoc merges an outer doc on a `mod` item
// with that module's own `//!` header and then resolves the *whole* merged block in the parent's
// scope, which silently breaks every intra-doc link the module wrote against its own scope. The
// module documents itself.
pub(crate) mod exit_control;
pub(crate) mod pix;
// The SURB keep-alive reserve hold: node-level like the PIX aggregates, but not PIX-only, and on the
// `hopr_surb_*` prefix so it reaches `/metrics`. Same `//`-comment reason as `pix` above.
pub(crate) mod surb;

/// Wrapper type to implement SessionTelemetryTracker for SessionId (HoprPseudonym).
/// This is needed to satisfy the orphan rule - we can only implement external traits
/// for local types, so we create a local wrapper.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
#[allow(dead_code)]
struct SessionIdWrapper(SessionId);

impl SessionIdWrapper {
    /// Returns the session label as a `&str` without allocating.
    #[allow(unused)]
    fn label(&self) -> &str {
        self.0.as_ref()
    }
}

impl std::ops::Deref for SessionIdWrapper {
    type Target = SessionId;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<SessionId> for SessionIdWrapper {
    fn from(id: SessionId) -> Self {
        Self(id)
    }
}

// Every `session_id`-labelled instrument below is an observable family, never a `MultiGauge` or
// `MultiCounter`: those keep each series for the life of the process, and the SDK folds every label
// value past its 2000th into one overflow series, so after ~2000 Sessions new ones would stop
// reporting (#8305). An observable family exports only live series, and a Session's teardown
// removes its series (see `remove_session_metrics_state`), so the export is bounded by the number
// of open Sessions.
lazy_static::lazy_static! {
    static ref METRIC_SESSION_SNAPSHOT_AT_MS: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_snapshot_at_ms",
        "Session telemetry sample time in unix milliseconds",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_LIFETIME_CREATED_AT_MS: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_lifetime_created_at_ms",
        "Session creation time in unix milliseconds",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_LIFETIME_LAST_ACTIVITY_AT_MS: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_lifetime_last_activity_at_ms",
        "Last session activity time in unix milliseconds",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_LIFETIME_UPTIME_MS: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_lifetime_uptime_ms",
        "Session uptime in milliseconds",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_LIFETIME_IDLE_MS: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_lifetime_idle_ms",
        "Session idle time in milliseconds",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_LIFETIME_STATE: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_lifetime_state",
        "Session lifecycle state encoded as Active=0, Closing=1, Closed=2",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_LIFETIME_PIPELINE_ERRORS_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_lifetime_pipeline_errors_total",
        "Session pipeline processing errors",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_FRAME_MTU_BYTES: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_frame_mtu_bytes",
        "Configured frame MTU in bytes",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_FRAME_TIMEOUT_MS: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_frame_timeout_ms",
        "Configured frame timeout in milliseconds",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_FRAME_FRAME_CAPACITY: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_frame_frame_capacity",
        "Configured frame buffer capacity",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_FRAME_BEING_ASSEMBLED: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_frame_being_assembled",
        "Number of frames currently being assembled",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_FRAME_COMPLETED_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_frame_completed_total",
        "Number of frames successfully completed",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_FRAME_EMITTED_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_frame_emitted_total",
        "Number of frames emitted from the sequencer",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_FRAME_DISCARDED_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_frame_discarded_total",
        "Number of frames discarded by the session protocol",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_ACK_MODE: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_ack_mode",
        "Configured ack mode encoded as None=0, Partial=1, Full=2, Both=3",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_ACK_INCOMING_SEGMENTS_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_ack_incoming_segments_total",
        "Incoming session segments",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_ACK_INCOMING_RETRANSMISSION_REQUESTS_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_ack_incoming_retransmission_requests_total",
        "Incoming session retransmission requests",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_ACK_INCOMING_ACKNOWLEDGED_FRAMES_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_ack_incoming_acknowledged_frames_total",
        "Incoming session acknowledgements",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_ACK_OUTGOING_SEGMENTS_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_ack_outgoing_segments_total",
        "Outgoing session segments",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_ACK_OUTGOING_RETRANSMISSION_REQUESTS_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_ack_outgoing_retransmission_requests_total",
        "Outgoing session retransmission requests",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_ACK_OUTGOING_ACKNOWLEDGED_FRAMES_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_ack_outgoing_acknowledged_frames_total",
        "Outgoing session acknowledgements",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_SURB_PRODUCED_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_surb_produced_total",
        "Produced SURBs per session",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_SURB_CONSUMED_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_surb_consumed_total",
        "Consumed SURBs per session",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_SURB_BUFFER_ESTIMATE: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_surb_buffer_estimate",
        "Balancer estimate of the SURBs the counterparty holds, bounded by its store and corrected by its reports",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_SURB_TARGET_BUFFER: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_surb_target_buffer",
        "Configured SURB target buffer size",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_SURB_RATE_PER_SEC: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_surb_rate_per_sec",
        "SURB production rate per second, averaged over at least one second; see hopr_surb_balancer_surbs_rate for the net rate",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_SURB_REFILL_IN_FLIGHT: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_surb_refill_in_flight",
        "Whether SURB refill is currently configured for a session (1 or 0)",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_TRANSPORT_BYTES_IN_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_transport_bytes_in_total",
        "Session ingress bytes",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_TRANSPORT_BYTES_OUT_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_transport_bytes_out_total",
        "Session egress bytes",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_TRANSPORT_PACKETS_IN_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_transport_packets_in_total",
        "Session ingress packets",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_TRANSPORT_PACKETS_OUT_TOTAL: hopr_api::types::telemetry::ObservableMultiCounter = hopr_api::types::telemetry::ObservableMultiCounter::new(
        "hopr_session_transport_packets_out_total",
        "Session egress packets",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_PIX_GATE_MODE: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_pix_gate_mode",
        "PIX egress gate mode encoded as Predeposit=0, Funded=1",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_PIX_RECOVERY_PROGRESS: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_pix_recovery_progress",
        "Recovery progress of a session's most recently advanced SSA, as a ratio of useful shares to target",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_PIX_FILL_RATE: hopr_api::types::telemetry::ObservableMultiGauge = hopr_api::types::telemetry::ObservableMultiGauge::new(
        "hopr_session_pix_fill_rate",
        "Planned rate in packets per second for the Exit's own PIX fill keep-alives; emission is bounded by the SURB reserve, so see hopr_session_pix_fill_packets_total for what went out",
        &["session_id"]
    ).unwrap();
    static ref METRIC_SESSION_PIX_FILL_PACKETS_TOTAL: hopr_api::types::telemetry::SimpleCounter = hopr_api::types::telemetry::SimpleCounter::new(
        "hopr_session_pix_fill_packets_total",
        "PIX fill keep-alives originated by this Exit, above its SURB-level notification rate"
    ).unwrap();
    // The keep-alive reserve hold pair lives in `surb`, not here: it is node-level, not per-Session,
    // and on the `hopr_surb_*` prefix. See `telemetry/surb.rs`.
    static ref SESSION_RUNTIME: parking_lot::Mutex<HashMap<SessionId, SessionRuntimeState>> = parking_lot::Mutex::new(HashMap::new());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde_repr::Serialize_repr)]
#[repr(u8)]
pub enum SessionLifecycleState {
    Active = 0,
    Closing = 1,
    Closed = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde_repr::Serialize_repr)]
#[repr(u8)]
pub enum SessionAckMode {
    None,
    Partial,
    Full,
    Both,
}

#[derive(Debug)]
struct SessionSurbRuntimeState {
    state: Arc<BalancerStateValues>,
    estimator: AtomicSurbFlowEstimator,
    last_snapshot_produced: u64,
    last_snapshot_us: u64,
}

/// Shortest rate window; refreshes happen on activity, so one SURB 1 ms after the last snapshot would read 1000/s.
const SURB_RATE_WINDOW_US: u64 = 1_000_000;

#[derive(Debug)]
struct SessionRuntimeState {
    /// The slot instance that initialised this state; `0` for one created lazily by a late update.
    ///
    /// A pseudonym can be reused, so state keyed by it can belong to a successor of the Session a
    /// teardown is about: only the owner removes it.
    owner: u64,
    created_at_us: u64,
    last_activity_us: u64,
    #[allow(dead_code)]
    frames_being_assembled: u64,
    surb: Option<SessionSurbRuntimeState>,
}

impl SessionRuntimeState {
    fn new(now_us: u64) -> Self {
        Self::owned_by(0, now_us)
    }

    fn owned_by(owner: u64, now_us: u64) -> Self {
        Self {
            owner,
            created_at_us: now_us,
            last_activity_us: now_us,
            frames_being_assembled: 0,
            surb: None,
        }
    }
}

fn session_ack_mode(capabilities: CapabilitySet) -> SessionAckMode {
    if capabilities.contains(Capability::RetransmissionAck | Capability::RetransmissionNack) {
        SessionAckMode::Both
    } else if capabilities.contains(Capability::RetransmissionAck) {
        SessionAckMode::Full
    } else if capabilities.contains(Capability::RetransmissionNack) {
        SessionAckMode::Partial
    } else {
        SessionAckMode::None
    }
}

type CapabilitySet = flagset::FlagSet<Capability>;

pub fn initialize_session_metrics(session_id: SessionId, cfg: HoprSessionConfig, owner: u64) {
    let now = now_us();
    let ack_mode = session_ack_mode(cfg.capabilities);
    let session_id_str: &str = session_id.as_ref();

    METRIC_SESSION_LIFETIME_CREATED_AT_MS.set(&[session_id_str], now as f64 / 1_000.0);
    METRIC_SESSION_LIFETIME_STATE.set(&[session_id_str], SessionLifecycleState::Active as u8 as f64);
    METRIC_SESSION_ACK_MODE.set(&[session_id_str], ack_mode as u8 as f64);
    METRIC_SESSION_FRAME_MTU_BYTES.set(&[session_id_str], cfg.frame_mtu as f64);
    METRIC_SESSION_FRAME_TIMEOUT_MS.set(&[session_id_str], cfg.frame_timeout.as_millis() as f64);
    METRIC_SESSION_FRAME_FRAME_CAPACITY.set(&[session_id_str], SESSION_SOCKET_CAPACITY as f64);
    METRIC_SESSION_FRAME_BEING_ASSEMBLED.set(&[session_id_str], 0.0);
    METRIC_SESSION_SURB_BUFFER_ESTIMATE.set(&[session_id_str], 0.0);
    METRIC_SESSION_SURB_TARGET_BUFFER.set(&[session_id_str], 0.0);
    METRIC_SESSION_SURB_RATE_PER_SEC.set(&[session_id_str], 0.0);
    METRIC_SESSION_SURB_REFILL_IN_FLIGHT.set(&[session_id_str], 0.0);

    {
        let mut state = SESSION_RUNTIME.lock();
        state.insert(session_id, SessionRuntimeState::owned_by(owner, now));
    }

    refresh_lifetime_metrics(&session_id, now, now, now);
}

/// Whether `owner` may tear down the metrics state of `session_id`: it initialised it, or nobody did.
///
/// `false` means a successor Session under the same pseudonym has taken the state over.
pub fn owns_session_metrics(session_id: &SessionId, owner: u64) -> bool {
    SESSION_RUNTIME
        .lock()
        .get(session_id)
        .is_none_or(|state| state.owner == 0 || state.owner == owner)
}

/// The slot instance that owns the metrics state of `session_id`, if there is any.
#[cfg(test)]
pub fn session_metrics_owner(session_id: &SessionId) -> Option<u64> {
    SESSION_RUNTIME.lock().get(session_id).map(|state| state.owner)
}

/// Hands the metrics state of `session_id` to `owner`, a successor slot instance that took the
/// Session's control plane over, and marks the Session active again.
///
/// Without it the successor's later teardown would find the state owned by its predecessor and leave
/// it behind. A no-op when no state exists, which is a Session whose teardown already ran.
pub fn adopt_session_metrics(session_id: &SessionId, owner: u64) {
    let adopted = {
        let mut state = SESSION_RUNTIME.lock();
        state.get_mut(session_id).map(|s| s.owner = owner).is_some()
    };
    if adopted {
        set_session_state(session_id, SessionLifecycleState::Active);
    }
}

/// Removes the metrics state of `session_id` on behalf of `owner`, unless a successor has taken it.
///
/// This removes every per-Session series of the Session from the export, which keeps the number of
/// exported series bounded by the number of open Sessions.
pub fn remove_session_metrics_state(session_id: &SessionId, owner: u64) {
    // Before the removal below: once the state is gone, a concurrent touch no longer refreshes the
    // gauges, so it cannot put the series back.
    {
        let mut state = SESSION_RUNTIME.lock();
        if state.get(session_id).is_some_and(|s| s.owner != 0 && s.owner != owner) {
            return;
        }
        state.remove(session_id);
    }

    let labels: &[&str] = &[session_id.as_ref()];
    for gauge in [
        &*METRIC_SESSION_SNAPSHOT_AT_MS,
        &*METRIC_SESSION_LIFETIME_CREATED_AT_MS,
        &*METRIC_SESSION_LIFETIME_LAST_ACTIVITY_AT_MS,
        &*METRIC_SESSION_LIFETIME_UPTIME_MS,
        &*METRIC_SESSION_LIFETIME_IDLE_MS,
        &*METRIC_SESSION_LIFETIME_STATE,
        &*METRIC_SESSION_FRAME_MTU_BYTES,
        &*METRIC_SESSION_FRAME_TIMEOUT_MS,
        &*METRIC_SESSION_FRAME_FRAME_CAPACITY,
        &*METRIC_SESSION_FRAME_BEING_ASSEMBLED,
        &*METRIC_SESSION_ACK_MODE,
        &*METRIC_SESSION_SURB_BUFFER_ESTIMATE,
        &*METRIC_SESSION_SURB_TARGET_BUFFER,
        &*METRIC_SESSION_SURB_RATE_PER_SEC,
        &*METRIC_SESSION_SURB_REFILL_IN_FLIGHT,
        &*METRIC_SESSION_PIX_GATE_MODE,
        &*METRIC_SESSION_PIX_RECOVERY_PROGRESS,
        &*METRIC_SESSION_PIX_FILL_RATE,
    ] {
        gauge.remove(labels);
    }
    for counter in [
        &*METRIC_SESSION_LIFETIME_PIPELINE_ERRORS_TOTAL,
        &*METRIC_SESSION_FRAME_COMPLETED_TOTAL,
        &*METRIC_SESSION_FRAME_EMITTED_TOTAL,
        &*METRIC_SESSION_FRAME_DISCARDED_TOTAL,
        &*METRIC_SESSION_ACK_INCOMING_SEGMENTS_TOTAL,
        &*METRIC_SESSION_ACK_INCOMING_RETRANSMISSION_REQUESTS_TOTAL,
        &*METRIC_SESSION_ACK_INCOMING_ACKNOWLEDGED_FRAMES_TOTAL,
        &*METRIC_SESSION_ACK_OUTGOING_SEGMENTS_TOTAL,
        &*METRIC_SESSION_ACK_OUTGOING_RETRANSMISSION_REQUESTS_TOTAL,
        &*METRIC_SESSION_ACK_OUTGOING_ACKNOWLEDGED_FRAMES_TOTAL,
        &*METRIC_SESSION_SURB_PRODUCED_TOTAL,
        &*METRIC_SESSION_SURB_CONSUMED_TOTAL,
        &*METRIC_SESSION_TRANSPORT_BYTES_IN_TOTAL,
        &*METRIC_SESSION_TRANSPORT_BYTES_OUT_TOTAL,
        &*METRIC_SESSION_TRANSPORT_PACKETS_IN_TOTAL,
        &*METRIC_SESSION_TRANSPORT_PACKETS_OUT_TOTAL,
    ] {
        counter.remove(labels);
    }
}

pub fn set_session_state(session_id: &SessionId, state: SessionLifecycleState) {
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_LIFETIME_STATE.set(&[session_id_str], state as u8 as f64);
    touch_session_activity(session_id);
}

fn update_session_activity_locked(
    session_id: &SessionId,
    now: u64,
    state: &mut HashMap<SessionId, SessionRuntimeState>,
) {
    if let Some(runtime) = state.get_mut(session_id) {
        runtime.last_activity_us = now;
        refresh_lifetime_metrics(session_id, now, runtime.created_at_us, runtime.last_activity_us);
        refresh_surb_gauges(session_id, runtime, now);
    }
}

pub fn touch_session_activity(session_id: &SessionId) {
    let now = now_us();
    if let Some(mut state) = SESSION_RUNTIME.try_lock() {
        update_session_activity_locked(session_id, now, &mut state);
    }
}

pub fn record_session_read(session_id: &SessionId, bytes: usize) {
    if bytes == 0 {
        return;
    }

    touch_session_activity(session_id);
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_TRANSPORT_BYTES_IN_TOTAL.increment_by(&[session_id_str], bytes as u64);
    METRIC_SESSION_TRANSPORT_PACKETS_IN_TOTAL.increment_by(&[session_id_str], 1);
}

pub fn record_session_write(session_id: &SessionId, bytes: usize) {
    if bytes == 0 {
        return;
    }

    touch_session_activity(session_id);
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_TRANSPORT_BYTES_OUT_TOTAL.increment_by(&[session_id_str], bytes as u64);
    METRIC_SESSION_TRANSPORT_PACKETS_OUT_TOTAL.increment_by(&[session_id_str], 1);
}

pub fn set_session_balancer_data(
    session_id: &SessionId,
    estimator: AtomicSurbFlowEstimator,
    state: Arc<BalancerStateValues>,
) {
    let now = now_us();
    let produced = estimator.produced.load(std::sync::atomic::Ordering::Relaxed);
    {
        let mut all = SESSION_RUNTIME.lock();
        let runtime = all.entry(*session_id).or_insert_with(|| SessionRuntimeState::new(now));
        runtime.surb = Some(SessionSurbRuntimeState {
            state,
            estimator,
            // Seeded from the running total: production from before telemetry attached is not new production.
            last_snapshot_produced: produced,
            last_snapshot_us: now,
        });
    }

    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_SURB_REFILL_IN_FLIGHT.set(&[session_id_str], 1.0);
    touch_session_activity(session_id);
}

pub fn record_session_surb_produced(session_id: &SessionId, by: u64) {
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_SURB_PRODUCED_TOTAL.increment_by(&[session_id_str], by);
    touch_session_activity(session_id);
}

pub fn record_session_surb_consumed(session_id: &SessionId, by: u64) {
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_SURB_CONSUMED_TOTAL.increment_by(&[session_id_str], by);
    touch_session_activity(session_id);
}

/// Records whether a PIX Session's current front cycle has funded service.
///
/// The supervisor moves this in both directions as the front rotates. An unfunded successor reports
/// `false` while it consumes its bounded predeposit allowance; its deposit moves the gauge to `true`.
pub fn set_pix_gate_mode(session_id: &SessionId, funded: bool) {
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_PIX_GATE_MODE.set(&[session_id_str], if funded { 1.0 } else { 0.0 });
    touch_session_activity(session_id);
}

/// Reports how far a Session's most recently advanced SSA has got towards recovery.
///
/// Keyed by Session, not by `(session, ssa_index)`. The index rises for the lifetime of a Session
/// and never repeats, so labelling by it would mint a new time series per SSA cycle and never
/// retire any of them. A Session runs at most a few cycles concurrently and they advance together,
/// so the latest snapshot is a fair summary of where recovery stands.
///
/// Unlike its siblings this does **not** call [`touch_session_activity`], and the asymmetry is
/// deliberate rather than an omission. Shares reach the Exit only on data-packet acknowledgements,
/// so a Session whose recovery is advancing is a Session passing data, and
/// [`record_session_read`]/[`record_session_write`] have already stamped its activity on the packets
/// that carried those shares. Stamping again here would put a second atomic on a path that runs per
/// progress snapshot and change nothing: `hopr_session_lifetime_idle_ms` cannot climb for a Session
/// that is making progress, because the traffic producing the progress is what keeps it down.
pub fn set_pix_recovery_progress(session_id: &SessionId, useful_shares: u64, target_useful_shares: u64) {
    if target_useful_shares == 0 {
        return;
    }
    let session_id_str: &str = session_id.as_ref();
    let ratio = (useful_shares as f64 / target_useful_shares as f64).clamp(0.0, 1.0);
    METRIC_SESSION_PIX_RECOVERY_PROGRESS.set(&[session_id_str], ratio);
}

/// Records the rate at which the Exit is currently originating PIX fill keep-alives.
///
/// Set from the supervisor's planned rate rather than measured at the stream, so it reports the
/// decision. What actually goes out can be lower — the SURB reserve withholds packets, and that shows
/// up in [`pix::record_pix_fill_backoff`] — and the pair is more informative than either alone: a
/// fill rate pinned at its ceiling with a climbing backoff counter is a Session whose SURB supply,
/// not its deadline, is the thing failing.
///
/// Deliberately not [`touch_session_activity`]: fill is this node talking to itself about a Session
/// the application has abandoned, and counting that as activity would make
/// `hopr_session_lifetime_idle_ms` report the opposite of what it means.
pub fn set_pix_fill_rate(session_id: &SessionId, packets_per_sec: f64) {
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_PIX_FILL_RATE.set(&[session_id_str], packets_per_sec);
}

/// Counts one PIX fill keep-alive put on the wire.
///
/// Node-wide rather than per Session, unlike its gauge sibling. This is the figure an operator sizes
/// bandwidth against, and that question is about the node; per-Session totals would mint a counter
/// series per Session that is never retired, for a number that is only interesting in aggregate.
pub fn record_pix_fill_packet() {
    METRIC_SESSION_PIX_FILL_PACKETS_TOTAL.increment();
}

fn refresh_lifetime_metrics(session_id: &SessionId, now_us: u64, created_at_us: u64, last_activity_us: u64) {
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_SNAPSHOT_AT_MS.set(&[session_id_str], now_us as f64 / 1_000.0);
    METRIC_SESSION_LIFETIME_LAST_ACTIVITY_AT_MS.set(&[session_id_str], last_activity_us as f64 / 1_000.0);
    METRIC_SESSION_LIFETIME_UPTIME_MS.set(&[session_id_str], now_us.saturating_sub(created_at_us) as f64 / 1_000.0);
    METRIC_SESSION_LIFETIME_IDLE_MS.set(
        &[session_id_str],
        now_us.saturating_sub(last_activity_us) as f64 / 1_000.0,
    );
}

fn refresh_surb_gauges(session_id: &SessionId, runtime: &mut SessionRuntimeState, now_us: u64) {
    let Some(surb) = runtime.surb.as_mut() else {
        return;
    };

    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_SURB_TARGET_BUFFER.set(
        &[session_id_str],
        surb.state
            .target_surb_buffer_size
            .load(std::sync::atomic::Ordering::Relaxed) as f64,
    );
    // The balancer level, not `produced - consumed`: only it is clamped to the store and corrected by its reports.
    METRIC_SESSION_SURB_BUFFER_ESTIMATE.set(&[session_id_str], surb.state.buffer_level() as f64);

    let elapsed_us = now_us.saturating_sub(surb.last_snapshot_us);
    if elapsed_us < SURB_RATE_WINDOW_US {
        return;
    }

    // Production alone: the level jumps on counterparty reports and clamps, which are not flow.
    let produced = surb.estimator.produced.load(std::sync::atomic::Ordering::Relaxed);
    let produced_since = produced.saturating_sub(surb.last_snapshot_produced);
    surb.last_snapshot_produced = produced;
    surb.last_snapshot_us = now_us;

    METRIC_SESSION_SURB_RATE_PER_SEC.set(
        &[session_id_str],
        produced_since as f64 / (elapsed_us as f64 / 1_000_000.0),
    );
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::from_micros(0))
        .as_micros() as u64
}

#[allow(dead_code)]
fn increment_frame_assembly_gauge(session_id: &SessionId) {
    let mut state = SESSION_RUNTIME.lock();
    let runtime = state
        .entry(*session_id)
        .or_insert_with(|| SessionRuntimeState::new(now_us()));
    runtime.frames_being_assembled = runtime.frames_being_assembled.saturating_add(1);
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_FRAME_BEING_ASSEMBLED.increment(&[session_id_str], 1.0);
}

/// Decrements the gauge of frames being assembled by `by`, but never below zero.
#[allow(dead_code)]
fn decrement_frame_assembly_gauge(session_id: &SessionId, by: u32) {
    let mut state = SESSION_RUNTIME.lock();
    let Some(runtime) = state.get_mut(session_id) else {
        return;
    };

    let by = u64::from(by).min(runtime.frames_being_assembled);
    if by == 0 {
        return;
    }

    runtime.frames_being_assembled -= by;
    let session_id_str: &str = session_id.as_ref();
    METRIC_SESSION_FRAME_BEING_ASSEMBLED.decrement(&[session_id_str], by as f64);
}

impl hopr_protocol_session::SessionTelemetryTracker for SessionIdWrapper {
    fn frame_emitted(&self) {
        METRIC_SESSION_FRAME_EMITTED_TOTAL.increment(&[self.label()]);
    }

    fn frame_completed(&self) {
        METRIC_SESSION_FRAME_COMPLETED_TOTAL.increment(&[self.label()]);
        decrement_frame_assembly_gauge(&self.0, 1);
    }

    fn frame_discarded(&self) {
        METRIC_SESSION_FRAME_DISCARDED_TOTAL.increment(&[self.label()]);
        decrement_frame_assembly_gauge(&self.0, 1);
    }

    fn frames_discarded(&self, count: u32) {
        METRIC_SESSION_FRAME_DISCARDED_TOTAL.increment_by(&[self.label()], count.into());
        decrement_frame_assembly_gauge(&self.0, count);
    }

    fn incomplete_frame(&self) {
        decrement_frame_assembly_gauge(&self.0, 1);
    }

    fn incoming_message(&self, msg: SessionMessageDiscriminants) {
        match msg {
            SessionMessageDiscriminants::Segment => {
                METRIC_SESSION_ACK_INCOMING_SEGMENTS_TOTAL.increment(&[self.label()])
            }
            SessionMessageDiscriminants::Request => {
                METRIC_SESSION_ACK_INCOMING_RETRANSMISSION_REQUESTS_TOTAL.increment(&[self.label()])
            }
            SessionMessageDiscriminants::Acknowledge => {
                METRIC_SESSION_ACK_INCOMING_ACKNOWLEDGED_FRAMES_TOTAL.increment(&[self.label()])
            }
        }
    }

    fn outgoing_message(&self, msg: SessionMessageDiscriminants) {
        match msg {
            SessionMessageDiscriminants::Segment => {
                METRIC_SESSION_ACK_OUTGOING_SEGMENTS_TOTAL.increment(&[self.label()])
            }
            SessionMessageDiscriminants::Request => {
                METRIC_SESSION_ACK_OUTGOING_RETRANSMISSION_REQUESTS_TOTAL.increment(&[self.label()])
            }
            SessionMessageDiscriminants::Acknowledge => {
                METRIC_SESSION_ACK_OUTGOING_ACKNOWLEDGED_FRAMES_TOTAL.increment(&[self.label()])
            }
        }
    }

    fn error(&self) {
        METRIC_SESSION_LIFETIME_PIPELINE_ERRORS_TOTAL.increment(&[self.label()]);
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use hopr_api::types::{crypto_random::Randomizable, internal::prelude::HoprPseudonym};
    use hopr_protocol_session::SessionTelemetryTracker;

    use super::*;

    #[test]
    fn session_metrics_are_exported_through_hopr_metrics() {
        let id: SessionId = HoprPseudonym::random();
        initialize_session_metrics(id, HoprSessionConfig::default(), 0);
        record_session_read(&id, 10);
        SessionIdWrapper::from(id).frame_completed();

        let text = hopr_api::types::telemetry::gather_all_metrics().expect("must gather metrics");
        let session_id: &str = id.as_ref();
        let ingress_metric = format!("hopr_session_transport_bytes_in_total{{session_id=\"{session_id}\"}} 10");
        let frame_metric = format!("hopr_session_frame_completed_total{{session_id=\"{session_id}\"}} 1");
        let mode_metric = format!(
            "hopr_session_ack_mode{{session_id=\"{session_id}\"}} {}",
            SessionAckMode::None as u8
        );

        assert!(text.contains(&ingress_metric));
        assert!(text.contains(&frame_metric));
        assert!(text.contains(&mode_metric));
    }

    /// A run of discarded frames is one update, however long it is: the counter grows by the length of the run, and
    /// the assembly gauge drops by it too, but never below zero.
    #[test]
    fn a_run_of_discarded_frames_is_counted_by_its_length() -> anyhow::Result<()> {
        let id: SessionId = HoprPseudonym::random();
        initialize_session_metrics(id, HoprSessionConfig::default(), 0);
        let tracker = SessionIdWrapper::from(id);

        (0..3).for_each(|_| increment_frame_assembly_gauge(&id));
        tracker.frames_discarded(2);
        assert_eq!(1.0, gauge(&METRIC_SESSION_FRAME_BEING_ASSEMBLED, &id));

        tracker.frame_discarded();
        tracker.frames_discarded(1 << 31);
        assert_eq!(
            0.0,
            gauge(&METRIC_SESSION_FRAME_BEING_ASSEMBLED, &id),
            "the gauge does not go below zero"
        );

        let text = hopr_api::types::telemetry::gather_all_metrics().context("must gather metrics")?;
        let session_id: &str = id.as_ref();
        assert_eq!(
            Some(f64::from(1u32 << 31) + 3.0),
            series_value(
                &text,
                &format!("hopr_session_frame_discarded_total{{session_id=\"{session_id}\"}}")
            )
        );
        Ok(())
    }

    #[test]
    fn surb_metrics_are_exported_through_hopr_metrics() {
        let id: SessionId = HoprPseudonym::random();
        initialize_session_metrics(id, HoprSessionConfig::default(), 0);
        let estimator = AtomicSurbFlowEstimator::default();
        let state = Arc::new(BalancerStateValues::new(Default::default()));

        set_session_balancer_data(&id, estimator, Arc::clone(&state));
        record_session_surb_produced(&id, 8);
        record_session_surb_consumed(&id, 3);

        let text = hopr_api::types::telemetry::gather_all_metrics().expect("must gather metrics");
        let session_id: &str = id.as_ref();
        let produced_metric = format!("hopr_session_surb_produced_total{{session_id=\"{session_id}\"}} 8");
        let consumed_metric = format!("hopr_session_surb_consumed_total{{session_id=\"{session_id}\"}} 3");

        assert!(text.contains(&produced_metric));
        assert!(text.contains(&consumed_metric));
    }

    /// The keep-alive-reserve hold instruments are reachable, carry the closed `pix` label, and
    /// actually observe a duration.
    ///
    /// The histogram half is asserted **by value**, not just by presence: a counter that never
    /// increments and a histogram that observes 0 both export a series, so a name-only check would
    /// pass an episode whose clock never ran. Counts and sums are process-wide, so the assertions
    /// are lower bounds rather than exact figures; a fresh label value keeps them meaningful.
    #[test]
    fn surb_reserve_hold_metrics_are_exported_with_labels_and_observations() -> anyhow::Result<()> {
        surb::record_surb_reserve_hold(true);
        surb::record_surb_reserve_hold(true);
        surb::record_surb_reserve_hold_duration(true, 0.25);

        let text = hopr_api::types::telemetry::gather_all_metrics().context("must gather metrics")?;

        let holds = series_value(&text, "hopr_surb_reserve_holds_total{pix=\"true\"}")
            .context("the counter must be exported under the closed `pix` label")?;
        assert!(
            holds >= 2.0,
            "the counter must have counted both holds, not merely exist: was {holds}"
        );

        let sum = series_value(&text, "hopr_surb_reserve_hold_seconds_sum{pix=\"true\"}")
            .context("the histogram's sum must be exported under the `pix` label")?;
        assert!(
            sum >= 0.25,
            "the observed duration must reach the histogram, not be swallowed on the way: sum was {sum}"
        );

        let count = series_value(&text, "hopr_surb_reserve_hold_seconds_count{pix=\"true\"}")
            .context("the histogram's count must be exported")?;
        assert!(count >= 1.0, "an episode must be observed, not merely declared");

        assert!(
            !text.contains("hopr_surb_reserve_holds_total{pix=\"true\",session_id")
                && !text.contains("hopr_surb_reserve_hold_seconds_count{pix=\"true\",session_id"),
            "neither may be labelled by a Session: the hold is a node-level pressure signal"
        );
        Ok(())
    }

    /// The value of the `series` line of a Prometheus text exposition, parsed as a number.
    fn series_value(text: &str, series: &str) -> Option<f64> {
        text.lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
            .and_then(|value| value.parse::<f64>().ok())
    }

    /// Attaches balancer data to a fresh Session and returns the pieces a gauge test drives.
    fn session_with_balancer() -> (SessionId, AtomicSurbFlowEstimator, Arc<BalancerStateValues>) {
        let id: SessionId = HoprPseudonym::random();
        initialize_session_metrics(id, HoprSessionConfig::default(), 0);
        let estimator = AtomicSurbFlowEstimator::default();
        let state = Arc::new(BalancerStateValues::new(Default::default()));
        set_session_balancer_data(&id, estimator.clone(), Arc::clone(&state));
        (id, estimator, state)
    }

    /// Refreshes under a blocking lock, because the production path's `try_lock` could skip under parallel tests.
    fn refresh_at(session_id: &SessionId, now_us: u64) {
        let mut all = SESSION_RUNTIME.lock();
        let runtime = all.get_mut(session_id).expect("session runtime must exist");
        refresh_surb_gauges(session_id, runtime, now_us);
    }

    /// Pins where the rate window starts, so a test can choose its own instants.
    fn set_snapshot_base(session_id: &SessionId, at_us: u64) {
        let mut all = SESSION_RUNTIME.lock();
        let surb = all
            .get_mut(session_id)
            .and_then(|runtime| runtime.surb.as_mut())
            .expect("balancer data must be attached");
        surb.last_snapshot_us = at_us;
    }

    fn gauge(metric: &hopr_api::types::telemetry::ObservableMultiGauge, session_id: &SessionId) -> f64 {
        let session_id_str: &str = session_id.as_ref();
        metric.get(&[session_id_str]).expect("gauge must have been set")
    }

    /// The regression: decay refills never land in `consumed`, so the raw difference must not reach the gauge.
    #[test]
    fn surb_buffer_estimate_reports_the_balancer_level_not_the_raw_counters() {
        let (id, estimator, state) = session_with_balancer();

        estimator
            .produced
            .fetch_add(1_960_000, std::sync::atomic::Ordering::Relaxed);
        state.buffer_level.store(7_000, std::sync::atomic::Ordering::Relaxed);

        refresh_at(&id, now_us());

        assert_eq!(gauge(&METRIC_SESSION_SURB_BUFFER_ESTIMATE, &id), 7_000.0);
    }

    /// The level is corrected downwards by what the counterparty reports, and the gauge follows.
    #[test]
    fn surb_buffer_estimate_follows_the_counterparty_report_downwards() {
        let (id, _estimator, state) = session_with_balancer();

        state.buffer_level.store(4_200, std::sync::atomic::Ordering::Relaxed);
        refresh_at(&id, now_us());
        assert_eq!(gauge(&METRIC_SESSION_SURB_BUFFER_ESTIMATE, &id), 4_200.0);

        state.buffer_level.store(900, std::sync::atomic::Ordering::Relaxed);
        refresh_at(&id, now_us());
        assert_eq!(gauge(&METRIC_SESSION_SURB_BUFFER_ESTIMATE, &id), 900.0);
    }

    #[test]
    fn surb_rate_reports_production_over_at_least_one_second() {
        let (id, estimator, _state) = session_with_balancer();

        const START_US: u64 = 1_000_000_000;
        set_snapshot_base(&id, START_US);
        estimator.produced.fetch_add(500, std::sync::atomic::Ordering::Relaxed);
        estimator.consumed.fetch_add(400, std::sync::atomic::Ordering::Relaxed);

        refresh_at(&id, START_US + 500_000);
        assert_eq!(
            gauge(&METRIC_SESSION_SURB_RATE_PER_SEC, &id),
            0.0,
            "half a second is too short a window to publish a rate from"
        );

        refresh_at(&id, START_US + 1_000_000);
        assert_eq!(
            gauge(&METRIC_SESSION_SURB_RATE_PER_SEC, &id),
            500.0,
            "the rate is production alone, not production net of consumption"
        );

        estimator.produced.fetch_add(200, std::sync::atomic::Ordering::Relaxed);
        refresh_at(&id, START_US + 3_000_000);
        assert_eq!(gauge(&METRIC_SESSION_SURB_RATE_PER_SEC, &id), 100.0);
    }

    /// A closed Session leaves the export entirely, rather than reporting zeros under its id.
    #[test]
    fn closing_a_session_removes_its_series_from_the_export() -> anyhow::Result<()> {
        let (id, _estimator, _state) = session_with_balancer();
        record_session_read(&id, 10);
        set_pix_gate_mode(&id, true);
        let session_id: &str = id.as_ref();
        let text = hopr_api::types::telemetry::gather_all_metrics().context("must gather metrics")?;
        assert!(text.contains(&format!("session_id=\"{session_id}\"")));

        remove_session_metrics_state(&id, 0);

        assert_eq!(None, METRIC_SESSION_SURB_BUFFER_ESTIMATE.get(&[session_id]));
        let text = hopr_api::types::telemetry::gather_all_metrics().context("must gather metrics")?;
        let left: Vec<&str> = text
            .lines()
            .filter(|line| line.contains(&format!("session_id=\"{session_id}\"")))
            .collect();
        assert!(left.is_empty(), "series left behind for a closed Session: {left:?}");
        Ok(())
    }

    /// More Sessions over a node's life than the SDK's 2000-series limit per instrument: each one
    /// still gets its own series, because each closed one frees its place (#8305).
    #[test]
    fn sessions_beyond_the_sdk_series_limit_are_still_reported() -> anyhow::Result<()> {
        for _ in 0..2100 {
            let id: SessionId = HoprPseudonym::random();
            initialize_session_metrics(id, HoprSessionConfig::default(), 0);
            record_session_read(&id, 1);
            remove_session_metrics_state(&id, 0);
        }
        let id: SessionId = HoprPseudonym::random();
        initialize_session_metrics(id, HoprSessionConfig::default(), 0);
        record_session_read(&id, 7);

        let text = hopr_api::types::telemetry::gather_all_metrics().context("must gather metrics")?;
        let session_id: &str = id.as_ref();
        assert_eq!(
            Some(7.0),
            series_value(
                &text,
                &format!("hopr_session_transport_bytes_in_total{{session_id=\"{session_id}\"}}")
            )
        );
        assert!(
            !text
                .lines()
                .any(|line| line.starts_with("hopr_session_") && line.contains("overflow"))
        );
        Ok(())
    }
}
