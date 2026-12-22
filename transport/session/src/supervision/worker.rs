//! Per-session actor for the [`SessionPixSupervisor`].
//!
//! The worker serializes lifecycle events through the deterministic core,
//! manages the deadline timer, applies safety-critical gate actions locally,
//! and forwards actions to an external I/O driver.
//!
//! Runtime-agnostic: uses crossfire channels and the runtime prelude from
//! `hopr_utils` so no direct tokio dependency (tests use tokio freely).

use std::{sync::Arc, time::Instant};

use crossfire::{AsyncRx, MAsyncTx, SendError, TrySendError, mpsc::Array};
use futures_time::future::FutureExt as TimeExt;
use hopr_api::types::internal::prelude::HoprPseudonym;
use hopr_protocol_pix::SsaRecoveryProgress;
use hopr_utils::runtime::prelude::spawn;

use super::{
    PixParams, SessionPixAction, SessionPixCloseReason, SessionPixEvent, SupervisorConfig,
    gate::ServiceGate,
    supervisor::{SessionPixSupervisor, emitted_shares_per_ssa},
    telemetry::{PixSessionSnapshot, PixSessionTelemetry},
};

// ---------------------------------------------------------------------------
// Channel type aliases
// ---------------------------------------------------------------------------

type CmdChannel = Array<WorkerCommand>;
type CmdTx = MAsyncTx<CmdChannel>;
type CmdRx = AsyncRx<CmdChannel>;

/// A one-slot wake-up channel: a full slot is a stored permit, so any number of notices coalesce into one.
type WakeChannel = Array<()>;
type WakeTx = MAsyncTx<WakeChannel>;
type WakeRx = AsyncRx<WakeChannel>;

type ActionChannel = Array<SessionPixAction>;
pub type ActionTx = MAsyncTx<ActionChannel>;
pub type ActionRx = AsyncRx<ActionChannel>;

// ---------------------------------------------------------------------------
// SessionPixSupervisorHandle
// ---------------------------------------------------------------------------

/// Cloneable handle to a running `SessionPixWorker`.
#[derive(Clone)]
pub struct SessionPixSupervisorHandle {
    cmd_tx: CmdTx,
    pub(crate) gate: Arc<ServiceGate>,
    /// This Session's share of the node-level PIX aggregates.
    ///
    /// Carried here rather than on `SessionSlot` because the slot already holds this handle, and
    /// both parties that need it can reach it: the worker publishes through its own clone, and
    /// `close_session` releases through the slot's.
    pub(crate) telemetry: Arc<PixSessionTelemetry>,
    /// Wakes the worker for a share-less check, whatever the state of the command channel.
    wake_tx: WakeTx,
}

impl SessionPixSupervisorHandle {
    /// A handle whose commands land in the returned receiver instead of a worker.
    #[cfg(test)]
    pub(crate) fn observable() -> (Self, CmdRx) {
        let (cmd_tx, cmd_rx) = crossfire::mpsc::bounded_async::<WorkerCommand>(64);
        let gate = ServiceGate::new(1, 256);
        let telemetry = Arc::new(PixSessionTelemetry::new(gate.clone()));
        let (wake_tx, _wake_rx) = crossfire::mpsc::bounded_async::<()>(1);
        (
            Self {
                cmd_tx,
                gate,
                telemetry,
                wake_tx,
            },
            cmd_rx,
        )
    }

    /// Send a PIX event to the supervisor, awaiting capacity if the channel is
    /// full.
    ///
    /// Returns `Err` if the worker is no longer running. Backpressures instead
    /// of dropping events, so overflow cannot occur by construction.
    pub async fn send_event(&self, ev: SessionPixEvent) -> Result<(), ()> {
        match self.cmd_tx.send(WorkerCommand::Event(ev)).await {
            Ok(()) => Ok(()),
            Err(SendError(_)) => {
                tracing::warn!("PIX supervisor command channel closed");
                Err(())
            }
        }
    }

    /// Deliver a PIX event without blocking, dropping it if the channel is full.
    ///
    /// Returns `true` if the event was queued.
    ///
    /// The synchronous counterpart to [`send_event`](Self::send_event), and it exists because one
    /// caller cannot await: `close_session_with_reason` is a plain `fn`, reached from the manager's
    /// closure-notification task — which `HoprSession::poll_close` and the empty-read path feed
    /// through a non-blocking channel — from the public synchronous `SessionManager::close_session`,
    /// and from `handle_session_error` on a peer `SessionError`. None of them may park on a worker
    /// that happens to be mid-tick.
    ///
    /// A refusal is not lost work, which is what makes dropping acceptable here where it would not be
    /// for a lifecycle transition. The only event sent this way is
    /// [`SessionPixEvent::SessionClosed`], and its caller treats `false` as "this close was not
    /// answered by the supervisor" and falls back to the immediate teardown that has always been the
    /// behaviour on that path.
    pub fn try_send_event(&self, ev: SessionPixEvent) -> bool {
        self.cmd_tx
            .try_send(WorkerCommand::Event(ev))
            .inspect_err(|e| match e {
                TrySendError::Full(_) => tracing::debug!("supervisor command channel full — dropping event"),
                TrySendError::Disconnected(_) => tracing::warn!("PIX supervisor command channel closed"),
            })
            .is_ok()
    }

    /// Send an action result feedback to the supervisor, awaiting capacity if
    /// the channel is full.
    pub async fn send_action_result(&self, action: SessionPixAction, ok: bool) -> Result<(), ()> {
        match self.cmd_tx.send(WorkerCommand::ActionResult { action, ok }).await {
            Ok(()) => Ok(()),
            Err(SendError(_)) => {
                tracing::warn!("PIX supervisor result channel closed");
                Err(())
            }
        }
    }

    /// Deliver a recovery-progress snapshot without blocking, dropping it if the channel is full.
    ///
    /// Returns `true` if the snapshot was queued.
    ///
    /// Unlike every other event, progress arrives once per acknowledgement batch rather than once
    /// per SSA lifecycle transition, so it is the one input whose rate is set by traffic. Awaiting
    /// capacity for it would put the supervisor's scheduling latency on the acknowledgement path —
    /// where a stall costs share verification throughput for the whole Session.
    ///
    /// Dropping is safe by construction rather than by tolerance: snapshots carry absolute counters,
    /// [`on_recovery_progress`](super::supervisor::SessionPixSupervisor) keeps the maximum it has
    /// seen, and a lower or repeated `useful_shares` is already treated as benign — concurrent
    /// acknowledgement batches make out-of-order snapshots ordinary. A dropped snapshot is therefore
    /// indistinguishable from one that arrived out of order, and the next batch supersedes it.
    ///
    /// The one thing a drop delays is the [`ProgressNotification`](SessionPixAction::ProgressNotification)
    /// that raises the gate's egress credit, so `max_served_without_progress` has
    /// to leave room for a few missed snapshots. Since the command channel is drained by a state
    /// machine that performs no I/O, drops require a genuinely wedged worker.
    pub fn try_send_progress(&self, progress: SsaRecoveryProgress<HoprPseudonym>) -> bool {
        self.cmd_tx
            .try_send(WorkerCommand::Event(SessionPixEvent::RecoveryProgress(progress)))
            .inspect_err(|e| match e {
                TrySendError::Full(_) => tracing::debug!(
                    ssa_id = %progress.ssa_id,
                    "supervisor command channel full — dropping progress snapshot"
                ),
                TrySendError::Disconnected(_) => tracing::warn!("PIX supervisor command channel closed"),
            })
            .is_ok()
    }

    /// Tells the supervisor, without blocking, that the Session's share-less SURB total passed its threshold.
    ///
    /// Never lost: a notice sent while the worker is busy or the command channel is full leaves one permit that the
    /// worker takes on its next wait.
    pub fn notify_shareless(&self) {
        // A full slot already holds a permit, and a disconnected one means the worker is gone.
        let _ = self.wake_tx.try_send(());
    }
}

// ---------------------------------------------------------------------------
// WorkerCommand
// ---------------------------------------------------------------------------

pub enum WorkerCommand {
    Event(SessionPixEvent),
    ActionResult { action: SessionPixAction, ok: bool },
}

#[cfg(test)]
impl WorkerCommand {
    /// The SSA ids of a failed `RequestSsa` result, or `None` for any other command.
    pub(crate) fn failed_request_ssa_ids(&self) -> Option<&[hopr_protocol_pix::SsaId<HoprPseudonym>]> {
        match self {
            Self::ActionResult {
                action: SessionPixAction::RequestSsa { ssa_ids, .. },
                ok: false,
            } => Some(ssa_ids),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// spawn_supervisor_worker
// ---------------------------------------------------------------------------

/// Spawn a supervisor worker and return its handle and action driver receiver.
///
/// The worker reads the Session's share-less SURB `shareless_tally` and applies the allowance for the SURB target
/// its Entry announced.
pub fn spawn_supervisor_worker(
    cfg: SupervisorConfig,
    dims: PixParams,
    pseudonym: hopr_api::types::internal::prelude::HoprPseudonym,
    now: Instant,
    shareless_tally: Arc<super::SharelessTally>,
    announced_surb_target: u64,
) -> (SessionPixSupervisorHandle, ActionRx) {
    let (cmd_tx, cmd_rx) = crossfire::mpsc::bounded_async::<WorkerCommand>(64);
    let (action_tx, action_rx) = crossfire::mpsc::bounded_async::<SessionPixAction>(64);
    let (wake_tx, wake_rx) = crossfire::mpsc::bounded_async::<()>(1);

    let predeposit_budget = std::cmp::min(
        dims.target_useful_shares().saturating_sub(1),
        cfg.max_predeposit_packets,
    );
    let gate = ServiceGate::with_quota(
        predeposit_budget,
        cfg.max_served_without_progress,
        emitted_shares_per_ssa(&dims),
    );
    let telemetry = Arc::new(PixSessionTelemetry::new(gate.clone()));

    let handle = SessionPixSupervisorHandle {
        cmd_tx,
        gate: gate.clone(),
        telemetry: telemetry.clone(),
        wake_tx,
    };

    let (mut supervisor, initial_actions) = SessionPixSupervisor::new(cfg, dims, pseudonym, now);
    supervisor.attach_gate(gate.clone());
    supervisor.attach_shareless(shareless_tally, announced_surb_target);

    // Published here rather than left to the worker's first turn, because the worker is spawned and
    // this function returns before it is scheduled. A Session torn down inside that window —
    // establishment failing after the supervisor is stood up is the realistic way — would have its
    // telemetry released before anything was ever published, and the first batch's `requested`
    // count would be lost along with the census it belonged to.
    //
    // Correct to do before `dispatch`: a fresh supervisor has no funded front, so the initial
    // actions change neither the gate mode nor its exposure, and the worker's own publish after
    // dispatch then finds nothing to move.
    publish_telemetry(&mut supervisor, &gate, &telemetry);

    spawn(worker_loop(
        supervisor,
        cmd_rx,
        action_tx,
        gate,
        telemetry,
        initial_actions,
        wake_rx,
    ));

    (handle, action_rx)
}

// ---------------------------------------------------------------------------
// Worker loop
// ---------------------------------------------------------------------------

async fn worker_loop(
    mut supervisor: SessionPixSupervisor,
    mut cmd_rx: CmdRx,
    action_tx: ActionTx,
    gate: Arc<ServiceGate>,
    telemetry: Arc<PixSessionTelemetry>,
    initial_actions: Vec<SessionPixAction>,
    mut wake_rx: WakeRx,
) {
    // Emit initial actions. `false` says only that a freshly built supervisor has not flagged
    // itself, which it cannot have: `new` does not close. It is not a claim that these actions are
    // non-terminal — `dispatch` reads the payload for that, so a construction-time `Close` would
    // still fail closed here rather than being waved through on the strength of the flag.
    let keep_running = dispatch(&initial_actions, false, &action_tx, &gate);
    publish_telemetry(&mut supervisor, &gate, &telemetry);
    if !keep_running {
        return;
    }

    loop {
        // The level the slot keeps on the gate. A turn that only exists because of a nudge
        // (`SessionPixEvent::DataPlaneChanged`) ends up here; every other turn syncs it again right before
        // it acts (see `sync_detach_level`).
        if !sync_detach_level(&mut supervisor, &action_tx, &gate, &telemetry) {
            return;
        }

        // Two independent timers, one wake-up. The deadline sweep is the lifecycle's, the fill tick
        // is the rate planner's, and neither may starve the other — so the loop always sleeps until
        // the earlier of the two and lets `handle_timers` decide which of them was actually due.
        // `next_fill_tick` is `None` unless there is something to plan or something to stop, so a
        // Session with no funded cycle waits on its command channel exactly as it did before.
        let deadline = match (supervisor.next_deadline(), supervisor.next_fill_tick()) {
            (Some(dl), Some(tick)) => Some(dl.min(tick)),
            (dl, tick) => dl.or(tick),
        };

        if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                if !sync_detach_level(&mut supervisor, &action_tx, &gate, &telemetry) {
                    return;
                }
                let actions = supervisor.handle_timers(now, gate.served_total());
                report_fill_stall(&mut supervisor);
                let keep_running = dispatch(&actions, supervisor.closed, &action_tx, &gate);
                publish_telemetry(&mut supervisor, &gate, &telemetry);
                if !keep_running {
                    return;
                }
                continue;
            }

            let duration = dl.saturating_duration_since(Instant::now());

            match next_wake(&mut cmd_rx, &mut wake_rx)
                .timeout(futures_time::time::Duration::from(duration))
                .await
            {
                Ok(cmd) => {
                    if !process_cmd(cmd, &mut supervisor, &action_tx, &gate, &telemetry).await {
                        return;
                    }
                }
                Err(_) => {
                    if !sync_detach_level(&mut supervisor, &action_tx, &gate, &telemetry) {
                        return;
                    }
                    let now = Instant::now();
                    let actions = supervisor.handle_timers(now, gate.served_total());
                    report_fill_stall(&mut supervisor);
                    let keep_running = dispatch(&actions, supervisor.closed, &action_tx, &gate);
                    publish_telemetry(&mut supervisor, &gate, &telemetry);
                    if !keep_running {
                        return;
                    }
                }
            }
        } else {
            let cmd = next_wake(&mut cmd_rx, &mut wake_rx).await;
            if !process_cmd(cmd, &mut supervisor, &action_tx, &gate, &telemetry).await {
                return;
            }
        }
    }
}

/// Waits for the next command, or for a share-less wake-up, which is returned as the event it stands for.
///
/// `None` means every sender is gone. The wake-up is polled first so that a busy command channel cannot starve it.
fn next_wake(cmd_rx: &mut CmdRx, wake_rx: &mut WakeRx) -> impl Future<Output = Option<WorkerCommand>> {
    use futures::future::{Either, FutureExt, select};

    select(wake_rx.recv(), cmd_rx.recv()).then(|either| async move {
        match either {
            Either::Left((Ok(()), _)) => Some(WorkerCommand::Event(SessionPixEvent::SharelessSurbs)),
            // The wake channel closes with the handles, but commands queued before that still have to be drained:
            // the command channel decides when the worker is done.
            Either::Left((Err(_), cmd)) => cmd.await.ok(),
            Either::Right((cmd, _)) => cmd.ok(),
        }
    })
}

/// Counts a fill stall, if one just began.
///
/// The planner cannot do this itself — it is a pure function of its inputs, and a metric is neither —
/// so the edge is latched there and drained here, in the actor that is allowed to have effects. Not
/// folded into `dispatch`, because the stall is not an action: it produces no work for the driver,
/// only a number for the operator.
fn report_fill_stall(supervisor: &mut SessionPixSupervisor) {
    if supervisor.take_fill_stall() {
        #[cfg(feature = "telemetry")]
        crate::telemetry::pix::record_pix_fill_backoff(crate::telemetry::pix::PixFillBackoff::Stalled);
    }
}

/// Publishes this Session's share of the node-level PIX aggregates.
///
/// Called once per turn, after [`dispatch`] rather than before it, and on the terminal path as well
/// as the ordinary one. Both halves of that matter:
///
/// * *after*, because `dispatch` applies the gate transitions locally before sending anything, and the gate is where
///   the predeposit exposure is read from. Publishing first would report a rotating Session's exhausted predecessor
///   allowance for one more turn.
/// * *on the terminal path too*, because that turn is the one that carries the last `failed`/`recovered` counts, and
///   the worker is about to stop. Returning the gauges to zero is not this function's job —
///   [`PixSessionTelemetry::release`] does that from `close_session`, which knows the Session is gone rather than
///   merely that this worker has stopped.
///
/// Kept out of `dispatch` for the reason `report_fill_stall` is: this produces no work for the
/// action driver, only numbers for the operator, and `dispatch`'s callers hold the supervisor by
/// different borrows.
fn publish_telemetry(
    supervisor: &mut SessionPixSupervisor,
    gate: &Arc<ServiceGate>,
    telemetry: &Arc<PixSessionTelemetry>,
) {
    let snapshot = PixSessionSnapshot {
        share_debt_packets: gate.share_debt(),
        ..supervisor.telemetry_snapshot(gate.predeposit_exposure())
    };
    telemetry.publish(snapshot, supervisor.take_telemetry_events());
}

/// Feeds the supervisor the level of the gate's detached flag if it differs from the one it works to.
///
/// Called right before the worker acts on anything (a command, an event, a timer), because the slot can
/// detach or attach at any moment and an event queued before that would otherwise be acted on with a stale
/// view: a successor request issued during the window. Returns `false` if the worker should stop.
fn sync_detach_level(
    supervisor: &mut SessionPixSupervisor,
    action_tx: &ActionTx,
    gate: &Arc<ServiceGate>,
    telemetry: &Arc<PixSessionTelemetry>,
) -> bool {
    let detached = gate.data_plane_detached();
    if !supervisor.detach_level_differs(detached) {
        return true;
    }
    let actions = supervisor.set_data_plane_detached(detached, Instant::now());
    let keep_running = dispatch(&actions, supervisor.closed, action_tx, gate);
    publish_telemetry(supervisor, gate, telemetry);
    keep_running
}

/// Handle a received command from the handle.
///
/// Returns `false` to signal the worker loop to stop.
async fn process_cmd(
    cmd: Option<WorkerCommand>,
    supervisor: &mut SessionPixSupervisor,
    action_tx: &ActionTx,
    gate: &Arc<ServiceGate>,
    telemetry: &Arc<PixSessionTelemetry>,
) -> bool {
    let cmd = match cmd {
        Some(c) => c,
        None => {
            // All senders dropped — close. Terminal by construction, so `dispatch` is told the
            // supervisor is closed and its `false` is the verdict.
            //
            // Nothing is published: this close is synthesized here rather than by the state machine,
            // so no transition was latched and the census is whatever the previous turn already
            // reported. `release` charges its live cycles when the Session is torn down.
            let actions = vec![SessionPixAction::Close(SessionPixCloseReason::SupervisorUnavailable)];
            return dispatch(&actions, true, action_tx, gate);
        }
    };

    // The slot may have detached or attached while this command waited in the queue: act on the level as it
    // is now, not as it was at the top of the loop.
    if !sync_detach_level(supervisor, action_tx, gate, telemetry) {
        return false;
    }

    let keep_running = match cmd {
        WorkerCommand::Event(ev) => {
            let now = Instant::now();
            let actions = supervisor.handle_event(&ev, now, gate.served_total());
            dispatch(&actions, supervisor.closed, action_tx, gate)
        }
        WorkerCommand::ActionResult { action, ok } => {
            let now = Instant::now();
            let actions = supervisor.action_result(&action, ok, now);
            dispatch(&actions, supervisor.closed, action_tx, gate)
        }
    };

    publish_telemetry(supervisor, gate, telemetry);
    keep_running
}

/// Apply gate control, forward `actions`, then report whether the worker should keep running.
///
/// The four places that produce actions — the two deadline paths in [`worker_loop`] and the two
/// command arms in [`process_cmd`] — all had the same four-way branch spelled out: send, check
/// whether the supervisor closed, poison, return. Fail-close is the property that matters most here
/// and it was stated four times, so a correction to it had to be made four times.
///
/// Poisons the gate on every terminal path, so no caller has to remember to. `closed` is passed
/// rather than read from the supervisor because the callers hold it by different borrows.
///
/// Terminality is derived from the *actions* as well as from `closed`, because the two do not
/// always agree: several handlers return [`Close`](SessionPixAction::Close) without setting the
/// supervisor's flag — both `InvalidTransition` paths in `on_ssa_request_sent`, `CounterRegression`
/// and the share-order verdict in `on_recovery_progress`, and `on_unverifiable_shares`. Two of those
/// are the anti-abuse verdicts. Reading only the flag would send the close, return `true`, and leave
/// the gate open for as long as it takes the action driver to poison it on receipt — which is a real
/// but bounded window, not a correct one. `Close` is also the one action the driver never reports
/// back, so `action_result`'s own close path cannot cover for it.
fn dispatch(actions: &[SessionPixAction], closed: bool, action_tx: &ActionTx, gate: &Arc<ServiceGate>) -> bool {
    // Gate control is local state, not I/O. Apply it before touching the action channel so a safety
    // transition cannot wait behind commitment generation, deposit-data lookup, or a network send in
    // the action driver. Stop at Close to preserve the driver's rule that actions after a close are
    // unreachable; poisoning below is stronger than every gate mode.
    for action in actions
        .iter()
        .take_while(|action| !matches!(action, SessionPixAction::Close(_)))
    {
        match action {
            SessionPixAction::ReleaseService { front, earned, carried } => {
                gate.release_service(*front, *earned, *carried)
            }
            SessionPixAction::WithholdService {
                front,
                carried,
                restore_allowance,
            } => gate.withhold_service(*front, *carried, *restore_allowance),
            SessionPixAction::ProgressNotification { front, earned } => gate.credit_progress(*front, *earned),
            _ => {}
        }
    }

    let terminal = closed || actions.iter().any(|a| matches!(a, SessionPixAction::Close(_)));

    // Sent before the verdict either way: a closing supervisor's last actions carry the reason it
    // closed, and dropping them would leave the driver to infer it.
    let delivered = send_actions(actions, action_tx);
    if terminal || !delivered {
        gate.poison();
        return false;
    }
    true
}

/// Non-blocking forward of actions to the driver.
///
/// On `Disconnected`, the driver is gone — returns `false` so the caller
/// can fail-close.
///
/// On `Full`:
/// - **Coalescible** actions (`ProgressNotification`, `RefreshHeldShares`, `ResendSsaRequest`) are logged + skipped.
///   They are idempotent and safe to drop — the next notification will replace them, and dropping here prevents
///   transient load from killing a healthy session. A dropped re-send costs the batch nothing: the supervisor pushed
///   its commitment deadline when it emitted the action, and its next tick emits another.
/// - **Non-coalescible** actions (every other variant) are treated as fatal. If these cannot be delivered the channel
///   is genuinely wedged.
///
/// A [`WithholdService`](SessionPixAction::WithholdService) that leaves the gate in predeposit mode tells the driver
/// nothing new, so it takes no slot.
fn send_actions(actions: &[SessionPixAction], action_tx: &ActionTx) -> bool {
    for action in actions {
        if matches!(
            action,
            SessionPixAction::WithholdService {
                restore_allowance: false,
                ..
            }
        ) {
            continue;
        }
        match action_tx.try_send(action.clone()) {
            Ok(()) => continue,
            Err(TrySendError::Full(item)) => {
                if is_coalescible(&item) {
                    tracing::trace!(?action, "action channel full, dropping coalescible action");
                    continue;
                }
                tracing::warn!(?action, "non-coalescible action dropped — channel full");
                return false;
            }
            Err(TrySendError::Disconnected(_item)) => {
                tracing::warn!(?action, "action driver disconnected");
                return false;
            }
        }
    }
    true
}

/// Returns `true` for actions that are safe to drop when the action channel
/// is transiently full.
fn is_coalescible(action: &SessionPixAction) -> bool {
    matches!(
        action,
        SessionPixAction::ProgressNotification { .. }
            | SessionPixAction::RefreshHeldShares
            | SessionPixAction::ResendSsaRequest { .. }
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use hopr_api::{
        HoprBalance,
        types::{crypto_random::Randomizable, internal::prelude::HoprPseudonym},
    };
    use hopr_protocol_pix::{SsaId, SsaIndex, SsaRecoveryProgress};

    use super::{
        super::{
            FillRate, PixFillConfig, SAMPLING_INTERVAL,
            gate::{GateBlockReason, GateVerdict},
        },
        *,
    };

    /// The first batch's census and `requested` count survive a Session torn down before its worker
    /// is ever scheduled.
    ///
    /// `spawn_supervisor_worker` returns as soon as the task is queued, and establishment can still
    /// fail after that — rolling the slot back and releasing the telemetry. A release that found
    /// nothing published would suppress the worker's first publish when it finally ran, losing the
    /// allocation this Session had already made.
    #[tokio::test]
    async fn the_initial_census_survives_a_release_before_the_worker_runs() {
        use crate::supervision::telemetry::probe;

        probe::reset();
        let p = HoprPseudonym::random();
        let (handle, _action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        // Nothing has been polled yet: the census must already be published.
        assert_eq!(
            1,
            probe::get("cycles_total/requested"),
            "the first batch's allocation is published before the worker is scheduled"
        );
        assert_eq!(1, probe::get("cycles_active/awaiting_commitment"));
        assert_eq!(1, probe::get("sessions_active/predeposit"));

        // Tear it down in that same window.
        handle.telemetry.release();
        assert_eq!(
            0,
            probe::get("cycles_active/awaiting_commitment"),
            "release must return the census it found"
        );
        assert_eq!(0, probe::get("sessions_active/predeposit"));
        assert_eq!(
            1,
            probe::get("cycles_total/failed"),
            "and charge the cycle that never got anywhere, so requested still balances"
        );
        assert_eq!(
            probe::get("cycles_total/requested"),
            probe::get("cycles_total/recovered") + probe::get("cycles_total/failed"),
        );
    }

    /// Retiring an unfunded front with an unfunded sibling needs a single action slot, as the gate's mode stays.
    #[tokio::test]
    async fn an_unfunded_front_change_takes_no_action_slot() {
        let p = HoprPseudonym::random();
        let now = Instant::now();
        let cfg = SupervisorConfig {
            ssas_per_request: 2,
            max_failed_cycles: 2,
            ..default_cfg()
        };
        let (mut sup, _) = SessionPixSupervisor::new(cfg, dims(), p, now);
        let id = |n: u32| SsaId::new(p, SsaIndex::new(n).expect("index"));
        for n in 1..=2 {
            sup.handle_event(&SessionPixEvent::SsaRequestSent(id(n)), now, 0);
            sup.handle_event(&SessionPixEvent::CommitmentVerified(id(n)), now, 0);
        }
        let actions = sup.handle_event(&SessionPixEvent::DepositObserverClosed(id(1)), now, 0);
        let gate = ServiceGate::with_quota(49, 10, 100);
        let (tx, _rx) = crossfire::mpsc::bounded_async::<SessionPixAction>(1);
        assert!(dispatch(&actions, false, &tx, &gate), "{actions:?}");
    }

    fn default_cfg() -> SupervisorConfig {
        SupervisorConfig {
            ssas_per_request: 1,
            allow_dynamic_ssa_batches: true,
            max_failed_cycles: 1,
            max_ssa_delivery_time: Duration::from_secs(20),
            commitment_recommit_interval: Duration::from_secs(3),
            ssa_request_resend_interval: Duration::from_secs(3),
            max_opening_ssa_request_resends: 2,
            max_deposit_wait: Duration::from_secs(60),
            max_recovery_idle: Duration::from_secs(10),
            max_recovery_silence: Duration::from_secs(120),
            max_shareless_surbs: 20_000,
            max_recovery_time: Duration::from_secs(3600),
            max_off_front_share_fraction: 0.25,
            min_share_order_sample: 16384,
            max_predeposit_packets: 1024,
            max_served_without_progress: 256,
            tombstone_retention_window: Duration::from_secs(30),
            fill: PixFillConfig::default(),
        }
    }

    /// See the identically-named helper in [`super::supervisor`] for why the surplus is non-zero.
    fn dims() -> PixParams {
        PixParams::try_new(10, 5, 7, crate::types::LOCAL_PIX_SUITE).expect("test dimensions must be valid")
    }

    /// Wait for `condition` to hold, failing the test if it never does.
    ///
    /// The worker is a detached task, so every assertion about its effects is really an assertion
    /// that it has been scheduled. A fixed sleep encodes a guess about the scheduler, and the guess
    /// is wrong under CI load or on a busy single-core runner — the test then fails with nothing
    /// wrong in the code. Polling asserts the same property and can only fail if it genuinely never
    /// happens, which is why the deadline is generous: it is reached only on a real failure.
    async fn poll_until(what: &str, mut condition: impl FnMut() -> bool) {
        const DEADLINE: Duration = Duration::from_secs(5);
        tokio::time::timeout(DEADLINE, async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} — not observed within {DEADLINE:?}"));
    }

    #[tokio::test]
    async fn worker_creates_and_forwards_initial_request() {
        let (_handle, action_rx) = spawn_supervisor_worker(
            default_cfg(),
            dims(),
            HoprPseudonym::random(),
            Instant::now(),
            Default::default(),
            0,
        );

        let action = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout waiting for initial action")
            .expect("action stream ended");

        match action {
            SessionPixAction::RequestSsa { ssa_ids, .. } => {
                assert_eq!(ssa_ids[0].ssa_index(), SsaIndex::new(1).unwrap());
            }
            other => panic!("expected RequestSsa, got {other:?}"),
        }
    }

    /// `max_predeposit_packets = 0` must reach the gate as a zero budget.
    ///
    /// The budget is computed here, not in the gate, and nothing else exercises that line with a
    /// zero cap — every other config in the tree sets a four-figure allowance. A `max(1, ..)` or an
    /// off-by-one creeping into it would hand an unfunded Entry service that the Exit had
    /// explicitly declined to offer, and the gate's own tests would still pass.
    #[tokio::test]
    async fn zero_predeposit_config_reaches_the_gate_as_strict_prepay() {
        let cfg = SupervisorConfig {
            max_predeposit_packets: 0,
            // Fill the funded ceiling immediately before recovery. `Recovered` itself must reset
            // it even if the final progress snapshot was dropped.
            max_served_without_progress: 1,
            ..default_cfg()
        };
        let (handle, _action_rx) = spawn_supervisor_worker(
            cfg,
            dims(),
            HoprPseudonym::random(),
            Instant::now(),
            Default::default(),
            0,
        );

        assert_ne!(
            GateVerdict::Admitted,
            handle.gate.try_acquire_sync().expect("a fresh gate is not poisoned"),
            "a strict-prepay gate must refuse the first packet"
        );
        assert_eq!(handle.gate.served_total(), 0);

        // What the action driver does when it carries out `ReleaseService`.
        handle.gate.release_service(hopr_protocol_pix::SsaIndex::MIN, 0, 0);
        assert_eq!(
            GateVerdict::Admitted,
            handle.gate.try_acquire_sync().expect("a funded gate is not poisoned"),
            "funding must open a strict-prepay gate"
        );
        assert_eq!(handle.gate.served_total(), 1);
    }

    /// The configured cap can only lower the predeposit budget, never raise it.
    ///
    /// The other half of the same `min`: `dims()` is 10 × 5, so the dimensions bound the budget at 49
    /// however generous the configuration is. Pinned alongside the zero case so the line is covered
    /// from both directions rather than only where the cap happens to win.
    #[tokio::test]
    async fn predeposit_budget_is_bounded_by_the_ssa_dimensions() {
        let cfg = SupervisorConfig {
            max_predeposit_packets: 10_000,
            ..default_cfg()
        };
        let (handle, _action_rx) = spawn_supervisor_worker(
            cfg,
            dims(),
            HoprPseudonym::random(),
            Instant::now(),
            Default::default(),
            0,
        );

        for i in 0..49 {
            assert_eq!(
                GateVerdict::Admitted,
                handle.gate.try_acquire_sync().expect("a fresh gate is not poisoned"),
                "packet {i} is within `target_useful_shares - 1` and must be served"
            );
        }
        assert_ne!(
            GateVerdict::Admitted,
            handle.gate.try_acquire_sync().expect("a fresh gate is not poisoned"),
            "the budget must stop at `target_useful_shares - 1`, not at the configured cap"
        );
    }

    #[tokio::test]
    async fn dropped_action_driver_fails_closed_and_poisons_gate() {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        // Drop the action receiver — worker should detect and close.
        drop(action_rx);

        poll_until("the gate is poisoned after the action driver is dropped", || {
            handle.gate.try_acquire_sync().is_err()
        })
        .await;

        assert!(
            handle.gate.acquire().await.is_err(),
            "a poisoned gate must refuse the awaiting path too, not only the synchronous one"
        );
    }

    #[tokio::test]
    async fn worker_rearms_strict_prepay_without_waiting_for_the_action_driver() -> anyhow::Result<()> {
        let cfg = SupervisorConfig {
            max_predeposit_packets: 0,
            ..default_cfg()
        };
        let p = HoprPseudonym::random();
        let (handle, _stalled_action_rx) =
            spawn_supervisor_worker(cfg, dims(), p, Instant::now(), Default::default(), 0);
        let first = SsaId::new(
            p,
            SsaIndex::new(1).ok_or_else(|| anyhow::anyhow!("SSA index 1 must be valid"))?,
        );

        handle
            .send_event(SessionPixEvent::SsaRequestSent(first))
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;
        handle
            .send_event(SessionPixEvent::CommitmentVerified(first))
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;
        handle
            .send_event(SessionPixEvent::DepositConfirmed {
                ssa_id: first,
                amount: HoprBalance::new_base(1),
            })
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;

        poll_until("the paid front opens the gate", || handle.gate.funded()).await;
        assert_eq!(GateVerdict::Admitted, handle.gate.try_acquire_sync()?);

        // The receiver remains alive but deliberately unread, modeling an action driver blocked on
        // RequestSsa I/O. Cryptographic recovery alone must keep the gate funded for the bounded
        // predecessor tail.
        handle
            .send_event(SessionPixEvent::Recovered(first))
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;
        poll_until("the recovered predecessor keeps its paid tail open", || {
            handle.gate.funded()
        })
        .await;
        assert_eq!(
            GateVerdict::Admitted,
            handle.gate.try_acquire_sync()?,
            "cryptographic recovery must reopen a gate whose final progress notification was lost"
        );

        // The first successor-bound share is the actual FIFO boundary. Even though that successor
        // is unfunded, the worker must synchronously consume the predecessor receipt and restore
        // strict prepay; waiting for the stalled action driver would leak new service.
        let successor = SsaId::new(
            p,
            SsaIndex::new(2).ok_or_else(|| anyhow::anyhow!("SSA index 2 must be valid"))?,
        );
        handle
            .send_event(SessionPixEvent::RecoveryProgress(SsaRecoveryProgress {
                ssa_id: successor,
                useful_shares: 1,
                shares_seen: 1,
                target_useful_shares: dims().target_useful_shares(),
                recovered_polynomials: 0,
            }))
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;
        poll_until("the unfunded successor closes the gate", || !handle.gate.funded()).await;
        assert_eq!(
            GateVerdict::Blocked(GateBlockReason::PredepositExhausted),
            handle.gate.try_acquire_sync()?,
            "an unfunded successor refuses on its allowance, not on the funded ceiling"
        );
        Ok(())
    }

    #[tokio::test]
    async fn event_sent_via_handle_reaches_core() {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        // Consume initial RequestSsa.
        let _initial = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout")
            .expect("action stream ended");

        // Send SsaRequestSent via the handle — the worker should process it
        // and produce no further actions (event is idempotent).
        let id = SsaId::new(p, SsaIndex::new(1).unwrap());
        handle.send_event(SessionPixEvent::SsaRequestSent(id)).await.unwrap();

        // Give the worker time to process the event.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // No extra actions should appear (idempotent event).
        let maybe_action = tokio::time::timeout(Duration::from_millis(50), action_rx.recv()).await;
        assert!(maybe_action.is_err(), "expected no extra actions");
    }

    #[tokio::test]
    async fn action_result_feedback_processed() {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        // Consume initial RequestSsa.
        let _initial = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout")
            .expect("action stream ended");

        // Send action result for a failed RequestSsa — should trigger close.
        handle
            .send_action_result(
                SessionPixAction::RequestSsa {
                    ssa_ids: vec![SsaId::new(p, SsaIndex::new(1).unwrap())],
                    params: dims(),
                },
                false,
            )
            .await
            .unwrap();

        let close_action = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout")
            .expect("action stream ended");
        assert!(matches!(close_action, SessionPixAction::Close(_)));
    }

    #[tokio::test]
    async fn deadline_via_worker_closes() {
        let mut cfg = default_cfg();
        cfg.max_ssa_delivery_time = Duration::from_millis(10);
        let p = HoprPseudonym::random();
        let (handle, action_rx) = spawn_supervisor_worker(cfg, dims(), p, Instant::now(), Default::default(), 0);

        // Consume initial RequestSsa.
        let _initial = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout")
            .expect("action stream ended");

        // Tell the worker the request was sent so the commitment deadline starts.
        let id = SsaId::new(p, SsaIndex::new(1).unwrap());
        handle.send_event(SessionPixEvent::SsaRequestSent(id)).await.unwrap();

        // Wait for the commitment deadline to expire.
        let close_action = tokio::time::timeout(Duration::from_secs(2), action_rx.recv())
            .await
            .expect("timeout")
            .expect("action stream ended");
        assert!(matches!(
            close_action,
            SessionPixAction::Close(SessionPixCloseReason::CommitmentTimeout)
        ));
    }

    // -----------------------------------------------------------------------
    // H-04 / M-06: Worker termination and channel saturation
    // -----------------------------------------------------------------------

    /// Spawns a worker whose first cycle is funded, its share-less allowance 10, and waits for its close threshold.
    async fn funded_shareless_worker() -> anyhow::Result<(
        SessionPixSupervisorHandle,
        ActionRx,
        Arc<crate::supervision::SharelessTally>,
    )> {
        use anyhow::Context;

        let mut cfg = default_cfg();
        cfg.max_shareless_surbs = 10;
        // No fill tick, so only a wake-up or a command makes the supervisor look at the tally.
        cfg.fill.enabled = false;
        let p = HoprPseudonym::random();
        let tally = Arc::new(crate::supervision::SharelessTally::default());
        let (handle, action_rx) = spawn_supervisor_worker(cfg, dims(), p, Instant::now(), tally.clone(), 0);

        let id = SsaId::new(p, SsaIndex::new(1).context("index")?);
        for ev in [
            SessionPixEvent::SsaRequestSent(id),
            SessionPixEvent::CommitmentVerified(id),
            SessionPixEvent::DepositConfirmed {
                ssa_id: id,
                amount: HoprBalance::new_base(1000),
            },
        ] {
            handle
                .send_event(ev)
                .await
                .map_err(|()| anyhow::anyhow!("worker gone"))?;
        }
        poll_until("the funded front publishes its close threshold", || {
            tally.threshold.load(std::sync::atomic::Ordering::SeqCst) != u64::MAX
        })
        .await;
        Ok((handle, action_rx, tally))
    }

    async fn expect_shareless_close(action_rx: &ActionRx) -> anyhow::Result<()> {
        use anyhow::Context;

        let close = loop {
            let action = tokio::time::timeout(Duration::from_secs(2), action_rx.recv())
                .await
                .context("no close action")?
                .context("action stream ended")?;
            if let SessionPixAction::Close(reason) = action {
                break reason;
            }
        };
        assert_eq!(SessionPixCloseReason::SharelessSurbs, close);
        Ok(())
    }

    /// A share-less notice sent while the command channel is full, with nothing more for the worker to process once
    /// it drains, still closes the Session.
    #[tokio::test]
    async fn a_shareless_notice_on_a_full_channel_still_closes() -> anyhow::Result<()> {
        let (handle, action_rx, tally) = funded_shareless_worker().await?;

        // The single-threaded runtime does not run the worker until the next await, so the channel can be filled.
        tally.total.store(11, std::sync::atomic::Ordering::SeqCst);
        // Results that do not make the supervisor look at the tally, so only the wake-up can close.
        let filler = || WorkerCommand::ActionResult {
            action: SessionPixAction::ResendSsaRequest { ssa_ids: Vec::new() },
            ok: true,
        };
        while handle.cmd_tx.try_send(filler()).is_ok() {}
        handle.notify_shareless();

        expect_shareless_close(&action_rx).await
    }

    /// A share-less notice sent to an idle worker with an empty channel closes the Session.
    #[tokio::test]
    async fn a_shareless_notice_wakes_an_idle_worker() -> anyhow::Result<()> {
        let (handle, action_rx, tally) = funded_shareless_worker().await?;

        tokio::time::sleep(Duration::from_millis(50)).await;
        tally.total.store(11, std::sync::atomic::Ordering::SeqCst);
        handle.notify_shareless();

        expect_shareless_close(&action_rx).await
    }

    /// A command queued just before the last handle drops is still processed.
    #[tokio::test]
    async fn a_command_queued_before_the_last_handle_drops_is_still_processed() -> anyhow::Result<()> {
        use anyhow::Context;

        let (handle, action_rx) = spawn_supervisor_worker(
            default_cfg(),
            dims(),
            HoprPseudonym::random(),
            Instant::now(),
            Default::default(),
            0,
        );
        // The single-threaded runtime does not run the worker until the next await.
        assert!(handle.try_send_event(SessionPixEvent::SessionClosed { drainable_surbs: 0 }));
        drop(handle);

        let close = loop {
            let action = tokio::time::timeout(Duration::from_secs(2), action_rx.recv())
                .await
                .context("no action")?
                .context("the worker dropped the queued command")?;
            if let SessionPixAction::Close(reason) = action {
                break reason;
            }
        };
        assert_ne!(SessionPixCloseReason::SupervisorUnavailable, close);
        Ok(())
    }

    #[tokio::test]
    async fn worker_terminates_when_all_command_senders_dropped() {
        let (handle, _action_rx) = spawn_supervisor_worker(
            default_cfg(),
            dims(),
            HoprPseudonym::random(),
            Instant::now(),
            Default::default(),
            0,
        );

        // Clone the gate before dropping the handle so we can assert the worker
        // poisoned it on exit.
        let gate = handle.gate.clone();

        // Drop the handle — last cmd_tx sender is dropped, cmd_rx yields None.
        drop(handle);

        poll_until("the gate is poisoned after all command senders are dropped", || {
            gate.try_acquire_sync().is_err()
        })
        .await;
    }

    #[tokio::test]
    async fn worker_terminates_when_supervisor_closes_after_event() {
        let mut cfg = default_cfg();
        cfg.max_ssa_delivery_time = Duration::from_millis(10);
        let p = HoprPseudonym::random();
        let (handle, action_rx) = spawn_supervisor_worker(cfg, dims(), p, Instant::now(), Default::default(), 0);

        // Consume initial RequestSsa.
        let _initial = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout")
            .expect("action stream ended");

        // Register the SSA so the commitment deadline starts.
        let id = SsaId::new(p, SsaIndex::new(1).unwrap());
        handle.send_event(SessionPixEvent::SsaRequestSent(id)).await.unwrap();

        // Deadline expires → worker closes.  The Close action proves the worker
        // processed the event and ran the termination path.
        let close_action = tokio::time::timeout(Duration::from_secs(2), action_rx.recv())
            .await
            .expect("timeout waiting for close action")
            .expect("action stream ended before close");
        assert!(
            matches!(
                close_action,
                SessionPixAction::Close(SessionPixCloseReason::CommitmentTimeout)
            ),
            "expected Close due to commitment timeout, got {close_action:?}"
        );
    }

    /// A `Close` the supervisor did not flag itself with must still fail closed.
    ///
    /// Several handlers return [`SessionPixAction::Close`] without setting `supervisor.closed` —
    /// among them the two anti-abuse verdicts. A `dispatch` that reads only the flag sends the close
    /// and then keeps running with the gate open, which is what this pins against. The foreign
    /// pseudonym is the cheapest of those paths to reach: `on_ssa_request_sent` rejects it before it
    /// looks anything up, and returns `InvalidTransition` without touching the flag.
    #[tokio::test]
    async fn a_close_the_supervisor_did_not_flag_still_poisons_the_gate() {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        // Consume the initial RequestSsa so the close below is unambiguous.
        let _initial = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout")
            .expect("action stream ended");

        let foreign = SsaId::new(HoprPseudonym::random(), SsaIndex::new(1).unwrap());
        handle
            .send_event(SessionPixEvent::SsaRequestSent(foreign))
            .await
            .expect("worker must accept the event");

        let close_action = tokio::time::timeout(Duration::from_secs(1), action_rx.recv())
            .await
            .expect("timeout waiting for close action")
            .expect("action stream ended before close");
        assert!(
            matches!(
                close_action,
                SessionPixAction::Close(SessionPixCloseReason::InvalidTransition)
            ),
            "expected Close on a foreign pseudonym, got {close_action:?}"
        );

        poll_until("the gate is poisoned by a close the supervisor did not flag", || {
            handle.gate.try_acquire_sync().is_err()
        })
        .await;
    }

    #[tokio::test]
    async fn worker_terminates_on_action_send_failure() {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        // Drop the action receiver — worker's next send_actions will fail.
        drop(action_rx);

        // Polled on the assertion itself rather than on a proxy, because the worker drops its
        // command receiver only after poisoning the gate. The channel holds 64 and at most one send
        // can land in the window between those two, so this cannot fill it.
        let id = SsaId::new(p, SsaIndex::new(1).unwrap());
        let terminated = tokio::time::timeout(Duration::from_secs(5), async {
            while handle.send_event(SessionPixEvent::SsaRequestSent(id)).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;

        assert!(
            terminated.is_ok(),
            "the worker must exit after a failed action send, which closes the command channel"
        );
    }

    #[tokio::test]
    async fn send_event_on_disconnected_channel_returns_error() {
        let (cmd_tx, cmd_rx) = crossfire::mpsc::bounded_async::<WorkerCommand>(2);
        let gate = ServiceGate::new(1, 256);
        let handle = SessionPixSupervisorHandle {
            cmd_tx,
            gate: gate.clone(),
            telemetry: Arc::new(PixSessionTelemetry::new(gate.clone())),
            wake_tx: crossfire::mpsc::bounded_async::<()>(1).0,
        };

        // Drop the receiver so the channel is disconnected.
        drop(cmd_rx);

        let id = SsaId::new(HoprPseudonym::random(), SsaIndex::new(1).unwrap());
        assert!(handle.send_event(SessionPixEvent::SsaRequestSent(id)).await.is_err());
        assert!(
            handle
                .send_action_result(
                    SessionPixAction::RequestSsa {
                        ssa_ids: vec![id],
                        params: dims(),
                    },
                    true,
                )
                .await
                .is_err()
        );
    }

    // -----------------------------------------------------------------------
    // PD-07: Command-channel backpressure
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn command_channel_backpressures_on_full() {
        // Use a tiny channel (capacity 1) with no worker so events queue up.
        let (cmd_tx, _cmd_rx) = crossfire::mpsc::bounded_async::<WorkerCommand>(1);
        let gate = ServiceGate::new(1, 256);
        let handle = SessionPixSupervisorHandle {
            cmd_tx,
            gate: gate.clone(),
            telemetry: Arc::new(PixSessionTelemetry::new(gate.clone())),
            wake_tx: crossfire::mpsc::bounded_async::<()>(1).0,
        };

        let id = SsaId::new(HoprPseudonym::random(), SsaIndex::new(1).unwrap());

        // First send should succeed immediately.
        handle.send_event(SessionPixEvent::SsaRequestSent(id)).await.unwrap();

        // Second send should fail (channel full, no worker draining).
        let result = tokio::time::timeout(
            Duration::from_millis(50),
            handle.send_event(SessionPixEvent::SsaRequestSent(id)),
        )
        .await;

        // The send should be pending (not complete) since there's no worker
        // to drain the channel. A timeout means it correctly backpressured.
        assert!(result.is_err(), "send_event should backpressure when channel is full");
    }

    #[tokio::test]
    async fn backpressure_releases_when_channel_drained() {
        let (cmd_tx, cmd_rx) = crossfire::mpsc::bounded_async::<WorkerCommand>(1);
        let gate = ServiceGate::new(1, 256);
        let handle = SessionPixSupervisorHandle {
            cmd_tx,
            gate: gate.clone(),
            telemetry: Arc::new(PixSessionTelemetry::new(gate.clone())),
            wake_tx: crossfire::mpsc::bounded_async::<()>(1).0,
        };

        let id = SsaId::new(HoprPseudonym::random(), SsaIndex::new(1).unwrap());

        // Fill the channel.
        handle.send_event(SessionPixEvent::SsaRequestSent(id)).await.unwrap();

        // Spawn a task that will send a second event and wait.
        let parked = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.send_event(SessionPixEvent::SsaRequestSent(id)).await })
        };

        // Give the parked send a moment to register.
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Drain one item from the channel — the parked send should now complete.
        let drained = cmd_rx.recv().await;
        assert!(drained.is_ok(), "expected one command in the channel");

        // The parked send should complete within a reasonable timeout.
        let result = tokio::time::timeout(Duration::from_secs(1), parked).await;
        assert!(result.is_ok(), "parked send should complete after channel is drained");
        assert!(result.unwrap().is_ok(), "send should succeed");
    }

    // -----------------------------------------------------------------------
    // PD-02: Action-channel Full handling
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn coalescible_dropped_on_full_non_coalescible_and_disconnected_are_fatal() -> anyhow::Result<()> {
        use anyhow::Context;

        let (action_tx, _action_rx) = crossfire::mpsc::bounded_async::<SessionPixAction>(1);

        // Fill the channel so the next send hits TrySendError::Full.
        action_tx
            .try_send(SessionPixAction::ReleaseService {
                front: SsaIndex::MIN,
                earned: 0,
                carried: 0,
            })
            .context("filling the action channel before testing saturation")?;

        // Flood with coalescible actions — silently dropped, send_actions
        // returns true (session survives).
        let progress: Vec<_> = (0..100)
            .map(|n| SessionPixAction::ProgressNotification {
                front: SsaIndex::MIN,
                earned: n,
            })
            .collect();
        assert!(send_actions(&progress, &action_tx));

        // A held-shares refresh is telemetry only, and the next one replaces it.
        let refreshes: Vec<_> = (0..100).map(|_| SessionPixAction::RefreshHeldShares).collect();
        assert!(send_actions(&refreshes, &action_tx));

        // A re-send of an unanswered successor request is just as droppable: its deadline was
        // pushed when it was emitted and the next tick emits another, so a full channel costs the
        // batch nothing and must not fail the Session.
        let resends: Vec<_> = (0..100)
            .map(|_| SessionPixAction::ResendSsaRequest {
                ssa_ids: vec![SsaId::new(
                    HoprPseudonym::random(),
                    SsaIndex::new(2).expect("index two is non-zero"),
                )],
            })
            .collect();
        assert!(send_actions(&resends, &action_tx));
        // While the request itself, whose loss the supervisor cannot repair, is not.
        assert!(!send_actions(
            &[SessionPixAction::RequestSsa {
                ssa_ids: vec![SsaId::new(
                    HoprPseudonym::random(),
                    SsaIndex::new(1).expect("index one is non-zero")
                )],
                params: dims(),
            }],
            &action_tx
        ));

        assert!(!send_actions(
            &[SessionPixAction::WithholdService {
                front: None,
                carried: 0,
                restore_allowance: true,
            }],
            &action_tx
        ));

        // Non-coalescible action on the same full channel → returns false
        // (session must be terminated).
        assert!(!send_actions(
            &[SessionPixAction::Close(SessionPixCloseReason::CommitmentTimeout)],
            &action_tx
        ));

        // Disconnected channel — also fatal. Use a separate channel so the
        // sender is still alive but the receiver is dropped.
        let (action_tx2, action_rx2) = crossfire::mpsc::bounded_async::<SessionPixAction>(1);
        drop(action_rx2);
        assert!(!send_actions(&progress, &action_tx2));
        Ok(())
    }

    // ---------------------------------------------------------------
    // PIX fill
    // ---------------------------------------------------------------

    /// Drains the action channel until a `SetFillRate` arrives, or the deadline passes.
    ///
    /// A funded cycle also produces `ReleaseService` and a `ProgressNotification` or two, so a test
    /// that read only the next action would be asserting on whichever one the worker happened to
    /// emit first.
    async fn next_fill_rate(action_rx: &ActionRx, within: Duration) -> Option<FillRate> {
        tokio::time::timeout(within, async {
            loop {
                match action_rx.recv().await {
                    Ok(SessionPixAction::SetFillRate(rate)) => break Some(rate),
                    Ok(_) => continue,
                    Err(_) => break None,
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Funds cycle one through the handle, the way the action driver does.
    async fn fund_first_cycle(handle: &SessionPixSupervisorHandle, p: HoprPseudonym) -> Result<(), ()> {
        let id = SsaId::new(p, SsaIndex::new(1).expect("index one is non-zero"));
        handle.send_event(SessionPixEvent::SsaRequestSent(id)).await?;
        handle.send_event(SessionPixEvent::CommitmentVerified(id)).await?;
        handle
            .send_event(SessionPixEvent::DepositConfirmed {
                ssa_id: id,
                amount: HoprBalance::new_base(1000),
            })
            .await
    }

    /// An event queued before a detach is acted on with the detached level, not the one the worker last
    /// looked at: `AlmostRecovered` queued while the plane is attached, the slot detaching before the worker
    /// runs, must not issue a successor request during the window. It is issued on attach.
    #[tokio::test]
    async fn an_event_queued_before_a_detach_does_not_request_a_successor_during_the_window() -> anyhow::Result<()> {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);
        let first = SsaId::new(p, SsaIndex::new(1).expect("index one is non-zero"));

        let initial = tokio::time::timeout(Duration::from_secs(1), action_rx.recv()).await??;
        assert!(matches!(initial, SessionPixAction::RequestSsa { .. }));
        fund_first_cycle(&handle, p)
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;
        poll_until("the paid front opens the gate", || handle.gate.funded()).await;
        // The worker is idle, parked on its queue: past the top of its loop, with the attached level.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Detach and queue the event in one go, with nothing in between for the worker to run in.
        handle.gate.set_data_plane_detached(true);
        assert!(handle.try_send_event(SessionPixEvent::AlmostRecovered(first)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        while let Ok(action) = action_rx.try_recv() {
            assert!(
                !matches!(action, SessionPixAction::RequestSsa { .. }),
                "no successor request during the window, got {action:?}"
            );
        }

        handle.gate.set_data_plane_detached(false);
        assert!(handle.try_send_event(SessionPixEvent::DataPlaneChanged));
        let attached = loop {
            let action = tokio::time::timeout(Duration::from_secs(2), action_rx.recv()).await??;
            if let SessionPixAction::RequestSsa { ssa_ids, .. } = action {
                break ssa_ids;
            }
        };
        assert_eq!(
            2,
            attached[0].ssa_index().get(),
            "the deferred request goes out on attach"
        );
        Ok(())
    }

    /// The planner is only useful if the worker actually wakes for it.
    ///
    /// Everything else about fill is tested against a supervisor driven by hand with explicit
    /// instants. This is the one property that cannot be: that the worker's own timer — which
    /// previously woke only for lifecycle deadlines, none of which is due within an hour of a cycle
    /// funding — now also wakes for the sampling interval and delivers what the planner decided.
    #[tokio::test]
    async fn the_worker_emits_a_fill_rate_within_two_ticks_of_funding() -> anyhow::Result<()> {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        // Two sampling intervals, so the check spans a tick the planner could have emitted on. At
        // 200 ms the first tick had not happened yet, so the assertion held for a Session that fills
        // everything as readily as for one that fills nothing.
        let initial = next_fill_rate(&action_rx, 2 * SAMPLING_INTERVAL).await;
        assert_eq!(None, initial, "an unfunded Session must not be filled");

        fund_first_cycle(&handle, p)
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;

        let rate = next_fill_rate(&action_rx, 2 * SAMPLING_INTERVAL + Duration::from_secs(1))
            .await
            .ok_or_else(|| anyhow::anyhow!("no fill rate was emitted within two sampling intervals of funding"))?;
        assert!(!rate.is_zero(), "a funded cycle must be filled, got {rate:?}");
        Ok(())
    }

    /// The worker must deliver the zero, and deliver it ahead of the close it accompanies.
    ///
    /// `dispatch` stops applying actions at a `Close` and the driver breaks its loop on one, so a
    /// zero that arrived after would never be applied — the Session would be torn down with its fill
    /// stream still running at whatever rate it was last set to.
    #[tokio::test]
    async fn the_worker_delivers_a_zero_fill_rate_ahead_of_the_close() -> anyhow::Result<()> {
        let p = HoprPseudonym::random();
        let (handle, action_rx) =
            spawn_supervisor_worker(default_cfg(), dims(), p, Instant::now(), Default::default(), 0);

        fund_first_cycle(&handle, p)
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;
        let rate = next_fill_rate(&action_rx, 2 * SAMPLING_INTERVAL + Duration::from_secs(1))
            .await
            .ok_or_else(|| anyhow::anyhow!("fill must be running before the close is meaningful"))?;
        assert!(!rate.is_zero());

        handle
            .send_event(SessionPixEvent::UnverifiableShares {
                ssa_id: SsaId::new(p, SsaIndex::new(1).expect("index one is non-zero")),
                observed_total: 1,
                peer: crate::supervision::test_peer(),
            })
            .await
            .map_err(|()| anyhow::anyhow!("worker stopped"))?;

        let mut saw_zero = false;
        let ordering = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match action_rx.recv().await {
                    Ok(SessionPixAction::SetFillRate(rate)) => saw_zero |= rate.is_zero(),
                    Ok(SessionPixAction::Close(_)) => break saw_zero,
                    Ok(_) => continue,
                    Err(_) => break saw_zero,
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("no close was delivered"))?;

        assert!(
            ordering,
            "the zero fill rate must precede the close on the action channel"
        );
        Ok(())
    }
}
