//! PIX supervision for incoming PIX-enabled sessions.
//!
//! This module implements the **Exit-side** supervision logic for sessions
//! using the Protocol for Incentivization of eXits (PIX).  The Exit node
//! runs a deterministic supervisor that tracks each *Secret Sharing Aggregate*
//! (SSA) through a well-defined lifecycle, enforcing timeouts, deposit
//! sufficiency, recovery progress, and fault tolerances.  Egress data
//! packets are gated behind a concurrent `ServiceGate` that follows the
//! front cycle: bounded predeposit service while it is unfunded and, after
//! it funds, service on the credit its returned shares earn.
//!
//! # Why supervision is needed
//!
//! PIX sessions use SSAs: cryptographic aggregates that distribute the
//! cost of a deposit across many packets sent from the Entry to the Exit.
//! Each SSA requires:
//!
//! 1. A **commitment** from the Entry (polynomial coefficients) that the Exit can verify.
//! 2. A **deposit** to an SSA-specific on-chain address before the Exit fully trusts the SSA.
//! 3. **Recovery** of the SSA shares from data packets as they arrive.
//!
//! Without supervision, a misbehaving or stalled Entry can hold a session
//! slot indefinitely without ever funding or completing recovery — a
//! resource-exhaustion vector.  The supervisor enforces hard per-SSA and
//! per-session bounds so the Exit can reclaim resources deterministically.
//!
//! # Architecture
//!
//! The module is split into three components:
//!
//! | Component | File | Role |
//! |---|---|---|
//! | `SessionPixSupervisor` | `supervisor` | Pure state machine — no I/O, no async, no spawning.  Driven by explicit `Instant` timestamps and service-gate snapshots. |
//! | `ServiceGate` | `gate` | Concurrent, lock-free egress gate.  Before the front funds: bounded predeposit budget.  After it funds: credit earned by that cycle's returned shares, plus a fixed slack, up to its quota.  Callers park on a generation-counter waker. |
//! | `FillPlanner` | `fill` | Pure rate law for the Exit's own keep-alives.  Answers, once a second, how fast this node must send in order for the funded cycle to complete inside its deadline — and emits nothing when the answer has not meaningfully changed. |
//! | Worker loop | `worker` | Per-session actor that bridges the pure supervisor to async reality.  Receives commands via a backpressured channel, manages the deadline and fill timers, applies gate actions synchronously, and forwards actions to the caller. |
//!
//! The [`SlotNotify`](crate::utils::SlotNotify) multi-waker primitive is shared from [`utils`] and used
//! by `ServiceGate` to park and wake callers without a tokio dependency.
//!
//! ## The `SessionPixSupervisor` state machine
//!
//! The supervisor tracks each SSA through these phases:
//!
//! ```text
//! RequestSsa  ──►  SsaRequestSent  ──►  AwaitingCommitment
//!                                          ├── (a successor behind the front, unanswered: every
//!                                          │    ssa_request_resend_interval → ResendSsaRequest, which also
//!                                          │    pushes the commitment deadline; ends once every member has
//!                                          │    reported a commitment part, on reaching the front or coming
//!                                          │    within a delivery window of the paid tail's hard deadline, or
//!                                          │    on a retired member; paused while a lost cycle that would end
//!                                          │    the Session is due within a delivery window)
//!                                          ├── (the opening batch, unanswered: up to
//!                                          │    max_opening_ssa_request_resends ResendSsaRequests at doubling
//!                                          │    gaps from ssa_request_resend_interval, none moving the
//!                                          │    commitment deadline and none due at or after it; ends on the
//!                                          │    same conditions)
//!                                          ├── (CommitmentProgress arms/re-arms the re-request timer)
//!                                          ├── (its expiry → RequestCommitmentRetransmission, bounded)
//!                                          │
//!                                     CommitmentVerified
//!                                          │
//!                                      AwaitingDeposit
//!                                          │
//!                                     DepositConfirmed (≥ expected)
//!                                          │
//!                                        Recovering
//!                                          ├── (idle re-arms when no service)
//!                                          ├── hard deadline is immutable
//!                                          └── progress resets idle timer
//!                                          │
//!                                     Recovered
//!                                          ├── bounded paid FIFO drain
//!                                          ├── successor progress → handoff
//!                                          └── diagnostic tombstone expiry → RetireSsa
//! ```
//!
//! **Key deadlines** (all configurable via [`SupervisorConfig`]):
//!
//! * **Commitment timeout** — time from `SsaRequestSent` to `CommitmentVerified`. Pushed forward by each re-send of an
//!   unanswered successor request that is still behind the front, so that a request the Entry is not yet willing to
//!   admit does not time out while it is not needed; at the front it never moves. The opening batch's never moves
//!   either: its re-sends leave it alone, so an unanswered opening request closes the Session after exactly this time.
//! * **Successor re-send** — time between two sends of an *unanswered* successor `SsaRequest` while an earlier
//!   generation is still being served. Not a deadline either: it emits a repeat and re-arms, never a close. It ends the
//!   moment every member of the batch has reported a commitment part, and it bounds nothing itself — the predecessor's
//!   own clocks do. See [`ssa_request_resend_interval`](SupervisorConfig::ssa_request_resend_interval).
//! * **Opening re-send** — the same repeat for the *opening* request, which has no predecessor to wait for: at most
//!   [`max_opening_ssa_request_resends`](SupervisorConfig::max_opening_ssa_request_resends) of them, with the gap
//!   doubling from the interval, so a first request lost on the return path does not end the Session. It moves no
//!   deadline, and a re-send due at or after the commitment timeout is not sent.
//! * **Commitment re-request** — time a *partially* delivered commitment may go quiet before the missing parts are
//!   asked for again. The one deadline here that is not a deadline: it emits a repair and re-arms, never a close, and
//!   the commitment timeout above remains the bound. It is armed only by `CommitmentProgress`, so a commitment nothing
//!   was ever delivered for never asks — there is no scope for it to name. Bounded by count, at
//!   [`MAX_COMMITMENT_RETRANSMISSIONS`](hopr_protocol_pix::MAX_COMMITMENT_RETRANSMISSIONS), which is what the Entry
//!   will answer.
//! * **Deposit timeout** — time from `CommitmentVerified` to a sufficient deposit.
//! * **Recovery idle** — time without *any share arriving* while service is being consumed. **Service-gated**: if no
//!   packets were served since the last progress snapshot, the timer re-arms instead of closing (prevents a
//!   slow-but-honest Entry from being disconnected). Deliberately not "useful progress": a conforming Entry emits a
//!   whole window's surplus in one run, none of it useful, and treating that as silence closes honest Sessions.
//! * **Recovery silence** — time without *any share arriving* at a funded front cycle, whether or not service is
//!   consumed. Armed with the other recovery clocks and only while fill is enabled, refreshed only when `shares_seen`
//!   advances, never re-armed.
//! * **Share-less SURBs** — not a deadline but a count: once the Entry has supplied more than its share-less allowance
//!   (`max_shareless_surbs`, or twice its largest announced SURB target if larger) without a share since the funded
//!   front cycle's clocks armed, the Session closes. Applies with or without fill.
//! * **Recovery hard deadline** — absolute per-SSA backstop, never extended. This is a resource guard (session slot +
//!   reconstructor memory), not a liveliness mechanism.
//!
//! Both recovery clocks start when the cycle reaches the **paid transport front**, not when its
//! deposit confirms. A batch is served in index order, and the final SURBs buffered for a recovered
//! predecessor still carry that predecessor's shares. The predecessor keeps its original immutable
//! hard clock while this bounded tail drains; the successor's clocks start only when the negotiated
//! remainder is exhausted or funded successor progress proves the FIFO boundary. A queued cycle is
//! therefore not charged for either its batch wait or its predecessor's pipeline delay.
//!
//! **Fault tracking** — an `UnverifiableShares` event closes the Session on arrival, with no
//! tolerance to configure and no running totals to keep: the event means a polynomial's share set
//! failed to open its commitment, which permanently dooms the cycle. Late fault reports against an
//! already terminal SSA are absorbed. Progress is the one narrow exception: the sole immediate
//! recovered predecessor may report its bounded, already-paid FIFO tail. See the configuration
//! section below for why this is not a dial.
//!
//! **Rolling SSAs** — to maintain continuity, the supervisor requests the *next* batch when the
//! current one is "almost recovered" (early threshold reached) or fully recovered, so the commitment
//! and deposit work for the next cycle overlaps the tail of the current one. With a batch, only its
//! **last** cycle may ask: the request flags are per-cycle, so without that gate every member would
//! answer its own early signal with a batch of its own, compounding into `ssas_per_request` batches
//! per batch. The last rather than the first, because a batch is served in index order and gating on
//! the first would ask a whole batch too early. Retiring the cycle holding the gate hands it to the
//! newest survivor, or a batch whose last cycle lost its deposit would strand with no successor.
//!
//! The Entry admits that request only when the predecessor's returned packets have earned it, and
//! drops it otherwise without replying, so asking at the supervisor's own early signal is not the same as being
//! admitted. The supervisor therefore keeps asking while the answer is pending: an **unanswered** batch — one with a
//! member that has reported no `CommitmentProgress` or `CommitmentVerified` since its `SsaRequestSent` — that is
//! still **behind the front** is re-sent every
//! [`ssa_request_resend_interval`](SupervisorConfig::ssa_request_resend_interval), identically and always as a whole,
//! and each re-send pushes the commitment deadlines of the members that have heard nothing to at least `now +
//! max_ssa_delivery_time` (batch-scaled); a member that has reported a part keeps its own clocks. A batch counts as
//! answered only when *every* member has, because the Entry publishes a batch one member after another and a
//! publication cut at a member boundary leaves the later members with nothing while the earlier ones are complete. The
//! Entry's repeat branch publishes only the members it still owes, so repeating the whole batch is harmless. The one
//! exception is a repeat that reaches the Entry more than a few seconds after the batch went out in full. The bursts
//! were then lost after the Entry's transport took them, and the Entry sends the whole burst of every member again,
//! without a second `ReadyToDeposit`, spending one of each cycle's commitment retransmissions. Behind the
//! front means a paid FIFO tail is still draining, or the earliest live cycle belongs to another batch; it is
//! absorbing, so a batch that has reached the front is never re-sent, and its deadline stops moving. The opening
//! request has no predecessor, so it is never behind the front and is covered by a separate, bounded rule: while it is
//! unanswered it is re-sent up to
//! [`max_opening_ssa_request_resends`](SupervisorConfig::max_opening_ssa_request_resends) times, the gap doubling from
//! the interval, with the same stop rule but no deadline push: a re-send due at or after the deadline is not sent, so
//! an opening request that is never answered closes the Session when it would have without re-sends. Without it a first
//! request lost on the return path — an announced relayer that is offline, say — closed the Session on
//! `CommitmentTimeout` although nothing else was wrong. This is a different mechanism from the **deferred** request
//! below, which holds a request *back* until the two-generation reservation has room; the re-send repeats one that has
//! already gone out.
//!
//! For a successor, what bounds it is the predecessor, not the interval (the opening re-sends are bounded by their
//! count): the batch is behind the front only while an earlier generation is live, so the re-sends end with that
//! generation's recovery hard deadline, its service-gated idle deadline, or the paid tail's idle and hard deadlines.
//! `max_served_without_progress` is not one of these: it only halts service, and both idle deadlines are service-gated,
//! so halting service re-arms them rather than closing; the hard deadline, the tail's own for a tail, is the bound that
//! always holds. With a successor the Entry never admits, the Session then ends on those recovery deadlines
//! (`RecoveryIdle`, `RecoveryDeadline`) rather than on `CommitmentTimeout` — but only while the paid tail never runs
//! out, which is what a lossy return path does, since the Exit never sees every share. When the Exit does see every
//! share, `on_recovered_tail_progress` releases the tail, the batch reaches the front, the re-sends stop, and the
//! Session closes on `CommitmentTimeout` within one (batch-scaled) delivery window of the last re-send. The worst case
//! is a predecessor that stays alive and idle for its whole `max_recovery_time` of four hours: about 4800 re-sends at
//! the 3 s default, one SURB each. Two assumptions are the operator's. The re-sent request carries the deposit data the
//! pool supplied the first time, which this node cannot read, so the pool is assumed to keep it valid for as long as
//! the request is outstanding; and each re-send refreshes the Exit's pending reconstructor registration, which the
//! validated interval keeps alive across one missed re-send (twice the interval is under
//! `incomplete_commitment_lifetime`). A re-send is coalescible, so one dropped on a full action channel refreshes
//! nothing; this assumes the driver otherwise keeps up, and a longer run of dropped re-sends can still let the
//! registration lapse. The driver then reports it gone, the re-sends end and the batch is left to its own deadline;
//! nothing is sent in that case, so nothing is stranded.
//!
//! Two ends of the whole Session can be read off the Exit's own clocks, and the re-sends yield to both: a re-send
//! admitted with less than a delivery window left before one would be answered by an Entry that has been told to fund
//! a cycle the Exit will not be there to reconstruct. They differ in whether they can be taken back. The paid tail's
//! hard deadline closes the Session on `RecoveryDeadline` directly and is immutable: while it falls within one
//! (batch-scaled) delivery window the batch is treated as being at the front for good — no re-send, no deadline push —
//! and is left to its own deadline, with the Session ending when it was going to anyway.
//!
//! The other is a lost cycle. Once the failure allowance (`max_failed_cycles`) is spent, so that the next lost cycle
//! ends the Session, the expiry of any live cycle's non-service-gated deadline — its commitment, deposit or recovery
//! hard deadline — does, whichever batch it belongs to; the one exception is the members of the re-sent batch that
//! have reported nothing, whose deadlines the re-send itself pushes. Before the allowance is spent a lost cycle is
//! merely retired, so those deadlines foresee nothing. This end only *pauses* the re-sends, because the deadlines are
//! not final: a reported member's commitment deadline clears when its commitment verifies and its deposit deadline when
//! it is funded, and neither ends the Session. While one falls within the window nothing is re-sent and nothing is
//! pushed, but the state is kept and a later tick looks again, so re-sending resumes once it is gone. Ending the
//! re-sends for good would leave a member the Entry still owes unasked, to time out in a Session they could have
//! saved. If the pause outlasts the deadlines of the members that have reported nothing they expire, and with the
//! allowance spent that ends the Session as it would have without any re-send.
//!
//! The rest are not foreseeable. A re-send already in flight when the Exit gives up on the batch for a reason it
//! cannot schedule — an operator close or drain, a protocol fault, a stall
//! of a service-gated idle clock (the paid tail's, or a live cycle's `RecoveryIdle`, which re-arms instead of closing
//! while no service is consumed and so is no certain end), or a cycle lost for a reason that is not a deadline (its
//! deposit observer closing) — can still be admitted by the Entry after the Exit has torn down, and the Entry then
//! announces a deposit for a cycle the Exit can no longer reconstruct. The window is one re-send interval plus
//! transit; it is the price of not letting a refused request time out.
//!
//! The Entry's finishing of a publication the transport cut short has the same exposure and a longer window. Such a
//! cycle is answered, on its next repeat or its next scoped re-request, with a whole burst and the `ReadyToDeposit` it
//! never emitted. The Exit's re-request timer asks until just before the cycle's commitment deadline and does not move
//! it, so a resumed burst — or a repeat that was delayed on the way — can arrive after the Exit has retired the cycle,
//! and the Entry then announces a deposit for an address nobody can reconstruct. That timing is the re-request's and is
//! unchanged here. A re-send is a second source of the same thing: re-sends go on up to the deadline of a member that
//! has reported a part, which the tick does not push, so the last one — emitted up to one re-send interval before the
//! Exit retires that member and ends the re-sends — can resume and announce it after the fact. Once the failure
//! allowance is spent that member's deadline is a foreseeable end of the Session and the re-sends pause a window before
//! it; until then losing it only retires it, and the exposure stands.
//!
//! Allocation independently enforces the reservation: at most
//! `MAX_OVERLAPPING_BATCHES` generations and
//! `MAX_OVERLAPPING_BATCHES × ssas_per_request` live cycles may own reconstructor state. If the
//! early signal arrives while both generations are still live, the supervisor records the owed
//! request and retries it only after one generation releases its heavyweight cycle state. Recovered
//! supervisor tombstones do not count because full recovery removes their heavyweight reconstructor
//! state; one constant-bounded per-Session tail receipt is tracked separately.
//!
//! ## The `ServiceGate` — egress gating
//!
//! Every egress data packet from the Exit back to the Entry must pass
//! through the `ServiceGate` via `acquire`:
//!
//! ### Pre-funding (predeposit)
//!
//! While the current front cycle is unfunded, a provisional budget lets the Exit answer the Entry
//! for a bounded number of packets, so that the application is not held up for as long as an
//! on-chain deposit takes to confirm. The initial front starts with this allowance; a successor gets
//! a fresh allowance after its predecessor was funded and leaves the front, whether by recovery or a
//! tolerated failure. A failed funded cycle has already cost the Entry its full deposit, and
//! `max_failed_cycles` bounds how often that can happen. Losing an unfunded front does not mint
//! another grant. The budget is
//! `min(target_useful_shares - 1, max_predeposit_packets)`; at production dimensions the first term
//! is in the hundreds of thousands, so the configured cap is what binds and the `min` only matters
//! for the small dimensions used in tests.
//!
//! When the budget is exhausted, `acquire` parks the caller on a
//! `SlotNotify` future. A concurrent `release_service`, `withhold_service`,
//! `credit_progress`, or `poison`
//! wakes all parkers.
//!
//! ### Strict prepay (`max_predeposit_packets = 0`)
//!
//! Zero is a supported setting, and it means the Exit serves nothing against any unfunded front:
//! the first egress data packet parks, and the Entry has to commit and fund that cycle before a
//! single payload byte flows back to it. The rule is restored on every paid rotation rather than
//! applying only to the Session's first SSA.
//!
//! This does not deadlock, because nothing on the path to funding passes through the gate:
//!
//! * The `SsaRequest` goes out on the [`SessionManager`]'s own message sender, not the Session's gated sink.
//! * The Entry's commitment travels Entry→Exit, and the deposit is on-chain.
//! * The SURB-level keep-alive stream is deliberately left ungated, precisely so an exhausted budget cannot silence the
//!   signal that keeps the Session fundable. Under strict prepay this carries more weight than it does at a non-zero
//!   budget: with no egress at all, the keep-alives are the *only* traffic reaching the Entry, and therefore the only
//!   thing resetting the idle timer on the Entry's own session slot. An operator who both sets this budget to zero and
//!   disables `surb_balance_notify_period` gives the Entry nothing to stay alive on, and it will evict the Session
//!   before a deposit can land.
//!
//! So the Entry can always be asked for a deposit and can always answer, whatever the budget is.
//! What a zero budget costs is latency, not liveness: the application stalls until the deposit
//! confirms, instead of proceeding optimistically. If the deposit never arrives, the deposit
//! deadline closes the Session and `poison` fails the parked writer rather
//! than leaving it pending.
//!
//! ### Post-funding (credit)
//!
//! Once the current front's deposit is confirmed and the supervisor emits `ReleaseService`, the
//! gate flips to funded mode. It then admits a packet only while the packets served for the front
//! stay below its credit: the shares the Entry has returned, scaled to the cycle's emission quota,
//! plus `max_served_without_progress` as slack, as a defense-in-depth backstop even when the
//! supervisor's service-gated idle timer is alive. Only progress from that funded front—or from its
//! sole bounded recovered predecessor while the FIFO drains—emits `ProgressNotification` and raises
//! the credit; unfunded, off-front, older, or over-budget progress cannot buy service. A rotation to
//! an unfunded successor emits `WithholdService` and restores the bounded allowance. A funded
//! successor stays open, but another `ReleaseService` starts its credit afresh at the slack.
//!
//! Packets that cannot bring back a share of the cycle count towards its quota but not towards the
//! slack, or an honest Session could park with no share left to come. There are two kinds: those
//! served in predeposit, which often spend SURBs from before the commitment, and those a successor
//! spends on what its predecessor left queued. The second arises when a recovered predecessor has used
//! up `quota + slack`: it then hands over at once, and `ReleaseService` reports how many of its shares
//! never came back, honoured up to the predeposit budget.
//!
//! The gate is implemented with lock-free atomics and CAS loops.  It uses
//! the generation-counter `SlotNotify` to avoid the two classic
//! race conditions of waker-vector approaches:
//!
//! 1. **Latent wake** — notification between future creation and first `poll()` is caught because the generation was
//!    captured at creation time and compared on `poll()`.
//! 2. **Spurious `Ready`** — a second `poll()` of an already-registered future re-checks the generation; if unchanged
//!    it stays `Pending`.
//!
//! ## Fill — keeping a funded cycle on course
//!
//! Everything above is a rule for *stopping*. This is the one rule for going, and it exists because
//! the rules for stopping cannot be met by an idle Session.
//!
//! ### What goes wrong without it
//!
//! A PIX Exit is paid per **return** packet. Each Exit → Entry packet spends one SURB carrying one
//! share, and a funded cycle recovers — unlocks the deposit key it has already been paid for — only
//! once `polys × (threshold + surplus)` of them have gone back. That is 454 656 packets at the shipped
//! dimensions. Nothing in the protocol makes the *application* send them:
//!
//! * an idle VPN client sends nothing at all;
//! * a tunnel between keystrokes sends a handful a minute;
//! * any client that reads more than it writes returns fewer packets than it receives, by definition.
//!
//! Each of those leaves the Exit holding a cycle it was paid for and cannot complete.
//! [`max_recovery_time`](SupervisorConfig::max_recovery_time) then retires the cycle, which closes the Session
//! once [`max_failed_cycles`](SupervisorConfig::max_failed_cycles) is exceeded or no live cycle is left, and
//! because the deposit address derives from the client's and the server's commitments *together*, the money
//! is stranded rather than refunded. At production geometry the boundary is about 32 return packets
//! per second averaged over a whole cycle — which is not a light client, it is a saturated one.
//!
//! So the Exit sends its own. The rate is planned once per `SAMPLING_INTERVAL`:
//!
//! ```text
//! E          = polys × (threshold + surplus)                          packets in one cycle
//! target     = the recovered predecessor's paid FIFO tail if there is one, else the earliest
//!              live cycle that is both funded and clocked, else none → rate 0
//! remaining  = (E − shares seen on the target) × (1 + loss_margin)
//! finish_by  = target.hard_deadline − (1 − finish_fraction) × max_recovery_time
//! required   = remaining / max(finish_by − now, SAMPLING_INTERVAL)     packets/s
//! organic    = EMA over ORGANIC_WINDOW of the service gate's counter   packets/s
//! fill       = clamp(required − organic, heartbeat, max_rate)
//! ```
//!
//! Both of the middle two lines change for a *drain*, which is the same law over a Session that has
//! already been closed — see "Draining a closed Session" below.
//!
//! The tail wins over the successor whenever it exists, for two reasons that point the same way: its
//! SURBs sit ahead of the successor's in the Exit's own buffer, so packets sent now carry *its*
//! shares; and it holds the binding deadline, since the successor's clocks are deliberately not armed
//! until the tail is exhausted.
//!
//! ### Why it is the keep-alive message
//!
//! Fill reuses the Exit's SURB-level keep-alive rather than introducing a message of its own, and the
//! two share one stream and one rate controller running at the faster of the two. Every shipped Entry
//! already parses that message, already counts it as a consumed SURB so its balancer refills, and
//! already credits it as service against the successor gate — so an Exit that fills needs nothing new
//! from its peer. A new flag bit would have been worse than useless: keep-alive flag decoding used to
//! be strict, so a bit an older Entry did not recognise made the whole message fail to parse.
//!
//! ### What bounds it
//!
//! A rule that *sends* is the one rule in this module that could be turned against the node running
//! it, so it is bounded four times over:
//!
//! | Bound | What it stops |
//! |---|---|
//! | [`max_rate`](PixFillConfig::max_rate) | The instantaneous cost of one Session. Validated *upwards* too — `validate_incoming_session_pix_config` refuses a ceiling below the rate the widest accepted quota needs, because a filler that cannot finish is worse than none. |
//! | [`min_surb_reserve`](PixFillConfig::min_surb_reserve) | Fill spending the SURBs the Session needs for its own replies. Not an optimisation: a return packet that finds no SURB holds every packet this node originates for `surb_resolution_wait`, so an over-eager filler stalls the Session it is saving. The SURB-level notification is exempt from the reserve, being the message that asks for more, but it still needs an Entry that refills and at least one SURB (see `PixFillControl::admit`). A ceiling rather than the figure used — the buffer it is measured against is the Entry's choice, so the effective reserve is never more than a quarter of the target the Entry announced. |
//! | The stall rule | A doomed cycle burning `max_rate × max_recovery_time`; a share-less SURB supply is ended by [`max_shareless_surbs`](SupervisorConfig::max_shareless_surbs). Once the target has not moved for [`max_recovery_idle`](SupervisorConfig::max_recovery_idle), fill drops to its heartbeat until the cycle moves again. |
//! | The existing deadlines and the service gate | Unchanged. Fill is not a way around the backstop: an Exit with nothing to send strands exactly as it did before. |
//!
//! The stall rule cannot be delegated to `max_recovery_idle` itself, and that is worth being explicit
//! about (the share-less count closes a funded front cycle's Session at its allowance). The idle rule
//! re-arms whenever no *gated* service was consumed since the last progress, and fill bypasses the gate exactly as the
//! keep-alive stream it reuses does — so a Session whose only traffic is fill looks perfectly quiet to it and it never
//! fires. The stall rule is the bound the gate-based one cannot supply.
//!
//! ### What it costs the client
//!
//! One cycle's quota per deadline while idle, and nothing at all while the application is busier than
//! the required rate. The client accepts that as the price of a Session whose cycles complete, and
//! funds successors as it would have.
//!
//! ### Draining a closed Session
//!
//! Fill answers a Session that has nothing to say. This answers one that is no longer there.
//!
//! A PIX Session can end at the Exit long before its funded cycle does, by three routes that all
//! arrive at the same place: the session server closes the `HoprSession` (`WriteClosed`/`EmptyRead`),
//! the operator calls `SessionManager::close_session`, or the peer sends a `SessionError`. Until
//! now each of those tore the Session down at once, taking the action driver's commitment guards and
//! the reconstructor state with it. If the Exit was already holding enough SURBs to finish the cycle,
//! the deposit both sides paid for was stranded — the address derives from the two commitments
//! together, so nothing refunds it.
//!
//! So the Exit keeps draining, under [`fill.drain_after_close`](PixFillConfig::drain_after_close),
//! and only when the arithmetic says the drain can finish:
//!
//! ```text
//! remaining = E − largest_shares_seen(target)
//! drain iff estimated_surbs − min_surb_reserve ≥ remaining
//! ```
//!
//! The target is the earliest live cycle, and only if it is both funded and clocked — the same cycle
//! fill would have been working for. A Session with no funded cycle, or one whose front has already
//! recovered and left a paid FIFO tail behind, has nothing a drain could buy and closes at once with
//! `SessionPixCloseReason::SessionClosed`.
//!
//! Three things about that predicate are deliberate. The estimate is an **upper** bound — ring-buffer
//! overwrites, store eviction and invalidated relayers are all unobserved — so `remaining` carries no
//! loss margin to go with it; in-flight packets are already subtracted from the estimate, and full
//! recovery needs fewer than `E` shares, so both errors point the conservative way. The reserve stays
//! in force for the whole drain, because the failure it prevents is worse than a lost deposit: a
//! return-routed packet that finds no SURB holds *every* packet this node originates for
//! `surb_resolution_wait`. And the SURB-level notification — the one packet the reserve exempts — is
//! switched **off** for the duration, since the reason for the exemption is that it asks for more
//! SURBs on behalf of a Session that is gone: the Entry itself very likely still exists, but nothing
//! is left there to act on the request, so no refill ever answers it.
//!
//! The rate law is the same one, with the two terms that assume a live Session taken out:
//!
//! ```text
//! required = remaining × (1 + loss_margin) / SAMPLING_INTERVAL   -- no aim point; nothing to pace for
//! fill     = clamp(required, heartbeat, max_rate)                -- no organic; nothing left to contribute
//! ```
//!
//! Pacing a cycle to its aim point only makes sense while the Session is there to be paced, and
//! subtracting organic egress only makes sense while an application is there to provide it. After the
//! close neither is true — `served_total` is frozen for good — so a drain asks for its whole remainder
//! at once and `max_rate` is what actually sets the pace. Leaving the subtraction in would have been
//! worse than untidy: a client that hangs up on a cycle it has all but paid off leaves a small
//! remainder against a still-high average, which suppresses the drain to its heartbeat for the whole
//! of the averaging window — the one case the drain is most clearly worth doing. The stall rule is the
//! one bound that does **not** step aside: it costs a progressing drain nothing and it is all that
//! stands between a doomed one and `max_rate` sustained until a deadline fires.
//!
//! What a drain does not do is carry the Session on in any other respect. It retires every sibling
//! cycle immediately (they are queued behind the target and can receive nothing while it drains) and
//! it never asks for a successor, on any route into the request — there is no Session left to serve a
//! successor's quota, so ordering one would commit the Entry to a deposit against a cycle that could
//! never be served. It ends with `SessionPixCloseReason::Drained` when the cycle recovers, and with
//! `RecoveryIdle` or `RecoveryDeadline` when it does not: `max_recovery_idle` stops being
//! service-gated while draining, because a drained Session consumes no gated service ever again and
//! the re-arm would otherwise never fire. The Session slot survives on its `time_to_idle`, which
//! every progress event refreshes, so a productive drain keeps its slot and a stalled one is closed
//! by the idle deadline long before the 180 s eviction — which remains the backstop.
//!
//! Two cases are deliberately excluded. **Idle eviction** does not drain — it reaches the cache's own
//! listener rather than any of the close paths above — and that is the right answer rather than an
//! omission: a filling Session's slot is refreshed by every progress event, so reaching the eviction
//! at all means the cycle was already starved or stalled. A second explicit close of a *draining*
//! Session forces the teardown for a different reason: it is the operator's way to overrule the
//! drain. And a funded successor that has not yet reached the front, or a recovered predecessor's
//! paid tail, is never drained for: a production SURB buffer is at most ten thousand deep and a cycle
//! is 160 000–455 000 packets, so it could not cover a second one.
//!
//! ## The Worker — bridging pure logic to async
//!
//! `spawn_supervisor_worker` creates the `SessionPixSupervisor`,
//! the `ServiceGate`, and a bounded async command channel.  It returns
//! a `SessionPixSupervisorHandle` (cloneable, for sending events) and an
//! `ActionRx` receiver (for driving actions).
//!
//! The worker loop:
//!
//! 1. Reads the earlier of the next deadline and the next fill tick from the supervisor.
//! 2. If it has already passed, calls `handle_timers` immediately.
//! 3. Otherwise, waits on the command channel with a timeout set to the remaining duration.
//! 4. On command received → calls `handle_event` or `action_result`.
//! 5. On timeout → calls `handle_timers`, which runs the deadline sweep first and then the fill tick if one is due. The
//!    order matters: the sweep is what arms a promoted cycle's clocks and consumes a spent FIFO tail, so a tick that
//!    ran first would plan against a lifecycle one interval out of date.
//! 6. Applies gate-control actions immediately, then forwards all actions to the action channel (non-blocking
//!    `try_send`).
//!
//! A Session with no funded cycle to fill for schedules no tick at all, so the loop's behaviour is
//! byte-for-byte what it was before fill existed until the first deposit confirms.
//!
//! **Coalescing** — `ProgressNotification`, `RefreshHeldShares` and `ResendSsaRequest` actions are
//! coalescible: when the action channel is transiently full, they are dropped rather than
//! blocking or failing the worker. The gate has already consumed the notification locally, and the
//! next forwarded notification replaces it for observers; a dropped refresh leaves the held-shares
//! gauge to the next one. A dropped re-send is equally harmless: the supervisor pushed the batch's
//! commitment deadline when it emitted the action, and the next tick emits another.
//!
//! All other actions (`RequestSsa`, `RequestCommitmentRetransmission`, `ReleaseService`,
//! `WithholdService`, `RetireSsa`, `SetFillRate`, `Close`) are non-coalescible — if they cannot be
//! delivered, the channel is genuinely wedged and the worker fails the session. `SetFillRate` belongs on that side of
//! the line even though it arrives on a timer: the planner's hysteresis means it will not re-emit a value it
//! believes is already applied, so a dropped change is not replaced by the next one — and the worst
//! case is a dropped zero, which leaves a Session filling for a cycle that no longer exists.
//!
//! ## Integration with [`SessionManager`]
//!
//! ### Exit side (incoming sessions)
//!
//! When `handle_incoming_session_initiation` processes a session request
//! with `Capability::UsePIX`:
//!
//! 1. Validates the offered PIX parameters (polys, threshold, quota range).
//! 2. Spawns the supervisor worker via `spawn_supervisor_worker` (this emits the initial `RequestSsa` action and
//!    creates the gate).
//! 3. Reads the initial action, calls `send_ssa_request` on the wire, and notifies the supervisor of `SsaRequestSent`.
//! 4. Stores the supervisor handle and gate in the session slot (via `OnceLock`).
//! 5. Constructs the [`HoprSession`] — the egress adapter acquires the gate on every outgoing data packet.
//! 6. After session publication, spawns the **action driver task** that receives actions from `ActionRx`. Gate control
//!    has already happened in the worker; the driver performs I/O and records the gate-mode telemetry:
//!
//!    | Action | Behaviour |
//!    |---|---|
//!    | `RequestSsa` | Calls `send_ssa_request`, feeds back result to supervisor. Tracks each SSA in `SsaCommitmentGuard` for Drop-safe cleanup. |
//!    | `RequestCommitmentRetransmission` | Calls `send_commitment_retransmission_request`, which reads the missing scope from the reconstructor and asks the Entry for it. Registers nothing and reports nothing back: it repeats on its own interval and the commitment deadline is the backstop. |
//!    | `ResendSsaRequest` | Sends the stored `SsaRequest` of the last `RequestSsa` again, byte for byte, via the Session's reply routing. Never goes through `send_ssa_request`, which would register a second Exit commitment and, on failure, close the Session. Reads the reconstructor's registration of every member first — which also keeps each from idling out — and reports a failed result, without sending, if the ids are not the last request's, a registration is gone, or every member's commitment is already complete (a member that is complete while another is not is no reason to stop: the batch is re-sent whole). A send error is logged and dropped; `SsaRequestSent` is never reported. |
//!    | `ReleaseService` | Worker calls `gate.release_service()`; driver records funded telemetry. |
//!    | `WithholdService` | Worker calls `gate.withhold_service()`; driver records unfunded telemetry. |
//!    | `ProgressNotification` | Worker calls `gate.credit_progress()`; the driver refreshes the `hopr_pix_held_shares` gauge from the reconstructor, and does no other I/O. |
//!    | `RefreshHeldShares` | Telemetry only: the driver refreshes the `hopr_pix_held_shares` gauge as for `ProgressNotification`; the worker leaves the gate alone. |
//!    | `RetireSsa` | Calls `share_processor.retire_ssa`, aborts the deposit observer task. |
//!    | `SetFillRate` | Applies the rate to the Session's shared keep-alive controller and records the gauge. |
//!    | `Close` | Silences fill, poisons gate, retires all SSAs, publishes close metric, removes session slot. A close that ends a *drain* is an ordinary outcome rather than a failure: it is logged as information and the Entry is sent no failure notice, since the notice is return-routed and the Session it would report on is already gone — sending it would only spend a SURB out of a buffer that may be empty. |
//!
//! 7. PIX protocol events from the packet pipeline arrive via `dispatch_pix_event` and are forwarded to the supervisor
//!    as `SessionPixEvent::RecoveryProgress`, `UnverifiableShares`, `AlmostRecovered`, or `Recovered`.
//! 8. When the Exit first learns an SSA's deposit address, a `PixDepositObserver` task forwards every confirmation on
//!    the deposit channel as `DepositConfirmed` until the upper layer drops the sender. It then always reports
//!    `DepositObserverClosed`. The supervisor ignores this event for a funded cycle — one with at least one non-zero
//!    confirmation forwarded — and the observer logs that deposit channel ending at DEBUG. The observer warns only when
//!    no non-zero confirmation was forwarded: an unfunded cycle still awaiting its deposit is written off by the
//!    supervisor, which logs "closing PIX SSA".
//! 9. `SessionPixEvent::SessionClosed` is the one event that does not come from `dispatch_pix_event`. The manager's own
//!    close paths raise it, from `begin_surb_drain`, and the supervisor answers by either draining the funded cycle or
//!    closing at once — see "Draining a closed Session" above.
//!
//! ### Entry side (outgoing sessions)
//!
//! The Entry does **not** run a supervisor — the Exit is authoritative for
//! lifecycle decisions.  The Entry creates a session slot when
//! `new_session()` succeeds, but the slot's `pix_supervisor` and
//! `pix_egress_gate` remain unpopulated.  On receiving an `SsaRequest`
//! from the Exit, the Entry generates its client commitment via the
//! share generator, sends the commitment messages, and emits
//! `ReadyToDeposit` so the caller can fund the deposit address.
//!
//! ## Lifecycle sketch (Exit side)
//!
//! ```text
//! Session Initiation (Entry→Exit, with UsePIX flag)
//!     │
//!     ▼
//! handle_incoming_session_initiation
//!     │  validate PIX params
//!     │  spawn supervisor (emits initial RequestSsa)
//!     │  send SsaRequest on the wire
//!     │  install gate & handle in slot
//!     │  construct HoprSession (egress adaptor acquires gate)
//!     │  spawn action driver
//!     ▼
//! ┌────────────────────────────────────────────────────┐
//! │  Ongoing lifecycle (concurrent)                    │
//! │                                                    │
//! │  Entry → CommitmentVerified  → supervisor          │
//! │  Entry → DepositConfirmed    → supervisor (via     │
//! │                                PixDepositObserver) │
//! │  Packets → share_processor   → RecoveryProgress    │
//! │  Action: ReleaseService       → gate.release_service│
//! │  Action: WithholdService      → gate.withhold_service│
//! │  Action: ProgressNotification → gate.credit_progress│
//! │  Action: RequestSsa (next)   → send on wire        │
//! │  Action: RetireSsa           → reconstructor.retire│
//! │  Action: Close               → poison + teardown   │
//! └────────────────────────────────────────────────────┘
//! ```
//!
//! # Configuration
//!
//! ## What each parameter prevents
//!
//! Every field of [`SupervisorConfig`], the failure it exists to stop, and what shipping default it
//! carries. Nothing here is a preference: each one is the only thing standing between the Exit and a
//! specific way of taking service without paying for it.
//!
//! | Parameter | Default | What it prevents |
//! |---|---|---|
//! | `ssas_per_request` | 1 | Nothing by itself — an exposure dial. With dynamic batching it is the largest batch the Exit may derive; otherwise it is the exact batch size. Raising it amortises the request round trip over several cycles, at the price of multiplying the *unfunded* exposure to that many quotas, and it scales the two deadlines below. |
//! | `allow_dynamic_ssa_batches` | true | Lets a sub-range per-SSA offer satisfy `quota_range` by committing to the smallest batch whose total quota enters the range. Disable it to retain the fixed-batch, per-SSA admission rule. |
//! | `max_failed_cycles` | 1 | An Entry losing one cycle per batch indefinitely while a single funded sibling holds the Session open. One loss is survivable, the second closes the Session. Only reachable above a batch of one, where the failing cycle is not always the last one standing. |
//! | `max_ssa_delivery_time` | 20 s | An Entry that accepts a request and never delivers the commitment set, holding a session slot and a reconstructor cycle that can never be funded. |
//! | `commitment_recommit_interval` | 3 s | A *single lost packet* costing the whole Session. A commitment set ships as hundreds of messages and is unusable until every one lands, so without this a drop stranded the cycle on the deadline above — after the Entry had already been told to fund it. The one parameter here that buys liveness rather than bounding an attack; it bounds nothing itself. |
//! | `max_opening_ssa_request_resends` | 2 | The *first* `SsaRequest` being lost on the return path, which closed the Session on `CommitmentTimeout` although the Entry was fine and had been asked only once. Re-sends of the opening request go out at 3 and 9 s at the defaults and never move the commitment deadline, so an unanswered request still closes the Session at 20 s; a re-send due at or after the deadline is not sent. `0` sends the request once. Bounded by count, and never above `MAX_COMMITMENT_RETRANSMISSIONS`. |
//! | `ssa_request_resend_interval` | 3 s | A *transient refusal* of a successor `SsaRequest` costing the whole Session. The Entry drops a request that is early or under-served by the returned packets it can see, without replying, and a request can also simply be lost on the return path; sent once, either ended in `CommitmentTimeout` although the Entry would have admitted the same request seconds later. While the batch is unanswered and behind the front, the identical request is re-sent on this interval and the commitment deadline pushed with it. Bounds nothing itself — the predecessor's clocks and one SURB per interval do. |
//! | `max_deposit_wait` | 60 s | An Entry that commits but never deposits — typically after it has already drawn the predeposit budget. |
//! | `max_recovery_idle` | 60 s | An Entry, or a colluding first return relayer, consuming service while returning no shares. Service-gated, so a Session that is merely quiet is never punished. |
//! | `max_recovery_silence` | 360 s | A funded Entry supplying share-less SURBs, or none, while keeping the slot alive. Not service-gated and never re-armed; armed only with fill on, and must stay above the fill heartbeat. |
//! | `max_shareless_surbs` | 20 000 | A funded Entry supplying SURBs that carry no share. The gate already caps the served packets that bring none at `max_served_without_progress`, so this mainly frees the slot of a stalled Session and ends ungated fill early. Counts what arrived since the front cycle's clocks armed, so the stock sent before the commitment is excluded. The effective allowance is the larger of this value and twice the largest SURB target the Entry has announced, raises during the Session included. That covers a pre-funding straggler burst and the exhaustion transient before a successor is committed. Applies with or without fill. |
//! | `max_recovery_time` | 4 h | A cycle that dribbles just enough progress to refresh the idle timer forever. A resource backstop for the slot and the reconstructor state, *not* the anti-drip rule. It must leave a whole cycle at the widest dimensions the node accepts — 454 656 packets of *full emission* at the defaults, the quantity `quota_range` prices — time to complete, or it closes honest Sessions instead. `validate_incoming_session_pix_config` judges that at `fill.max_rate` when fill is enabled (~42 min at the defaults) and at `MAX_ASSUMED_SESSION_PACKET_RATE` when it is not (~1.5 min). With fill it also sets the idle tariff; see "why four hours" on [`SupervisorConfig::max_recovery_time`]. |
//! | `max_off_front_share_fraction` | 0.25 | An Entry spreading a batch's shares across all of its cycles, taking `ssas_per_request` quotas of service while completing none of them — and a cycle short of completion pays nothing at all. |
//! | `min_share_order_sample` | 16384 | Convicting on a thin sample: the shares that legitimately cross a cycle boundary out of order while in flight. |
//! | `max_predeposit_packets` | 10000 | Bounds what an Entry can extract from an unfunded front. Restored only after a paid front handoff; `0` means strict prepay on every rotation. |
//! | `max_served_without_progress` | 2048 | Packets served with no share of *any* kind coming back — in *packets*, so unlike the idle timer the bound does not move with the Session's rate. The slack on top of the share-earned credit, which counts `shares_seen`, so a conforming Entry's surplus earns credit; predeposit packets do not use it up. See below. |
//! | `tombstone_retention_window` | 30 s | Bounds how long recovered-cycle diagnostics and observer ownership remain; the separately bounded FIFO-tail receipt may outlive it. |
//! | `fill` | on | The one rule here that *sends* rather than stops: a funded cycle only recovers once its whole emission has ridden back to the Entry, so an idle Session strands the deposit it has already been paid. See [`PixFillConfig`]. |
//! | `fill.drain_after_close` | on | A Session closed at the Exit mid-cycle stranding a deposit both sides have already paid for, while the Exit still holds the SURBs that would have completed it. Entered only when the estimated buffer covers the whole remainder, and bounded by everything `fill` is bounded by. |
//!
//! ## What is *not* here: the price of a cycle
//!
//! No parameter above says what a quota costs, and none should. The Exit's deposit pool is handed the
//! [`DepositUpdated`](hopr_api::node::DepositUpdated) sender along with
//! [`AgreedSsaQuota`] when the deposit address arrives, and it is the component
//! that knows both the byte quota and the price it charges for one. It sends on that channel once the
//! deposit clears that price; the supervisor's `DepositConfirmed` handler acts on the verdict rather
//! than recomputing it. The Entry side mirrors this — its own strategy prices the `quota` carried by
//! `PixEvent::NewDepositAddress` and decides what to pay.
//!
//! There was briefly a `min_deposit` here, and a per-SSA `expected_deposit` on the commitment event to
//! go with it. Both are gone. The Session layer has no price for a byte to derive one from, and a
//! configured floor would not be a backstop but a second authority behind the first: set above the
//! pool's price it kills a cycle the pool has already been paid for, on `max_deposit_wait`, with
//! nothing on either side able to break the tie.
//!
//! ## The one fault with no dial: unverifiable shares
//!
//! An `UnverifiableShares` report closes the Session immediately, and there is no configuration for
//! it. This used to be a pair of tolerances, per-SSA and per-Session, both shipped at zero.
//!
//! Shares are not checked on arrival — the non-constant coefficient commitments that made per-share
//! verification possible were dropped — so a report means a whole *polynomial's* share set failed to
//! open its commitment. The reconstructor marks that part failed, releases its shares, and never
//! clears the flag; the SSA is the sum of every polynomial's constant term, so from that moment the
//! cycle cannot be reconstructed by any means and will never pay. A tolerance would therefore not buy
//! recovery, only unpaid service — including in the case it looks written for, a false positive from
//! a verification bug, where the part is just as permanently failed. Closing on the first report also
//! caps the exposure at the `threshold` packets already served when the failure surfaces, rather than
//! a multiple of it.
//!
//! What the tolerances bought instead was machinery: absolute cross-peer totals, per-SSA and
//! per-Session running sums, and delta accounting against the maximum seen so far to keep concurrent
//! ack batches from double-counting. None of it is observable at a limit of zero, since the first
//! report ends the Session.
//!
//! ## Constraints between parameters
//!
//! [`validate_pix_supervision`] enforces, at config-load time and against the reconstructor config
//! actually in use: `max_recovery_idle >= max_ack_await_time`; `tombstone_retention_window >=
//! max_ack_await_time`; `max_recovery_idle < unused_verifier_lifetime`;
//! `commitment_recommit_interval < max_ssa_delivery_time`; `ssa_request_resend_interval` non-zero, `<
//! max_ssa_delivery_time` and `< incomplete_commitment_lifetime / 2`; `max_opening_ssa_request_resends <=
//! MAX_COMMITMENT_RETRANSMISSIONS`; the scaled delivery window (`max_ssa_delivery_time * ssas_per_request`) `<
//! incomplete_commitment_lifetime`, so that a request answered late in its window still finds its registration — at the
//! defaults (20 s, 120 s) a `ssas_per_request` of 6 or more is rejected unless the deadline is lowered or the lifetime
//! raised; `ssas_per_request` in `1..=MAX_SSA_BATCH_SIZE`; both scaled deadlines under 24
//! h; non-zero durations; a share fraction in `0.0..=1.0`; and non-zero `max_served_without_progress`,
//! `min_share_order_sample` and `max_failed_cycles`. The 3 s default of `ssa_request_resend_interval` fails its two
//! upper bounds for a configuration whose `max_ssa_delivery_time` is 3 s or less, or whose
//! `incomplete_commitment_lifetime` is 6 s or less, which was valid before the interval existed: such a configuration
//! must also set the interval below the one and below half of the other, and is rejected otherwise rather than clamped.
//!
//! For [`fill`](SupervisorConfig::fill) it enforces a non-zero `heartbeat` under the same 24 h cap, a
//! finite `finish_fraction` in `(0, 1]`, a finite `loss_margin` in `[0, 1)`, a `max_rate` inside
//! `1..=MAX_FILL_RATE`, and a non-zero `min_surb_reserve`. One further constraint cannot be decided
//! here because it spans the quota: `validate_incoming_session_pix_config` requires `max_rate` to
//! clear the rate a cycle of the *widest accepted quota* needs to finish inside
//! `finish_fraction × max_recovery_time`, which is 45 packets/s at the shipped defaults.
//!
//! ### The surplus run, and why it no longer constrains anything
//!
//! Emission is round-robin over a window of up to `hopr_protocol_pix::SHARE_EMISSION_WINDOW` (512)
//! polynomials advancing in lockstep. They reach `threshold` on the same pass and then take their
//! surplus shares together, so every block ends with `surplus_shares × window` consecutive packets
//! carrying no *useful* share — **40 448 at the shipped dimensions**, against a
//! `max_served_without_progress` of 2048.
//!
//! That used to be a live constraint on two parameters, and an unmeetable one: the ceiling and the
//! idle timer both counted useful shares, so the run looked exactly like an Entry gone silent. The
//! gate would park the writer partway through, a parked writer spends no SURBs, and the idle rule
//! could not rescue it — its re-arm branch needs *no service consumed* since the last progress, and
//! 2048 packets were. An honest Session closed with `RecoveryIdle` one emission block into a cycle.
//!
//! Both now read [`SsaRecoveryProgress::shares_seen`](hopr_protocol_pix::SsaRecoveryProgress::shares_seen),
//! which counts every share the cycle accepts — surplus included, up to the negotiated budget per
//! polynomial. Full cryptographic recovery no longer cuts that signal off: the reconstructor drops
//! its heavy state but retains one shared per-polynomial remainder, and the supervisor keeps that
//! recovered predecessor as the paid front until the tail is exhausted or successor progress proves
//! the FIFO boundary. The run therefore earns credit and refreshes the idle deadline exactly
//! like the useful shares around it, even across recovery, so **neither parameter has to be sized
//! against the dimensions any more.** What `max_served_without_progress` still bounds is genuine
//! silence: packets served with no share of any kind coming back.
//!
//! The one dimension-dependent property that remains is not a supervisor parameter at all: a
//! polynomial's whole emission, `threshold + surplus`, should fit one peer deferral bucket
//! (`hopr_protocol_pix::MAX_DEFERRED_ACKS_PER_POLYNOMIAL`, 128), or acknowledgements arriving before
//! the cycle's commitments install can be dropped. The shipped 111 fits; both halves are a byte wide
//! on the wire, so the sum can reach 510. It is a sufficient condition rather than a required one —
//! only the pre-install prefix is deferred — which is why it is asserted on the defaults rather than
//! enforced.
//!
//! ## Worked example
//!
//! A profile of **~602 packets/s sustained per direction** and **5–6 s on-chain settlement** for an
//! SSA deposit. At full `SESSION_MTU` segments that is ≈ 7 Mbps of Session
//! data each way, and every return packet carries one SURB and one share.
//!
//! **Dimensions first**, because every supervisor value derives from them. `2048 × 64` with an
//! explicit surplus of 16 gives 131 072 useful shares out of 163 840 emitted, and a cycle of 163 840
//! packets — about **4.5 min** at this rate. The quota is priced on all of them, surplus included, so
//! it is `2048 × 80 × 1452 B` = **226.9 MiB**, which sits inside the default `quota_range` —
//! 157.4 MiB to 629.6 MiB, a quarter of what the default dimensions imply up to all of it — so no
//! range change is needed. The default `4096 × (32 + 79)` would make that 12.6 min per cycle, 71 % of it
//! surplus bought against 50 % share loss, which at 6 s settlement is a long time to leave one
//! cycle's traffic unsettled on a path that loses little. Keep it a multiple of 512 so the emission
//! window never narrows.
//!
//! | Parameter | Value | Why, at this profile |
//! |---|---|---|
//! | `PixGlobalConfig::num_ssa_parts` (Entry) | 2048 | 226.9 MiB quota, 4.5 min cycle; multiple of the emission window |
//! | `PixGlobalConfig::ssa_part_size` (Entry) | 64 | The threshold shipped before the current 32, near the Exit-only optimum; with the surplus below, it is what fixes the quota |
//! | `PixGlobalConfig::additional_shares` (Entry) | 16 | Set explicitly, because this profile assumes a path that loses little: a 1.25× surplus factor and a fifth of the quota, carrying ~6 % share loss at 99 % of cycles. Left unset it derives 123 for 50 % loss, and the quota grows to 530.3 MiB. Keep `ssa_part_size + additional_shares` inside one deferral bucket (128) |
//! | `ssas_per_request` | **1** | The 85 % early signal leaves an 8 499-packet runway — **14 s** — before the cycle drains, against 6 s of settlement plus a commitment round trip. There is nothing to amortise, and a batch of `n` would multiply the unfunded exposure to `n × 226.9 MiB` |
//! | `max_ssa_delivery_time` | 20 s | 2048 commitments ship in ~71 forward packets, well under a second; the margin covers commitment generation |
//! | `max_opening_ssa_request_resends` | 2 | Shipped value. Two doubling re-sends (3 and 9 s) cost two SURBs and cover a first request lost once or twice, including to a return path whose dead relayers the Entry only marks 3–4 s in, while `CommitmentTimeout` stays at 20 s. A third would be due at 21 s, after the deadline |
//! | `ssa_request_resend_interval` | 3 s | Shipped value. Each re-send costs one SURB (and is skipped while the Session holds none) and a few hundred bytes, and the Entry answers a repeat of a request it has published in full with a no-op unless the batch went out more than 3 s before, when the bursts must have been lost and it sends them again (one whose publication was cut short it finishes instead), so the cadence only sets how soon after the Entry's bar is met the request is admitted, or a lost burst is sent again; 3 s of the 14 s runway above still leaves room for the 6 s of settlement and a commitment round trip |
//! | `max_deposit_wait` | 30 s | 5× the 6 s settlement, leaving room for the Entry to notice `ReadyToDeposit`, submit, and the observer to see it |
//! | `max_predeposit_packets` | 4096 | ~6.8 s of service, matching expected settlement rather than the deadline. This is the most exposed against an unfunded front after the initial grant or a paid handoff — 5.9 MB. Use `0` for strict prepay at every rotation; normal overlap usually funds the successor before it reaches the front |
//! | `max_served_without_progress` | 2048 | Shipped value, and no longer dimension-dependent: the surplus run earns credit like any other share, so this bounds genuine silence only |
//! | `max_recovery_idle` | 60 s | Shipped value. Satisfies `>= max_ack_await_time` and `< unused_verifier_lifetime`. It no longer has to cover the surplus run — that resets it — so what it now implies is only that a Session returning *nothing at all* for a minute is closed |
//! | `max_recovery_time` | 2 h | Resource backstop only. A cycle needs 272 s at full rate, so 2 h implies a floor of ~23 packets/s (~0.27 Mbps) — deliberately far below the idle rule, which is the instrument that should bind |
//! | `max_off_front_share_fraction` | 0.25 | Shipped value. A conforming Entry sits near 0; two-way spreading is 0.5 |
//! | `min_share_order_sample` | 16384 | Shipped value, and safe here: with emission clamped to one cycle the front cycle is essentially complete before any off-front progress is possible, so even a loss-doomed cycle peaks near 15 % against the 25 % ceiling |
//! | `tombstone_retention_window` | 60 s | 2× the reconstructor's 30 s ack window |
//! | `max_failed_cycles` | 1 | Shipped value, and inert at this batch size of one — the failing cycle is always the last one standing, which closes the Session first |
//! | `fill.enabled` | true | The cycle is 163 840 return packets and the hard deadline is 2 h, so without fill any Session averaging under **23 packets/s of return traffic** over a cycle strands its deposit. Against the 602 packets/s this profile is sized for that sounds like a wide margin; it is not, because it is a *return* rate and any client that reads more than it writes falls under it |
//! | `fill.finish_fraction` | 0.75 | Aims 30 min before the 2 h deadline, which is the margin for loss beyond `loss_margin`, for a mixnet delay spike, and for the successor's commitment and deposit round trip. A cycle that misses is worth nothing at all rather than nearly everything, so the last quarter of the budget is not spent |
//! | `fill.loss_margin` | 0.05 | Fill counts packets sent; the cycle advances on shares that arrive. The Exit cannot observe the difference, so it sends this much extra and lets the per-second re-plan absorb whatever the real figure turns out to be |
//! | `fill.max_rate` | 250 | An idle cycle of this profile's `2048 × (64 + 16)` needs 163 840 x 1.05 / 5400 s = **32 packets/s**, so 250 is ~8x that — headroom for a Session that fell behind, at a ceiling of ~2.9 Mbps. It is not the floor that binds, though: `validate_incoming_session_pix_config` enforces it against the *widest accepted quota*, the 454 656-packet cycle at the top of the default `quota_range`, which at the same 5400 s needs **89 packets/s**, so 250 is ~2.8x the validator's floor |
//! | `fill.heartbeat` | 60 s | The floor while organic egress covers the need. Not zero: the Entry's own idle eviction is refreshed by this traffic, and its balancer has no SURB-level report without it |
//! | `fill.min_surb_reserve` | 500 | `SurbStoreConfig::distress_threshold`. A *ceiling*: the effective reserve is `min(500, announced_target / 4)`, floored at one, because the buffer it is measured against is sized by the Entry rather than here. At the 7 000-SURB balancer target below a quarter is 1 750, so 500 is what binds — leaving fill 93 % of the buffer and keeping the last 7 % for the application, which is the side that has something waiting on it. The derivation engages only on a Session whose Entry asked for under 2 000 SURBs, which without it could never be filled at all |
//! | `fill.drain_after_close` | true | Shipped value, and inert at this profile's buffer depth: 7 000 SURBs less the 500 reserve is 4 % of a 163 840-packet cycle, so a Session closed at any point before the last 6 500 shares simply closes. What it does buy is the endgame — a client that hangs up in the final seconds of a cycle it has all but paid off no longer strands the whole deposit, and the drain then finishes in about 26 s at `max_rate` |
//!
//! What one cycle costs is not in this table, because it is not in this configuration: the 226.9 MiB
//! quota is priced by the deposit pool, which is also what decides that a deposit has cleared it.
//!
//! Related settings outside [`SupervisorConfig`] that this profile also pins:
//!
//! | Parameter | Value | Why |
//! |---|---|---|
//! | `SurbStoreConfig::rb_capacity` | 100 000 | An overwritten SURB is a permanently lost share, so the buffer must clear the balancer's target with room for overshoot — 14× here |
//! | `SurbBalancerConfig::target_surb_buffer_size` | 7 000 | ~11.6 s of return traffic at this rate; must cover the forward round trip or the Exit starves mid-cycle. It must also stay well *under* a cycle's emission — a SURB minted while no cycle is committed carries no share, so a buffer deeper than a cycle parks a run of share-less SURBs at the head of the Exit's FIFO that fill cannot get past. 7 000 against 163 840 is 4 %, so the run is a rounding error |
//! | `SessionManagerConfig::maximum_surb_buffer_size` | 10 000 | Ceiling the balancer may be steered to |
//! | `SsaReconstructorConfig::max_ack_await_time` | 30 s | Bounds how long an unacknowledged share is held; both `max_recovery_idle` and `tombstone_retention_window` must clear it |
//! | `SsaReconstructorConfig::unused_verifier_lifetime` | 1800 s | Must exceed `max_recovery_idle`, so the supervisor gives up on a stalled cycle before the reconstructor reclaims what it would need to finish |
//! | `SsaReconstructorConfig::early_recovery_threshold` | 0.85 | Sets the pipelining runway derived for `ssas_per_request` above — 8 499 packets, 14 s. Bounded below by `MIN_EARLY_RECOVERY_THRESHOLD` and equal to it today: the Entry's successor gate is computed at that floor, so a lower value asks for the next batch before any conforming Entry admits the request. Raising it shortens the runway |
//! | `PixGlobalConfig::max_ssas_per_request` (Entry) | 2 | Must be ≥ every peer Exit's `ssas_per_request`; not negotiated, and an over-cap batch is refused in full |
//! | `IncomingSessionPixConfig::max_live_cycle_bytes` | 3 GiB | Shipped value. At `2048 × 64 + 16` a Session reserves ≈23.4 MiB, so this profile admits ≈131 concurrent PIX Sessions, where the default dimensions admit exactly 100. It is the ceiling on live reconstructor state; this profile's ≈131 sits above the default incoming Session limit (90 of `maximum_managed_sessions` 100, after the outgoing reserve), which is reached first unless raised, and past that it — not `maximum_managed_sessions` — is what decides how many PIX Sessions this Exit accepts |

use std::time::Duration;

use hopr_api::{HoprBalance, OffchainPublicKey, types::internal::prelude::HoprPseudonym};
use hopr_protocol_pix::{SsaId, SsaIndex, SsaReconstructorConfig, SsaRecoveryProgress};

use crate::errors::TransportSessionError;

mod fill;
mod gate;
mod supervisor;
// Bounded node-level accounting: the census, the event latch, and the per-Session handle.
//
// Deliberately not a `///` doc — see the identical note on `telemetry::pix`. An outer doc here is
// merged with this module's `//!` header and resolved in *this* module's scope, breaking the
// links the module wrote against its own.
pub(crate) mod telemetry;
mod worker;

// ---------------------------------------------------------------------------
// SupervisorConfig
// ---------------------------------------------------------------------------

/// Configuration for the `SessionPixSupervisor`.
///
/// Reachable from a node's configuration file as
/// `incoming_session_pix_config.supervision`. The fields interact — with each other and with the
/// reconstructor's own lifetimes — so a set of them is only meaningful as a whole; that is what
/// [`validate_pix_supervision`] checks, and the node's config validator runs it at load time.
///
/// A worked set of values, and what each field defends against, is written out under
/// "Configuration" in the `supervision` module documentation — the module is crate-private, so it is
/// named rather than linked here.
#[derive(Debug, Clone, PartialEq, smart_default::SmartDefault, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SupervisorConfig {
    /// Maximum number of SSAs the Exit may ask the Entry to commit to in one `SsaRequest`.
    ///
    /// With [`allow_dynamic_ssa_batches`](Self::allow_dynamic_ssa_batches), Session admission picks
    /// the smallest batch no larger than this value whose total quota is inside the Exit's accepted
    /// range. With dynamic batching disabled, this remains the exact batch size, preserving the
    /// original fixed-batch behavior. Batching amortizes the request round trip over several deposit
    /// cycles. It lives here rather than beside the other Exit settings because the supervisor acts
    /// on the selected value: it allocates the indices and scales both deadlines below by this factor.
    ///
    /// Two things it costs, both linear in the value:
    ///
    /// * Up to two batches can own live reconstructor state — worst case ≈15 MiB per cycle at the profiled dimensions,
    ///   per `hopr_protocol_pix::peak_cycle_bytes`. That cost is reserved up front against
    ///   `IncomingSessionPixConfig::max_live_cycle_bytes`; the supervisor enforces the two-generation/full-cycle bound
    ///   before allocating, so this value directly divides the number of PIX Sessions the node will admit.
    /// * The unfunded exposure within one batch: every cycle is initially requested unfunded, so the commitment and
    ///   deposit deadlines cover this many SSA quotas rather than one. The front-aware service gate still grants only
    ///   the current cycle's bounded predeposit allowance.
    ///
    /// **Must not exceed the peer Entry's `max_ssas_per_request`.** The batch size is not negotiated
    /// — the options word in the most significant 64 bits of `StartSession.additional_data` is fully
    /// allocated (PIX dimensions and SURB balancer target), and its least significant 64 bits are not
    /// yet used for this, so the Entry does not advertise its cap and the Exit cannot learn it. An Entry that finds a
    /// batch too large refuses it in full and replies with an `UnacceptablePixParams` `SessionError`, which closes
    /// the Session on both sides in about a round trip. Every such Session is still lost; the reply only makes the
    /// failure immediate and attributable instead of surfacing as a commitment timeout.
    ///
    /// Range-checked by [`validate_pix_supervision`] and clamped where it is read, so it can never
    /// exceed `MAX_SSA_BATCH_SIZE`.
    ///
    /// Default: 1, which reproduces the unbatched exchange byte-for-byte.
    #[default(1)]
    pub ssas_per_request: usize,

    /// Whether Session admission may derive a smaller SSA batch from the Entry's offered quota.
    ///
    /// When enabled, the Exit tries batch sizes from one through
    /// [`ssas_per_request`](Self::ssas_per_request) and selects the first whose total quota is inside
    /// `IncomingSessionPixConfig::quota_range`. If none fits, the Session is refused with
    /// `UnacceptablePixParams`. Choosing the smallest fit limits Entry work, deposits, Exit memory,
    /// and the chance of exceeding the Entry's unadvertised `max_ssas_per_request` cap.
    ///
    /// When disabled, the offered per-SSA quota itself must be inside `quota_range`, and the Exit
    /// requests exactly `ssas_per_request` SSAs, matching the behavior before dynamic batching.
    ///
    /// Default: `true`.
    #[default(true)]
    pub allow_dynamic_ssa_batches: bool,

    /// Cycles this Session may lose without recovering them before it is closed. The next one closes
    /// it.
    ///
    /// Counted over the whole Session, not per batch, because a retired cycle leaves no trace on its
    /// siblings: without a cumulative count an Entry can lose one cycle per batch forever while a
    /// single funded sibling keeps the Session alive, paying for a fraction of what it is served.
    ///
    /// Only reachable with [`ssas_per_request`](Self::ssas_per_request)` > 1`. At the shipping batch
    /// of one the failing cycle is always the last one standing, and that closes the Session before
    /// this is ever consulted — so nothing changes at the defaults.
    ///
    /// A recovered cycle never counts: it leaves through tombstone expiry, not through the failure
    /// path.
    ///
    /// Default: 1 — one lost cycle is survivable, which is what the retire-and-hand-on-the-successor
    /// -gate path exists for, and a second is not.
    #[default(1)]
    pub max_failed_cycles: usize,

    /// Maximum time to wait for the SSA to be fully committed.
    ///
    /// Together with [`max_deposit_wait`](Self::max_deposit_wait) this bounds how long a Session may
    /// be served unincentivized: the Entry has to be able to deliver its SSA commitment before it
    /// can be asked to pay for it.
    ///
    /// Multiplied by [`ssas_per_request`](Self::ssas_per_request) when the deadline is armed: a batch
    /// asks the Entry for that many commitment sets in answer to one request, and all of their clocks
    /// start together, so holding each to a single cycle's budget would fail an Entry that is
    /// answering in order.
    ///
    /// Not fixed for a *successor* batch that is still behind the front and unanswered: every re-send
    /// (see [`ssa_request_resend_interval`](Self::ssa_request_resend_interval)) moves it to at least
    /// `now +` this budget, so an Entry that has not yet earned the request is not timed out for
    /// declining it. The opening batch's deadline is never moved: its re-sends (see
    /// [`max_opening_ssa_request_resends`](Self::max_opening_ssa_request_resends)) leave it alone. Once a
    /// successor batch is at the front, or its re-sends are spent, the deadline is as armed and the Session
    /// closes on it.
    ///
    /// The batch-scaled budget must be shorter than the reconstructor's `incomplete_commitment_lifetime`
    /// ([`validate_pix_supervision`] rejects it otherwise): a silent batch's pending registration is last
    /// refreshed by its last (re-)send, so a longer window lets the Entry answer in time but after the
    /// registration is gone. This holds for the initial request too: it refreshes the registration around its
    /// send, so a slow deposit pool does not shorten it. At the defaults that rejects an `ssas_per_request` of 6 or
    /// more.
    ///
    /// Default: 20 s.
    #[default(Duration::from_secs(20))]
    #[serde(with = "humantime_serde")]
    pub max_ssa_delivery_time: Duration,

    /// How long a *partially* delivered commitment may go quiet before the missing parts are
    /// re-requested.
    ///
    /// The Entry's answer to an `SsaRequest` is not one message but hundreds of them, and the Exit
    /// can use none of it until every one has landed — so a single lost packet used to cost the whole
    /// Session on [`max_ssa_delivery_time`](Self::max_ssa_delivery_time), typically after the Entry
    /// had already been told to fund the cycle's deposit address. This is the timer that repairs it:
    /// on expiry the Exit asks the Entry to re-send the polynomial commitments it never received.
    ///
    /// An *idle* timer, armed and re-armed by each arriving commitment message, so it measures
    /// silence rather than elapsed time and the first ask cannot land in the middle of the burst.
    /// It is only ever armed once something has arrived: a commitment nothing was delivered for has
    /// no scope to name, and there is nothing the Exit could ask for.
    ///
    /// It bounds nothing on its own — `max_ssa_delivery_time` remains the absolute deadline, so the
    /// unincentivized exposure of a cycle is unchanged however often this fires. How many asks a
    /// cycle makes is bounded by count rather than by this interval:
    /// [`MAX_COMMITMENT_RETRANSMISSIONS`](hopr_protocol_pix::MAX_COMMITMENT_RETRANSMISSIONS), which
    /// is also exactly how many the Entry will answer, so shortening this buys promptness and never
    /// a flood of wasted packets.
    ///
    /// Default: 3 s — well clear of the time a full burst takes to arrive, and short enough that a
    /// repair completes several times over inside the delivery deadline.
    #[default(Duration::from_secs(3))]
    #[serde(with = "humantime_serde")]
    pub commitment_recommit_interval: Duration,

    /// How often a *successor* `SsaRequest` that the Entry has not answered is sent again, while the
    /// generation before it is still being served.
    ///
    /// The Entry admits a successor batch only once its predecessor's returned packets have earned
    /// it, and a refused request is dropped with no reply — the Session keeps running and the Exit is
    /// told nothing. The Exit asks at its own early-recovery signal, which on a lossy multi-hop return
    /// path is *earlier* than that point: at the shipped `4096 × (32 + 79)`, a path losing 20 % at the
    /// first hop and 40 % downstream meets the Entry's bar at 85.4 % of the predecessor's emission
    /// against a request at about 83 %, and the request itself rides the same lossy return path.
    /// Sending it once therefore turned a transient shortfall into a `CommitmentTimeout`.
    ///
    /// So while a successor batch is *unanswered* — some member has yet to report a
    /// `CommitmentProgress` or a `CommitmentVerified` — and still *behind the front*, the identical
    /// request is re-sent, whole, on this interval and the commitment deadline of every member that has
    /// reported nothing is pushed to at least `now + max_ssa_delivery_time` (batch-scaled); members that
    /// have reported a part keep their own clocks. The batch is answered only when *every* member has
    /// reported, since the Entry publishes it one member after another and a publication cut at a member
    /// boundary leaves the later members with nothing; repeating it for the members that are done is
    /// harmless, as the Entry publishes only those it still owes. An admitted re-send therefore always
    /// has a whole delivery window, and a batch that is not needed yet cannot time out. Behind the front means a
    /// predecessor generation is still live, or its paid FIFO tail is still draining; reaching the
    /// front ends the re-sends and the deadline stops moving, so the Session then closes on
    /// `CommitmentTimeout` at most one delivery window after the last re-send. Never asking at the
    /// front also means a late-admitted request cannot strand the Entry's `ReadyToDeposit` behind a
    /// cycle the Exit has already given up on. For the same reason the paid tail's hard deadline is
    /// treated as the front once it falls within a delivery window: no re-send, no push, for good, and
    /// the batch is left to its own deadline, with the Session ending when it was going to anyway. A
    /// lost cycle that would end the Session — once the failure allowance is spent, the
    /// non-service-gated deadline of any live cycle the re-send does not itself push — only *pauses*
    /// the re-sends while it is due within a delivery window, since that deadline can clear without
    /// the Session ending (a reported member's commitment verifies, its deposit is funded); nothing is
    /// sent or pushed meanwhile, and re-sending resumes once it is gone.
    ///
    /// The opening batch follows its own rule, see
    /// [`max_opening_ssa_request_resends`](Self::max_opening_ssa_request_resends): it is never behind the
    /// front, so the front does not end its re-sends, a count does, or its deadline, which they never move.
    ///
    /// Named "resend" rather than "retry" because the supervisor already has a `retry` for the
    /// successor request deferred by the two-generation reservation. Unlike
    /// [`commitment_recommit_interval`](Self::commitment_recommit_interval) this is not a repair of a
    /// partial delivery: it carries the same bytes as the original, asks for exactly what the original
    /// did, and stops the moment *every* member of the batch has a part of its answer.
    ///
    /// Bounded by the predecessor's own clocks — its recovery hard deadline, its service-gated idle
    /// deadline and the paid tail's idle and hard deadlines — and by one re-send per interval.
    /// `max_served_without_progress` is not among them: it only halts service, and the idle deadlines
    /// are service-gated, so halting service re-arms them; the hard deadline always holds. The worst
    /// case is a predecessor that stays alive and idle until its `max_recovery_time` of four hours:
    /// about 4800 re-sends at the default, each costing the Exit one SURB. Two assumptions are made
    /// explicit. The re-sent deposit data is opaque to this node, so it is assumed the deposit pool
    /// keeps what it handed out valid for as long as the request is outstanding. And a successor the
    /// Entry never admits ends the Session on the predecessor's recovery deadlines (`RecoveryIdle`,
    /// `RecoveryDeadline`) rather than on `CommitmentTimeout`, but only while the paid tail never runs
    /// out — on a lossy return path, where the Exit never sees every share. When it does see every
    /// share, `on_recovered_tail_progress` releases the tail, the batch reaches the front, the re-sends
    /// stop, and the Session closes on `CommitmentTimeout` within one (batch-scaled) delivery window of
    /// the last re-send.
    ///
    /// Two ends of the Session are foreseeable and the re-sends yield to them: while the paid tail's
    /// hard deadline falls within one (batch-scaled) delivery window the batch is treated as being at
    /// the front, for good, and while, with the failure allowance spent, the non-service-gated deadline
    /// (commitment, deposit or recovery hard) of any live cycle that the re-send does not itself push
    /// falls within it the re-sends are paused — nothing sent or pushed, the state kept, and re-sending
    /// resumes once the deadline is gone. If the pause outlasts the deadlines of the members that have
    /// reported nothing they expire, which with the allowance spent ends the Session as it would have
    /// without any re-send. Nothing else is foreseeable. A re-send already in flight when the Exit gives up on the
    /// batch for a reason it cannot schedule — an operator close or drain, a protocol fault, a stall of a
    /// service-gated idle clock (the paid tail's, or a live cycle's `RecoveryIdle`, which re-arms
    /// instead of closing while no service is consumed), or a cycle lost for a reason that is not a
    /// deadline — can still be admitted by the Entry after the Exit has torn down, and the Entry then
    /// announces a deposit for a cycle the Exit can no longer reconstruct. The window is one interval
    /// plus transit. The Entry's finishing of a publication the transport cut short has the same
    /// exposure with a longer window: the Exit's re-request timer asks until just before the cycle's
    /// commitment deadline and does not move it, so a resumed burst (or a delayed repeat) can arrive
    /// after the cycle was retired, and the Entry then announces a deposit for an address nobody can
    /// reconstruct. A re-send is a second source: it goes on up to the deadline of a member that has
    /// reported a part, which the tick does not push, so the last one can resume and announce that
    /// member after the Exit has retired it — unless the failure allowance is spent, when that deadline
    /// is itself a foreseeable end of the Session and the re-sends pause a window before it.
    ///
    /// Zero disables re-sending in a config that was not validated; [`validate_pix_supervision`]
    /// rejects it, together with any value at or above `max_ssa_delivery_time` (the pushed deadline
    /// would already have passed at the next tick) or at or above *half* of the reconstructor's
    /// `incomplete_commitment_lifetime`. Each re-send refreshes the pending registration it asks about,
    /// and the half is the margin for one missed cadence: a re-send is coalescible, so one dropped on a
    /// full action channel refreshes nothing, and an interval just under the lifetime would let the
    /// registration lapse after that single drop. This assumes the action driver otherwise keeps up. A
    /// longer run of dropped re-sends can still let the registration lapse; the driver then reports it
    /// gone, the re-sends end, and the batch is left to its own deadline. Nothing is sent in that case,
    /// so nothing is stranded.
    ///
    /// Not scaled by the batch size: it is a cadence, like the re-request interval, not a budget.
    ///
    /// Default: 3 s — the cadence of `commitment_recommit_interval`. The default is not valid beside
    /// every other value: a configuration whose `max_ssa_delivery_time` is 3 s or less, or whose
    /// reconstructor's `incomplete_commitment_lifetime` is 6 s or less, was valid before this existed
    /// and is rejected with it, and must also set this interval below the one and below half of the
    /// other. Rejecting is deliberate — an interval at or above either bound is dead configuration, and
    /// silently clamping it would hide that.
    #[default(Duration::from_secs(3))]
    #[serde(with = "humantime_serde")]
    pub ssa_request_resend_interval: Duration,

    /// How many times the *opening* `SsaRequest` is sent again while the Entry has not answered it.
    ///
    /// The Exit sends the first request once, over a SURB. If that packet is lost on the return path —
    /// through an announced relayer that is offline, say — the Entry never commits, and without a
    /// re-send the Exit closes the Session on `CommitmentTimeout` after
    /// [`max_ssa_delivery_time`](Self::max_ssa_delivery_time) although nothing else is wrong. The
    /// opening batch cannot use the successor rule, which needs an earlier batch to be behind; this is
    /// its bounded counterpart.
    ///
    /// While the opening batch is unanswered — some member has yet to report a `CommitmentProgress` or a
    /// `CommitmentVerified` — the identical request is re-sent, whole, with a gap that doubles from
    /// [`ssa_request_resend_interval`](Self::ssa_request_resend_interval): at the defaults after 3 and 9 s.
    /// Opening re-sends never move the commitment deadline, so a Session whose opening request is never
    /// answered closes at the same time as with no re-sends, `max_ssa_delivery_time` (batch-scaled) after the
    /// request was sent. A re-send that would fall at or after that deadline is not sent: a third one at the
    /// defaults would be due after 21 s, past the 20 s deadline. The re-sends end as soon as every member has
    /// reported a part, on a drain, or when the carrier refuses one. Like successor re-sends they skip the
    /// egress gate and are bounded by this count alone; they also end before funding, as commitment data always
    /// arrives before a deposit.
    ///
    /// `0` restores the old behaviour: the request is sent once.
    ///
    /// Validated to be at most
    /// [`MAX_COMMITMENT_RETRANSMISSIONS`](hopr_protocol_pix::MAX_COMMITMENT_RETRANSMISSIONS). A re-send is
    /// skipped while the Session holds no SURB, so as not to hold up the node's other packets for a best-effort
    /// repeat; the attempt still counts against this cap. A repeat
    /// reaching the Entry more than a few seconds after it published the batch makes it publish again,
    /// which spends one of the cycle's commitment retransmissions, so more re-sends than the cycle has
    /// retransmissions to spend would only exhaust them.
    ///
    /// Default: 2.
    #[default(2)]
    pub max_opening_ssa_request_resends: u32,

    /// Maximum time to wait for a deposit after the commitment is verifiable.
    ///
    /// Also multiplied by [`ssas_per_request`](Self::ssas_per_request). Each cycle's clock starts at
    /// its own commitment, which staggers them somewhat — but a batch's commitments arrive
    /// back-to-back while an Entry funding them serially finishes the last one that many deposits
    /// later, so the stagger does not cover it.
    ///
    /// Default: 60 s.
    #[default(Duration::from_secs(60))]
    #[serde(with = "humantime_serde")]
    pub max_deposit_wait: Duration,

    /// Maximum idle time during recovery when service is being consumed.
    ///
    /// Gated on service consumption — if no packets were served, the timer
    /// re-arms instead of closing.
    ///
    /// Default: 60 s.
    #[default(Duration::from_secs(60))]
    #[serde(with = "humantime_serde")]
    pub max_recovery_idle: Duration,

    /// Longest a funded front cycle may go without a single share arriving, whether or not service
    /// is being consumed.
    ///
    /// Armed with the recovery clocks and refreshed only when `shares_seen` advances. Never re-armed
    /// and not gated on service, so an Entry that supplies share-less SURBs, or no SURBs at all, cannot
    /// hold the slot until [`max_recovery_time`](Self::max_recovery_time). Only armed when
    /// [`fill`](Self::fill) is enabled, since without fill an honest idle Session receives no shares.
    /// Must stay above [`max_recovery_idle`](Self::max_recovery_idle) and
    /// [`PixFillConfig::heartbeat`], and below the reconstructor's `unused_verifier_lifetime`.
    ///
    /// Default: 360 s.
    #[default(Duration::from_secs(360))]
    #[serde(with = "humantime_serde")]
    pub max_recovery_silence: Duration,

    /// How many SURBs without a PIX share the Entry may supply, since the funded front cycle's recovery clocks
    /// armed, before the Session is closed with `shareless_surbs`.
    ///
    /// A conforming Entry mints share-less SURBs only before its first commitment and after it has exhausted every
    /// committed cycle, so none are expected while the front cycle is funded. The effective allowance is the larger
    /// of this value and twice the largest SURB target the Entry has announced, which covers stock that straggles in
    /// after the baseline and the exhaustion transient before a successor is committed. The announced target is capped
    /// at the node's `maximum_surb_buffer_size` (66,666 under `HoprTransport`, so an allowance of up to 133,332), and
    /// one raised during the Session raises the allowance. Applies whether or not fill is enabled.
    ///
    /// Must be non-zero.
    ///
    /// Default: 20 000.
    #[default(20_000)]
    pub max_shareless_surbs: u64,

    /// Absolute per-SSA recovery deadline (immutable once set).
    ///
    /// This is a **resource backstop** (session slot + reconstructor memory),
    /// not the anti-drip mechanism. The service-gated idle rule is. `max_recovery_time` is the absolute bound
    /// on a cycle. With fill on, [`max_recovery_silence`](Self::max_recovery_silence) also bounds the time
    /// between two advancing shares.
    ///
    /// ## Why four hours
    ///
    /// It has to leave a whole cycle at the dimensions the node accepts time to complete, but that
    /// floor is far below four hours: ~42 min with fill at its default ceiling, ~1.5 min without fill
    /// at `MAX_ASSUMED_SESSION_PACKET_RATE`. A cycle cut
    /// short is worth nothing, since the SSA is the sum of every polynomial's constant term, so the
    /// margin is cheap.
    ///
    /// What sets the value is the rest of what it does. With fill enabled it is the idle tariff: an
    /// idle Session's cycle is finished at `finish_fraction` of it, three hours, which needs 45
    /// packets/s for the widest accepted quota. And it keeps this instrument far enough out that
    /// [`max_recovery_idle`](Self::max_recovery_idle) is what actually binds.
    ///
    /// The clock starts when the cycle reaches the paid transport front. That is deliberately later
    /// than merely becoming the earliest unrecovered record: the predecessor's buffered surplus tail
    /// can still occupy ~40 448 packets, over two minutes even at fill's default ceiling, and remains
    /// bounded by the predecessor's original hard clock. Starting the successor at the FIFO boundary
    /// prevents that pipeline delay from being charged twice. A funded cycle that reaches the front
    /// and is never served is still caught.
    ///
    /// `HoprProtocolConfig::validate` checks this against the dimensions the node will actually
    /// accept, so a raised `quota_range` that outgrows it is refused at load rather than discovered
    /// one closed Session at a time.
    ///
    /// Default: 4 hours.
    #[default(Duration::from_secs(14400))]
    #[serde(with = "humantime_serde")]
    pub max_recovery_time: Duration,

    /// Largest share of recovery progress that may land on a cycle *other* than the one at the front
    /// of the batch, as a fraction of all progress since that cycle took the front.
    ///
    /// ## What it defends
    ///
    /// A batch only de-risks the Exit if its cycles are served one at a time, so that recovering the
    /// first pays for the traffic that earned it. An Entry that instead spread a batch's shares across
    /// all `ssas_per_request` cycles could take `ssas_per_request × quota` of service while leaving
    /// every cycle short of recovery — and a cycle short of recovery pays nothing at all, since the SSA
    /// is the sum of *every* polynomial's constant term. That turns the batch knob from cost-neutral
    /// into an n-fold amplifier of unpaid traffic.
    ///
    /// Nothing else sees it. The service gate and [`max_recovery_idle`](Self::max_recovery_idle) both
    /// measure the *absence* of progress, and a spreading Entry makes progress on every cycle
    /// continuously — including the front one, whose idle timer it therefore keeps refreshing. It
    /// simply never finishes one.
    ///
    /// ## Why a fraction and not a count
    ///
    /// Out-of-order *arrival* is not an Entry property. SURBs cross the mixnet outbound and their
    /// acknowledgements cross it again inbound, so arrival order is a permutation of emission order
    /// whose width is roughly `delay_range × packet rate`. An absolute tolerance would therefore have
    /// to be re-derived every time the mixer is reconfigured, and — being cumulative — would drift
    /// into closing honest Sessions given enough cycle boundaries.
    ///
    /// A ratio has neither problem: a permutation of bounded width is a vanishing *fraction* of a
    /// growing window, so widening `delay_range` cannot move it, and the denominator grows with the
    /// numerator so nothing accumulates. It is also independent of packet **rate** (both terms scale
    /// together, so unlike a wall-clock bound it implies no throughput floor), of **loss** (which hits
    /// every cycle alike), and of **`surplus_shares`** — which matters even now that the surplus is
    /// negotiated rather than Entry-private. The Exit knows the budget, not the spend: how many of a
    /// cycle's emitted shares turn out to be useful depends on the loss the Entry actually met, so no
    /// expected shares-per-packet ratio follows from the parameter. Comparing the batch's cycles
    /// against each other cancels it.
    ///
    /// ## The value
    ///
    /// A conforming Entry sits at ~0: with emission clamped to one cycle
    /// ([`hopr_protocol_pix::SHARE_EMISSION_WINDOW`]) the only off-front progress is boundary
    /// reordering. Spreading across `n` cycles gives `(n − 1) / n` — 0.5 at two cycles, 0.67 at three.
    /// 0.25 separates those with room on both sides.
    ///
    /// It bounds rather than eliminates: an Entry may divert up to this fraction and stay legal, so
    /// worst-case unpaid exposure becomes ~`1 / (1 − f)` cycles instead of `n`. Alternating — serving
    /// the front cycle honestly, then dumping on later ones — buys nothing, because the accounting only
    /// resets when the front cycle *completes*, which means it was paid for.
    ///
    /// Default: 0.25.
    #[default(0.25)]
    pub max_off_front_share_fraction: f64,

    /// Progress that must accumulate before
    /// [`max_off_front_share_fraction`](Self::max_off_front_share_fraction) is judged at all, in useful
    /// shares.
    ///
    /// A sample-size floor, not a tolerance: it does not bound how much a cheat can extract — the
    /// fraction does that — it only refuses to convict on thin evidence.
    ///
    /// Sized by the one case that would otherwise produce a false positive: a cycle made
    /// *unrecoverable* by loss. A polynomial that loses more than `surplus_shares` of its shares can
    /// never reach its threshold, so its cycle stops progressing while later ones continue, and the
    /// off-front fraction climbs to 1.0. That cycle is not something to close a Session over — it stops
    /// progressing, its service-gated [`max_recovery_idle`](Self::max_recovery_idle) deadline expires,
    /// it is retired, and the accounting resets on the new front. The sample floor only has to outlast
    /// that window: ~181 shares/s, the per-Session rate this was sized at, over 60 s is ~10 900, and
    /// 16 384 covers up to ~273 shares/s.
    ///
    /// Unlike an absolute tolerance this does not have to grow with Session length or track the mixer
    /// configuration — it is a floor on evidence, evaluated once and then continuously.
    ///
    /// Very large values can make this rule effectively inert for a Session. To disable share-order
    /// enforcement intentionally, prefer
    /// [`max_off_front_share_fraction = 1.0`](Self::max_off_front_share_fraction). No fixed upper bound
    /// is enforced because the accounting window can span multiple successor batches before the front
    /// advances.
    ///
    /// Default: 16384 shares.
    #[default(16384)]
    pub min_share_order_sample: u64,

    /// Cap on the provisional predeposit service budget.
    ///
    /// This buys the application an exchange while the current front cycle's deposit confirms on
    /// chain; it is not needed for the Session to become fundable, so it is a
    /// latency-versus-exposure dial rather than a correctness requirement. The initial front starts
    /// with this allowance, and it is restored for an unfunded successor after a paid front leaves
    /// the front, whether by recovery or a tolerated failure. Retiring an unfunded front does not
    /// grant it again.
    ///
    /// **Zero is supported and means strict prepay**: the Exit answers nothing until a sufficient
    /// deposit is confirmed. Everything on the path to funding — the `SsaRequest`, the Entry's
    /// commitment, the deposit itself, and the SURB keep-alive stream — bypasses the egress gate, so
    /// a zero budget stalls the application without ever stalling the funding handshake. Deliberately
    /// *not* rejected by [`validate_pix_supervision`] for that reason, unlike
    /// [`max_served_without_progress`](Self::max_served_without_progress), where zero would wedge a
    /// Session that has already paid.
    ///
    /// The effective budget is `min(target_useful_shares - 1, max_predeposit_packets)`, so this value
    /// is the binding one at any realistic set of PIX dimensions.
    ///
    /// These packets count towards the cycle's quota, yet those sent before its commitment arrived bring back no
    /// shares. A first cycle with fewer spare shares (`polys x surplus`) than this budget less
    /// [`max_served_without_progress`](Self::max_served_without_progress) may therefore not complete. Zero rules
    /// that out.
    ///
    /// Default: 10000 packets.
    #[default(10000)]
    pub max_predeposit_packets: u64,

    /// Pipeline slack of the egress credit: packets the gate serves for a front cycle beyond what its
    /// returned shares have earned.
    ///
    /// The funded gate admits packets for the front cycle while the number served stays below
    /// `min(quota, shares_seen x emitted / threshold + unproven) + slack`. `unproven` is the packets served
    /// before funding, or spent on what a predecessor left queued; the slack covers shares in flight or lost
    /// and share-less SURBs spent after funding. The key keeps its old name for configuration compatibility.
    ///
    /// What a predecessor left queued counts as `unproven` only up to the predeposit budget, so under strict
    /// prepay it uses the slack too. Either way it counts towards the successor's quota: with `C` such packets the
    /// successor serves at most `quota + slack - C` of its own, so its spare shares have to cover what `C` exceeds the
    /// slack by, on top of its loss.
    ///
    /// Default: 2048 packets.
    #[default(2048)]
    pub max_served_without_progress: u64,

    /// How long to retain recovered-SSA diagnostic records and observer ownership.
    ///
    /// Must be >= the reconstructor's `max_ack_await_time`. The compact paid-tail receipt is separate
    /// and may outlive this record; expiring a tombstone therefore does not truncate a FIFO drain.
    ///
    /// Default: 30 s.
    #[default(Duration::from_secs(30))]
    #[serde(with = "humantime_serde")]
    pub tombstone_retention_window: Duration,

    /// How the Exit keeps a funded cycle on course for its own deadline when the application is
    /// quiet.
    ///
    /// Every other field above is a rule for *stopping*. This one is the single rule for *going*, and
    /// it exists because the deadlines cannot be met by an idle Session: a funded cycle only recovers
    /// once its whole emission has ridden back to the Entry, so at production dimensions a Session
    /// averaging under ~32 return packets/s over a cycle loses its deposit to
    /// [`max_recovery_time`](Self::max_recovery_time) — which is every idle or light client.
    ///
    /// See [`PixFillConfig`] for what it costs and what it is bounded by.
    #[serde(default)]
    pub fill: PixFillConfig,
}

/// How the Exit fills the return direction of a funded PIX cycle when the application will not.
///
/// # Why the Exit has to send anything at all
///
/// A PIX Exit is paid per *return* packet. Each Exit → Entry packet spends one SURB carrying one
/// share, and a funded cycle only recovers — only unlocks the deposit it has already been paid — once
/// `polys × (threshold + surplus)` of them have gone out. That figure is 454 656 at the shipped
/// dimensions. Nothing in the protocol makes the *application* send them: an idle VPN client, a
/// tunnel between keystrokes, or a client that simply reads more than it writes all leave the Exit
/// holding a funded cycle that will never complete. `max_recovery_time` then retires it, which closes the
/// Session once `max_failed_cycles` is exceeded or no live cycle is left, and because
/// the deposit address derives from client and server commitments together, the money is stranded
/// rather than refunded.
///
/// So the Exit sends its own keep-alives — "fill" — at whatever rate the remaining emission needs to
/// clear the deadline, minus whatever the application is already providing. The mechanism is
/// deliberately the existing SURB-level keep-alive stream rather than a new message: every shipped
/// Entry already parses it, already counts it as a consumed SURB (so its balancer refills), and
/// already credits it as service against the successor gate.
///
/// # What it costs the client
///
/// One cycle's quota per deadline while idle, and nothing at all while the application is busier than
/// the required rate — [`heartbeat`](Self::heartbeat) is what fill drops to when organic egress
/// already covers the need. The client accepts this as the price of a Session that completes its
/// cycles; it funds successors exactly as it would have.
///
/// # What bounds it
///
/// Four separate things, because a rule that *sends* is the one rule in this module that could be
/// turned against the node running it:
///
/// * [`max_rate`](Self::max_rate) caps the instantaneous rate.
/// * [`min_surb_reserve`](Self::min_surb_reserve) stops fill from spending the SURBs the Session needs for its own
///   replies, as a ceiling on a reserve derived per Session from the Entry's announced buffer target.
/// * The stall rule holds fill at the heartbeat once the target cycle stops making progress, so a doomed cycle or a
///   doomed cycle cannot burn `max_rate × max_recovery_time` SURBs; a share-less SURB supply is ended by
///   [`max_shareless_surbs`](SupervisorConfig::max_shareless_surbs).
/// * The existing deadlines and the service gate are unchanged, and remain the backstop for a client that stops
///   supplying SURBs at all.
#[derive(Debug, Clone, PartialEq, smart_default::SmartDefault, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PixFillConfig {
    /// Whether the Exit originates fill keep-alives at all.
    ///
    /// Disabling it restores the behaviour of an Exit that only ever answers: funded cycles then
    /// complete if and only if the application returns enough traffic, and the ones that do not are
    /// closed by `max_recovery_time` with their deposits stranded. That is a defensible choice only
    /// for a deployment whose clients are known to saturate their Sessions.
    ///
    /// Default: `true`.
    #[default(true)]
    pub enabled: bool,

    /// The floor fill rate: one packet per this period, sent even when nothing needs sending.
    ///
    /// Fill never drops to silence while a funded cycle is in flight, for two reasons that have
    /// nothing to do with the deadline. The Entry's own idle eviction is refreshed by this traffic,
    /// and a Session whose Exit has gone quiet is one whose SURB balancer has no level report to act
    /// on. It is also what makes the ramp observable: a rate that is *only* ever the computed one
    /// cannot be told apart from a planner that has stopped planning.
    ///
    /// Must stay well below [`SupervisorConfig::max_recovery_silence`]: its shares are what refresh that clock.
    ///
    /// Expressed as a period rather than a rate because it is far below one packet per second and
    /// [`FillRate`] carries its own unit, so `1 / 60 s` is exact rather than a rounded fraction.
    ///
    /// Default: 60 s.
    #[default(Duration::from_secs(60))]
    #[serde(with = "humantime_serde")]
    pub heartbeat: Duration,

    /// Fraction of [`SupervisorConfig::max_recovery_time`] by which a cycle should be finished.
    ///
    /// The planner aims at `hard_deadline − (1 − finish_fraction) × max_recovery_time` rather than at
    /// the deadline itself, so the last quarter of the budget is margin: for the loss the
    /// [`loss_margin`](Self::loss_margin) does not cover, for a mixnet delay spike, and for the
    /// round trip the successor's commitment and deposit still need after this cycle recovers. Aiming
    /// at the deadline exactly would make every cycle a photo finish, and a cycle that misses is
    /// worth nothing at all rather than nearly everything.
    ///
    /// Default: 0.75.
    #[default(0.75)]
    pub finish_fraction: f64,

    /// Fraction by which the remaining emission is inflated to cover return-path loss.
    ///
    /// Fill counts packets it *sends*; the cycle advances on shares that *arrive*. The difference is
    /// return-path loss, which the Exit cannot observe directly — it sees the reconstructor's progress
    /// and nothing about the packets that produced none. Rather than infer a loss rate from a signal
    /// that also moves for a dozen other reasons, the planner simply sends this much extra and lets
    /// the ordinary re-planning each second absorb whatever the real figure turns out to be.
    ///
    /// Default: 0.05.
    #[default(0.05)]
    pub loss_margin: f64,

    /// Ceiling on the fill rate, in packets per second.
    ///
    /// This is the value that decides how much bandwidth an idle Session may cost, and it has to
    /// clear the floor a cycle actually needs: the largest quota this node accepts, spread over
    /// `finish_fraction × max_recovery_time`. `validate_incoming_session_pix_config` enforces exactly
    /// that, so a cap set below it is refused at load rather than discovered one stranded deposit at a
    /// time. It counts the cap only up to
    /// `MAX_ASSUMED_SESSION_PACKET_RATE`, since fill faster
    /// than a Session is assumed to carry finishes nothing sooner.
    ///
    /// Default: 250 packets/s, which is ~2.9 Mbps of Session data at full `SESSION_MTU` segments and
    /// over five times the 45 packets/s the shipped defaults require.
    #[default(250)]
    pub max_rate: u32,

    /// Ceiling on the SURBs that must remain estimated-available before a fill packet is emitted.
    ///
    /// Fill is the one egress on the Exit that has no application waiting on it, so it is the one
    /// that must yield. Spending the last SURBs on fill is not merely wasteful: a return packet with
    /// no SURB to ride holds *every* packet this node originates for the resolver's
    /// `surb_resolution_wait`, so an over-eager filler stalls the Session it is trying to save. The
    /// SURB-level notification is exempt from the reserve — it is the signal that asks for more SURBs —
    /// but it still needs an Entry that has shown it refills and at least one SURB to be sent on (see
    /// `PixFillControl::admit`). The heartbeat is not exempt, being fill at its floor rather than a
    /// different message.
    ///
    /// A ceiling rather than the figure used, because the two sides of the comparison are chosen by
    /// different nodes: the reserve is measured against the Exit's estimate of its own SURB buffer for
    /// the Session, and how deep that buffer is is the *Entry's* decision, announced with its
    /// initiation. The effective reserve is therefore never more than a quarter of the Entry's
    /// announced buffer target, floored at one. Without that, an operator sizing this against a
    /// production buffer would also be deciding — unintentionally — that every Session whose Entry
    /// asks for a shallower one can never be filled at all: the estimate never reaches the reserve,
    /// every fill packet is withheld, and the funded cycle strands on
    /// [`max_recovery_time`](SupervisorConfig::max_recovery_time).
    ///
    /// The derivation follows the target the Entry has *in force*, not only the one it announced at
    /// establishment: a `BalancerTarget` keep-alive carrying a different target re-derives the
    /// effective reserve, lowered as well as raised, so a client that steps down to a shallower buffer
    /// is not left with a reserve above anything it now supplies. That is the
    /// `SessionManagerConfig::surb_target_notify` path, which turns the announcement itself on. Once a
    /// closed Session starts draining (`drain_after_close`), the reserve stops following: the drain
    /// keeps the one it was admitted against.
    ///
    /// Default: 500, matching `SurbStoreConfig::distress_threshold`. Against the 7 000-SURB balancer
    /// target of the worked profile a quarter is 1 750, so the configured value is what binds there
    /// and the derivation only engages on a Session whose Entry asked for less than four times it.
    #[default(500)]
    pub min_surb_reserve: u64,

    /// Whether a Session closed at this Exit keeps draining its buffered SURBs into the funded cycle.
    ///
    /// A Session can end at the Exit long before its funded cycle does: the session server closes it,
    /// the operator calls `SessionManager::close_session`, or the peer reports a `SessionError`. The
    /// deposit that cycle was paid is only released once its whole emission has ridden back to the
    /// Entry, and the address it sits at derives from both nodes' commitments — so a cycle abandoned
    /// midway strands money both sides have already parted with rather than refunding it. With this
    /// on, the Exit answers such a close by keeping the keep-alive stream running until the cycle
    /// recovers, spending SURBs it is already holding on shares it has already been paid for.
    ///
    /// Deliberately narrow, and inert unless [`enabled`](Self::enabled) is set — a drain is fill,
    /// planned by the same rate law and carried by the same stream, so a disabled planner emits no
    /// rate to drain at. Three further conditions bound what it can cost:
    ///
    /// * it is entered only when the Exit's *estimated* SURB buffer, net of
    ///   [`min_surb_reserve`](Self::min_surb_reserve), covers the cycle's whole remaining emission — a drain that runs
    ///   out partway spends the reserve and recovers nothing, which is worse than not starting;
    /// * [`max_rate`](Self::max_rate) and that same reserve bound it exactly as they bound ordinary fill, and the
    ///   SURB-level notification — fill's one reserve-exempt packet — is switched off for the duration, since it asks
    ///   for more SURBs on behalf of a Session that is gone: the Entry itself may well still be there, but nothing is
    ///   left to act on the request, so no refill answers it;
    /// * [`max_recovery_idle`](SupervisorConfig::max_recovery_idle) and
    ///   [`max_recovery_time`](SupervisorConfig::max_recovery_time) end it whether or not it succeeds.
    ///
    /// Setting it to `false` restores the immediate teardown on every close path, byte for byte.
    ///
    /// Default: `true`.
    #[default(true)]
    pub drain_after_close: bool,
}

/// A rate at which the Exit originates PIX fill keep-alives.
///
/// A count over a period rather than a float, because it maps one-to-one onto
/// `RateController::set_rate_per_unit` and therefore says exactly what the stream will do. The
/// heartbeat is one packet per minute; expressing that as `0.0166… packets/s` and converting back
/// would be a rounding error in a value whose whole purpose is to be small and exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillRate {
    /// Packets to emit per [`per`](Self::per).
    pub packets: u32,
    /// The period [`packets`](Self::packets) is measured over. Never zero.
    pub per: Duration,
}

impl FillRate {
    /// Emit nothing. The rate a Session is left at once it has no funded cycle to fill for.
    pub const ZERO: Self = Self {
        packets: 0,
        per: Duration::from_secs(1),
    };

    /// `packets` per second.
    pub const fn per_second(packets: u32) -> Self {
        Self {
            packets,
            per: Duration::from_secs(1),
        }
    }

    /// One packet per `period` — the heartbeat form.
    pub const fn once_per(period: Duration) -> Self {
        Self {
            packets: 1,
            per: period,
        }
    }

    /// Whether this rate emits nothing.
    pub const fn is_zero(&self) -> bool {
        self.packets == 0
    }

    /// This rate in packets per second.
    ///
    /// Zero for a zero period as well as for zero packets: a period that cannot be divided by is not
    /// an infinite rate, it is a rate this planner refuses to have produced. Both routes by which a
    /// heartbeat reaches the planner guard against one — `validate_pix_supervision` rejects a zero for
    /// a config that was validated, and `SessionManager::new` raises it to a positive floor for the
    /// programmatic ones that never are — so this arm is a last line rather than the thing doing the
    /// work.
    pub fn as_packets_per_sec(&self) -> f64 {
        let per = self.per.as_secs_f64();
        if self.packets == 0 || per <= 0.0 {
            0.0
        } else {
            self.packets as f64 / per
        }
    }
}

// ---------------------------------------------------------------------------
// PixParams
// ---------------------------------------------------------------------------

/// PIX dimensions agreed upon during session negotiation.
///
/// Re-exported rather than defined here: this supervisor once carried its own `polys`/`threshold`
/// pair, which meant the same thing as the one a Session offers but named it differently and could
/// not be handed across the boundary without a field-by-field copy. `target_useful_shares` moved
/// onto the shared type with it.
///
/// That shared type is now the one the two nodes actually negotiate, down to the byte layout it is
/// packed into — so it carries a third field, the surplus. The supervisor never puts surplus into
/// [`target_useful_shares`](PixParams::target_useful_shares), because it advances no payment, but it
/// does use `threshold + surplus` to cap the recovered FIFO tail independently of the reconstructor.
pub use hopr_protocol_pix::PixParams;

// ---------------------------------------------------------------------------
// SessionPixEvent
// ---------------------------------------------------------------------------

/// Events consumed by the [`SessionPixSupervisor`](supervisor::SessionPixSupervisor).
#[derive(Debug, Clone)]
pub enum SessionPixEvent {
    /// The initial or next SSA request was successfully sent on the wire.
    ///
    /// Reported once per index of the batch, by the send of the original
    /// [`RequestSsa`](SessionPixAction::RequestSsa) only. A
    /// [`ResendSsaRequest`](SessionPixAction::ResendSsaRequest) never reports it: the batch has been
    /// requested once, and a repeated confirmation must not look like a second request.
    SsaRequestSent(SsaId<HoprPseudonym>),
    /// Part of an SSA commitment arrived, but the set is still incomplete.
    ///
    /// Reported per message, which is what makes the re-request timer an *idle* timer: the burst
    /// keeps pushing it out, and it only expires once delivery has actually stalled. It is also the
    /// only evidence that the Entry answered at all, which is what distinguishes a cycle worth
    /// re-asking for from one where nothing was ever delivered and there is no scope to name.
    ///
    /// For the same reason it ends the re-sending of a successor `SsaRequest` *for this cycle*: the
    /// Entry answers an admitted request with its commitment burst, so the first part of that burst
    /// proves the request was admitted. The re-sending of the batch ends when every member has reported
    /// one, since the Entry publishes the members one after another and may have been cut short before
    /// reaching the last of them.
    CommitmentProgress(SsaId<HoprPseudonym>),
    /// A verifiable commitment was installed in the reconstructor.
    ///
    /// Counts as this cycle's part for the re-sending of its batch exactly as
    /// [`CommitmentProgress`](Self::CommitmentProgress) does, for a commitment that arrived whole
    /// without a preceding one.
    CommitmentVerified(SsaId<HoprPseudonym>),
    /// The Exit's deposit pool reported a sufficient deposit for this SSA.
    ///
    /// The `amount` is the pool's, for the record and for the one check the supervisor still makes on
    /// it — that it is non-zero. Sufficiency itself is the pool's verdict; see
    /// `SessionPixSupervisor::on_deposit_confirmed`.
    DepositConfirmed {
        ssa_id: SsaId<HoprPseudonym>,
        amount: HoprBalance,
    },
    /// The deposit observer channel closed without delivering a confirmation.
    DepositObserverClosed(SsaId<HoprPseudonym>),
    /// Recovery progress snapshot from the reconstructor.
    RecoveryProgress(SsaRecoveryProgress<HoprPseudonym>),
    /// The Session's count of SURBs without a PIX share advanced; the supervisor reads the shared counter.
    SharelessSurbs,
    /// Early-recovery threshold reached.
    AlmostRecovered(SsaId<HoprPseudonym>),
    /// Full SSA recovery completed.
    Recovered(SsaId<HoprPseudonym>),
    /// Absolute per-SSA unverifiable-share count observation.
    UnverifiableShares {
        ssa_id: SsaId<HoprPseudonym>,
        observed_total: u64,
        /// Relayer that carried the offending share. Diagnostic only — it reaches the close log and
        /// nothing else, since the cycle is condemned whoever relayed the share.
        peer: OffchainPublicKey,
    },
    /// The session layer closed this Session at the Exit.
    ///
    /// The one event here that does not come from the packet pipeline: it is raised by the manager's
    /// own close paths — the session server's `WriteClosed`/`EmptyRead`, an operator's
    /// `close_session`, or a peer `SessionError` — rather than by an observation about a cycle.
    ///
    /// `drainable_surbs` is the Exit's *estimate* of the SURBs it may still spend, already net of the
    /// fill reserve. An estimate, and an upper bound at that: ring-buffer overwrites, store eviction
    /// and invalidated relayers are all unobserved. That is why the supervisor compares it against
    /// the whole remaining emission rather than a discounted one, and why the deadlines remain the
    /// backstop for a drain admitted on a figure that turns out to have been optimistic.
    SessionClosed { drainable_surbs: u64 },
    /// The Session's data plane was detached or attached; a wake-up and nothing more.
    ///
    /// The state itself is [`ServiceGate::data_plane_detached`], which the worker reads on every turn
    /// and feeds to the supervisor (see
    /// [`SessionPixSupervisor::set_data_plane_detached`](supervisor::SessionPixSupervisor)). A level,
    /// not an edge, so that a full command channel can lose neither a detach nor an attach, nor see
    /// them reordered: this event only makes an otherwise idle worker take a turn.
    DataPlaneChanged,
}

// ---------------------------------------------------------------------------
// SessionPixAction
// ---------------------------------------------------------------------------

/// Actions emitted by the [`SessionPixSupervisor`](supervisor::SessionPixSupervisor) for the caller to execute.
#[derive(Debug, Clone)]
pub enum SessionPixAction {
    /// Request one or more new SSAs with the given dimensions.
    ///
    /// Always non-empty, and always contiguous ascending indices. The whole batch travels in a single
    /// `SsaRequest` — one message, one `params` field — because every SSA in a Session shares the
    /// negotiated dimensions. Carrying the set rather than one id is what keeps the batch atomic:
    /// the carrier either puts all of them on the wire or none, and a partial failure releases every
    /// registration it made.
    ///
    /// Emitted once per batch. If the Entry has not answered a *successor* batch, it is
    /// [`ResendSsaRequest`](Self::ResendSsaRequest) that repeats it, not this: carrying this out again
    /// would register a second Exit commitment for the same indices, which the reconstructor refuses
    /// as a duplicate, and would ask the deposit pool a second time.
    RequestSsa {
        ssa_ids: Vec<SsaId<HoprPseudonym>>,
        params: PixParams,
    },
    /// Send the `SsaRequest` of an unanswered batch again, byte for byte.
    ///
    /// Emitted every [`SupervisorConfig::ssa_request_resend_interval`] while some member of a successor
    /// batch has had no reply from the Entry and an earlier generation is still being served — the Entry
    /// drops a successor request it is not yet willing to commit to, and tells nobody. The opening batch
    /// is re-sent at doubling gaps, at most
    /// [`SupervisorConfig::max_opening_ssa_request_resends`] times and never at or after its deadline, since its
    /// request can be lost on the return path. Always names
    /// the whole batch, including the members that have replied. The action driver does not send it while
    /// the Session holds no SURB, which would hold up the node's other packets for a best-effort repeat; it
    /// still refreshes the batch's registration, and reports nothing. Not emitted within a delivery
    /// window of the paid tail's hard deadline, which would end the Session before an admitted request
    /// could be answered, and not while — with the failure allowance spent — the non-service-gated
    /// deadline of a live cycle the re-send does not push is due within a window (a pause, which
    /// ends when that deadline is gone). For a successor batch the supervisor has already pushed the
    /// commitment deadlines of the members that have replied nothing by the time this is emitted; the opening
    /// batch's are not moved.
    ///
    /// `ssa_ids` names the batch rather than carrying a message: what goes on the wire is the exact
    /// message the matching [`RequestSsa`](Self::RequestSsa) sent, which the carrier kept. A fresh one
    /// could not be built — its Exit secrets are random and its deposit data is the pool's, neither of
    /// which would repeat.
    ///
    /// Coalescible, unlike [`RequestSsa`](Self::RequestSsa): dropping one is safe because the
    /// deadline was pushed when it was emitted and the next tick emits another. The carrier reports a
    /// `false` result when it can no longer send the batch — it does not match what was last
    /// requested, a member's registration is gone, or every member's commitment is already complete —
    /// and the supervisor then stops re-sending it. A failed *send* is logged and dropped instead, and
    /// the next tick tries again.
    ResendSsaRequest { ssa_ids: Vec<SsaId<HoprPseudonym>> },
    /// Ask the Entry to re-send the parts of one SSA's commitment that never arrived.
    ///
    /// Emitted when a partially delivered commitment has been quiet for
    /// [`SupervisorConfig::commitment_recommit_interval`], and repeated on that interval until the
    /// commitment verifies or the absolute delivery deadline closes the Session. The scope is not
    /// carried here: what is missing is the reconstructor's to say, and it can change between this
    /// action being emitted and being carried out, so the carrier reads it at the point of sending.
    ///
    /// Unlike [`RequestSsa`](Self::RequestSsa) this asks for nothing new and its failure is not
    /// terminal — the delivery deadline remains the backstop, so a dropped ask costs one interval.
    RequestCommitmentRetransmission {
        ssa_id: SsaId<HoprPseudonym>,
        params: PixParams,
    },
    /// Put the service gate in funded mode for the `front` cycle, or give a funded successor its own
    /// credit window.
    ReleaseService {
        front: SsaIndex,
        /// Packets the shares already accepted for `front` allow, as in
        /// [`ProgressNotification`](Self::ProgressNotification).
        earned: u64,
        /// Shares of a predecessor that handed over with its quota spent that never came back: at most
        /// this many of its SURBs are still ahead of the successor's.
        carried: u64,
    },
    /// Put the service gate in predeposit mode for the unfunded `front` cycle.
    WithholdService {
        front: Option<SsaIndex>,
        /// As in [`ReleaseService`](Self::ReleaseService), kept for when `front` is funded.
        carried: u64,
        /// Whether this follows a paid handoff, which restores the whole predeposit allowance. An
        /// unfunded cycle that takes over from a failed unfunded one gets what that one left. The worker applies
        /// either to the gate but forwards only a restoring one to the driver.
        restore_allowance: bool,
    },
    /// Raises the gate's egress credit for the funded `front` cycle: its returned shares now allow
    /// `earned` packets in total.
    ///
    /// Coalescible: `earned` is a high-water mark, so a later notification for the same cycle subsumes
    /// an earlier one, and one for another cycle is ignored by the gate.
    ProgressNotification { front: SsaIndex, earned: u64 },
    /// Shares were taken on a cycle whose progress tells the gate nothing: one behind the front, or one
    /// not recovering. Telemetry only: the driver refreshes the `hopr_pix_held_shares` gauge as it does
    /// on a [`ProgressNotification`](Self::ProgressNotification), and the gate is not touched.
    /// Coalescible.
    RefreshHeldShares,
    /// Close the session with the given reason.
    Close(SessionPixCloseReason),
    /// Retire a previously-used SSA from the reconstructor (idempotent).
    /// Emitted when an SSA's tombstone period expires so mid-session state
    /// does not accumulate.
    RetireSsa(SsaId<HoprPseudonym>),
    /// Set the rate at which the Exit originates its own fill keep-alives.
    ///
    /// Emitted only when the planned rate actually changes — see `fill::FillPlanner`, which is
    /// private to this crate — so the action stream carries decisions rather than a per-second
    /// heartbeat of its own.
    ///
    /// Deliberately **not** coalescible, unlike [`ProgressNotification`](Self::ProgressNotification).
    /// A dropped notification is replaced by the next one within an acknowledgement batch; a dropped
    /// rate change is not replaced at all, because the planner's hysteresis means it will not
    /// re-emit a value it believes is already applied. Dropping a drop to zero is the worst case:
    /// the Session would keep spending SURBs on a cycle that no longer exists. At not more than one
    /// per second against a 64-deep channel, treating a failure to deliver it as a wedged channel is
    /// the correct reading.
    SetFillRate(FillRate),
}

// ---------------------------------------------------------------------------
// SessionPixCloseReason
// ---------------------------------------------------------------------------

/// Internal close reasons emitted by the supervisor.
///
/// These are mapped to public [`ClosureReason`](crate::types::ClosureReason) by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub enum SessionPixCloseReason {
    /// The commitment delivery deadline expired.
    CommitmentTimeout,
    /// The deposit deadline expired without a sufficient deposit.
    DepositTimeout,
    /// The deposit observer channel closed without delivering a confirmation.
    DepositObserverClosed,
    /// Service was consumed but no useful progress was made — service-gated idle.
    RecoveryIdle,
    /// No share reached a funded front cycle for `max_recovery_silence`, regardless of service.
    RecoverySilence,
    /// The Entry supplied more than its share-less allowance (`max_shareless_surbs`, or twice the largest SURB
    /// target it has announced if that is larger) without a share to a funded front cycle.
    SharelessSurbs,
    /// The per-SSA hard recovery deadline expired.
    RecoveryDeadline,
    /// A polynomial's share set failed to open its commitment.
    ///
    /// There is no threshold behind this: the first report closes the Session, and the reported
    /// `observed_total` is diagnostic only. See the module documentation for why a tolerance would
    /// buy nothing — a failed part can never be reconstructed, so the cycle can never pay.
    UnverifiableShares,
    /// Too much of the batch's recovery progress landed on cycles behind the front one — see
    /// [`SupervisorConfig::max_off_front_share_fraction`].
    BatchServedOutOfOrder,
    /// A counter observation decreased (protocol violation).
    CounterRegression,
    /// Internal inconsistency (e.g., mismatched target, event on unknown SSA).
    InvalidTransition,
    /// The SSA set drained (all SSAs expired/recovered without a successor).
    NoSsaRemaining,
    /// The supervisor action driver failed or was dropped.
    SupervisorUnavailable,
    /// The Session was closed at the Exit with nothing left worth draining.
    ///
    /// Not a fault: it is the ordinary end of a Session whose funded cycle the Exit cannot finish out
    /// of the SURBs it holds — or which had no funded cycle at all. What it reports is that the
    /// Session ended because it was closed, rather than because one of the deadlines above expired.
    SessionClosed,
    /// The funded cycle recovered after the Session had already been closed at the Exit.
    ///
    /// The good outcome of a drain, and the reason the drain exists: the deposit the Entry paid for
    /// that cycle is released rather than stranded. A drain that instead runs out of SURBs or of
    /// shares closes with [`RecoveryIdle`](Self::RecoveryIdle) or
    /// [`RecoveryDeadline`](Self::RecoveryDeadline), which is why there is no third reason here.
    Drained,
}

// ---------------------------------------------------------------------------
// Re-exports from submodules
// ---------------------------------------------------------------------------

// `GateClosed` is re-exported despite nothing in the crate naming it today: it is the error type of
// both [`ServiceGate::acquire`] and [`ServiceGate::try_acquire_sync`], and an error a caller cannot
// name is one it cannot match on or downcast to. `manager` currently only forwards it into an
// `io::Error`, which is why the import reads as unused.
#[allow(unused_imports)]
pub use gate::{GateBlockReason, GateClosed, GateVerdict, ServiceGate};
/// The state machine itself, for benchmarks only.
///
/// `supervisor` is otherwise private on purpose: the worker owns the only instance that exists in
/// production, and driving one by hand means supplying the `Instant` and served-count arguments
/// that the worker derives from the gate. A benchmark is exactly the case where doing so is the
/// point — [`SessionPixSupervisor::handle_event`] runs once per acknowledgement batch, which is the
/// highest-rate input this module has, and it cannot be measured from outside the crate otherwise.
/// Same gate as [`SessionManager::pre_populate_session`](crate::SessionManager::pre_populate_session).
#[cfg(any(feature = "benchmark", test))]
pub use supervisor::SessionPixSupervisor;
pub use supervisor::SharelessTally;
pub use worker::{ActionRx, SessionPixSupervisorHandle, spawn_supervisor_worker};

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Range-checks the two [`PixFillConfig`] fractions, ahead of anything that computes with them.
///
/// Extracted from [`validate_pix_supervision`] because it is not the first validator to see them.
/// `validate_incoming_session_pix_config` derives the fill floor a cycle of the widest accepted
/// quota needs, and `SessionManager::start` calls it *before* `validate_pix_supervision` — as does
/// `HoprProtocolConfig`, where one is a field validator and the other a schema-level one. That
/// derivation runs `Duration::mul_f64(finish_fraction)`, which panics on a `NaN`, a negative, or a
/// product the monotonic clock cannot represent. A single `finish_fraction: .nan` in a YAML file
/// would therefore abort the node at load instead of being reported as the configuration error it
/// is; values above one, or a negative `loss_margin`, would quietly compute a floor lower than the
/// one the cycle needs. Both callers run this first so neither outcome is reachable.
///
/// Finiteness is tested before every range, and the ranges are two-sided, for the reason spelled out
/// on `max_off_front_share_fraction`: every IEEE comparison against `NaN` is false, so a one-sided
/// test admits it — and a `NaN` here is not inert. It propagates through the aim point into the
/// required rate, and a `NaN` rate compares false against every hysteresis threshold, so the planner
/// would hold whatever it last emitted for the life of the Session.
pub(crate) fn validate_fill_fractions(fill: &PixFillConfig) -> Result<(), TransportSessionError> {
    // Zero is excluded at the low end because it puts the aim point at the instant the cycle's clock
    // started — the planner would demand a whole cycle's emission within one sampling interval and
    // clamp to `max_rate` forever. One is included: aiming exactly at the hard deadline is a
    // defensible, if tight, choice.
    if !fill.finish_fraction.is_finite() || !(0.0 < fill.finish_fraction && fill.finish_fraction <= 1.0) {
        return Err(TransportSessionError::InvalidConfig(format!(
            "fill.finish_fraction ({}) must be a finite fraction in (0.0, 1.0]",
            fill.finish_fraction
        )));
    }
    // One is excluded at the top: a margin of 100 % doubles every cycle's emission budget, which is
    // not loss tolerance but a second cycle's worth of traffic. Zero is allowed and means "assume a
    // lossless return path", which is wrong but bounded — the per-second re-plan catches up.
    if !fill.loss_margin.is_finite() || !(0.0..1.0).contains(&fill.loss_margin) {
        return Err(TransportSessionError::InvalidConfig(format!(
            "fill.loss_margin ({}) must be a finite fraction in [0.0, 1.0)",
            fill.loss_margin
        )));
    }
    Ok(())
}

/// Validates that [`SupervisorConfig`] and [`SsaReconstructorConfig`] are
/// mutually consistent.
///
/// Returns an error if constraints are violated.
pub fn validate_pix_supervision(
    cfg: &SupervisorConfig,
    reconstructor_cfg: &SsaReconstructorConfig,
) -> Result<(), TransportSessionError> {
    if !(1..=crate::MAX_SSA_BATCH_SIZE).contains(&cfg.ssas_per_request) {
        return Err(TransportSessionError::InvalidConfig(format!(
            "ssas_per_request ({}) must be between 1 and {}",
            cfg.ssas_per_request,
            crate::MAX_SSA_BATCH_SIZE
        )));
    }
    // Zero would close the Session on the first lost cycle *and* on the last one standing, which is
    // the same thing at the shipping batch size but silently disables batching above it. The
    // supervisor clamps to one where it reads this; rejecting here is what an operator sees.
    if cfg.max_failed_cycles == 0 {
        return Err(TransportSessionError::InvalidConfig(
            "max_failed_cycles must be non-zero".into(),
        ));
    }
    if cfg.max_shareless_surbs == 0 {
        return Err(TransportSessionError::InvalidConfig(
            "max_shareless_surbs must be non-zero".into(),
        ));
    }
    if cfg.max_ssa_delivery_time.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "max_ssa_delivery_time must be non-zero".into(),
        ));
    }
    // Both halves are dead config rather than merely odd. A zero interval fires the re-request timer
    // on the same instant it is armed, so every arriving commitment message answers itself with an
    // ask; an interval at or above the delivery deadline never fires before the deadline closes the
    // Session, which is exactly the failure the timer exists to prevent — and neither is visible to
    // the operator anywhere but here.
    if cfg.commitment_recommit_interval.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "commitment_recommit_interval must be non-zero".into(),
        ));
    }
    if cfg.commitment_recommit_interval >= cfg.max_ssa_delivery_time {
        return Err(TransportSessionError::InvalidConfig(format!(
            "commitment_recommit_interval ({:?}) must be shorter than max_ssa_delivery_time ({:?}), or a partially \
             delivered commitment is never re-requested before the Session closes",
            cfg.commitment_recommit_interval, cfg.max_ssa_delivery_time
        )));
    }
    // The resend cadence of an unanswered successor request, with the same two dead ends. A zero
    // interval is refused rather than read as "disabled" — that reading is reserved for a config that
    // never went through here, where the supervisor treats it as off so it cannot spin; an operator
    // who wrote it has asked for something this cannot do.
    //
    // Each re-send pushes the commitment deadline to `now + max_ssa_delivery_time` (batch-scaled), so
    // an interval at or above the delivery time at a batch of one would let the next tick find the
    // deadline already gone, and the re-send could never be admitted in time. That is exact for the
    // smallest batch there is; above it the scaled window is longer and the check, made on the
    // unscaled value, is merely conservative. And each one refreshes the idle timer of the Exit's
    // pending registration, which the reconstructor reclaims after `incomplete_commitment_lifetime` —
    // an interval at or above that lets the registration expire between two re-sends, and the action
    // driver stops re-sending for a registration that is gone.
    //
    // *Half* of the lifetime, not the lifetime: a re-send is coalescible, so one that is dropped on a
    // full action channel refreshes nothing, and an interval just under the lifetime would let the
    // registration lapse after that single drop. Twice the interval under the lifetime is the margin
    // for one missed cadence. It assumes the driver otherwise keeps up — a longer run of dropped
    // re-sends can still let the registration lapse, which ends the re-sends and leaves the batch to
    // its own deadline, with nothing sent and so nothing stranded.
    //
    // Both are rejected rather than clamped, even though the 3 s default fails them for a config that
    // was valid before this field existed (a `max_ssa_delivery_time` of 3 s or less, or an
    // `incomplete_commitment_lifetime` of 6 s or less): such a config must set the interval below the
    // one and below half of the other, and a silently shortened default would hide that it was asked
    // to run something it cannot.
    if cfg.ssa_request_resend_interval.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "ssa_request_resend_interval must be non-zero".into(),
        ));
    }
    if cfg.ssa_request_resend_interval >= cfg.max_ssa_delivery_time {
        return Err(TransportSessionError::InvalidConfig(format!(
            "ssa_request_resend_interval ({:?}) must be shorter than max_ssa_delivery_time ({:?}), or a re-sent \
             successor request finds its commitment deadline already passed",
            cfg.ssa_request_resend_interval, cfg.max_ssa_delivery_time
        )));
    }
    if cfg.ssa_request_resend_interval.saturating_mul(2) >= reconstructor_cfg.incomplete_commitment_lifetime {
        return Err(TransportSessionError::InvalidConfig(format!(
            "ssa_request_resend_interval ({:?}) must be shorter than half of incomplete_commitment_lifetime ({:?}), \
             or a single missed re-send lets the pending registration it keeps alive expire",
            cfg.ssa_request_resend_interval, reconstructor_cfg.incomplete_commitment_lifetime
        )));
    }
    // A repeat reaching the Entry more than 3 s after it published makes it publish again, at the cost of
    // one of the cycle's `MAX_COMMITMENT_RETRANSMISSIONS`, so more opening re-sends than that would only
    // exhaust what the cycle has to spend.
    if cfg.max_opening_ssa_request_resends > u32::from(hopr_protocol_pix::MAX_COMMITMENT_RETRANSMISSIONS) {
        return Err(TransportSessionError::InvalidConfig(format!(
            "max_opening_ssa_request_resends ({}) must not exceed MAX_COMMITMENT_RETRANSMISSIONS ({})",
            cfg.max_opening_ssa_request_resends,
            hopr_protocol_pix::MAX_COMMITMENT_RETRANSMISSIONS
        )));
    }
    if cfg.max_deposit_wait.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "max_deposit_wait must be non-zero".into(),
        ));
    }
    if cfg.max_recovery_idle.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "max_recovery_idle must be non-zero".into(),
        ));
    }
    if cfg.max_recovery_time.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "max_recovery_time must be non-zero".into(),
        ));
    }
    if cfg.tombstone_retention_window.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "tombstone_retention_window must be non-zero".into(),
        ));
    }
    if cfg.max_served_without_progress == 0 {
        return Err(TransportSessionError::InvalidConfig(
            "max_served_without_progress must be non-zero".into(),
        ));
    }
    // A fraction outside 0..=1 is unreachable rather than strict — the ratio can never exceed 1 — so a
    // typo would silently disable the check instead of tightening it.
    if !cfg.max_off_front_share_fraction.is_finite() || !(0.0..=1.0).contains(&cfg.max_off_front_share_fraction) {
        return Err(TransportSessionError::InvalidConfig(format!(
            "max_off_front_share_fraction ({}) must be a fraction between 0.0 and 1.0",
            cfg.max_off_front_share_fraction
        )));
    }
    // Zero would judge the very first off-front share, which mixnet reordering alone can produce.
    if cfg.min_share_order_sample == 0 {
        return Err(TransportSessionError::InvalidConfig(
            "min_share_order_sample must be non-zero".into(),
        ));
    }
    // A zero period is not a fast heartbeat, it is a division by zero in `FillRate::as_packets_per_sec`
    // and an assertion inside `RateController::set_rate_per_unit`. Checked whether or not fill is
    // enabled, so that turning it on later cannot fail in a way that only shows up at run time.
    if cfg.fill.heartbeat.is_zero() {
        return Err(TransportSessionError::InvalidConfig(
            "fill.heartbeat must be non-zero".into(),
        ));
    }
    // Shared with `validate_incoming_session_pix_config`, which runs *earlier* and does arithmetic
    // with both of these — see the function's own documentation.
    validate_fill_fractions(&cfg.fill)?;
    // Zero would be a disabled filler that still claims to be enabled, which is the one state an
    // operator cannot diagnose from the metrics: the rate gauge would sit at the heartbeat and the
    // cycles would strand anyway. `enabled` is how fill is turned off.
    //
    // The upper bound is where `RateController` stops being able to represent the request: its
    // `MIN_DELAY` is 100 µs, so anything above 10 000 packets/s is silently clamped, and a silent
    // clamp on the one parameter that bounds egress is worse than a refusal. It is also ~83 Mbps of
    // keep-alives, which no Session should be asked to produce.
    if !(1..=MAX_FILL_RATE).contains(&cfg.fill.max_rate) {
        return Err(TransportSessionError::InvalidConfig(format!(
            "fill.max_rate ({}) must be between 1 and {MAX_FILL_RATE} packets/s",
            cfg.fill.max_rate
        )));
    }
    // Zero would let fill spend the Session's last SURB. That is not merely wasteful: a return packet
    // that finds no SURB blocks every packet this node originates for the resolver's
    // `surb_resolution_wait`, so the reserve is what keeps the filler from stalling the Session it is
    // filling for.
    if cfg.fill.min_surb_reserve == 0 {
        return Err(TransportSessionError::InvalidConfig(
            "fill.min_surb_reserve must be non-zero".into(),
        ));
    }
    if cfg.max_recovery_idle < reconstructor_cfg.max_ack_await_time {
        return Err(TransportSessionError::InvalidConfig(
            "max_recovery_idle must be >= max_ack_await_time".into(),
        ));
    }
    // An Exit below the floor asks for its next batch before any conforming Entry will admit the
    // request. The Entry's gate is computed at the floor precisely because this value does not travel
    // on the wire (see `MIN_EARLY_RECOVERY_THRESHOLD`), so the mismatch cannot be detected on the
    // link: the early request is dropped and nothing acknowledges the refusal. The supervisor re-sends
    // it while the predecessor is served, so a below-floor Exit is no longer fatal on its own — but it
    // spends one SURB per `ssa_request_resend_interval` for every cycle until emission reaches the
    // floor, and every one of those is a request the Entry has to refuse. Rejecting it here turns a
    // silent remote cost into a local startup error, which is the only place the operator who set the
    // value can see it.
    //
    // Written as a range rather than `< floor`, and with the finiteness test in front, for the same
    // reason `max_off_front_share_fraction` above is: every IEEE comparison against `NaN` is false, so
    // `NaN < floor` admits it, and a `NaN` threshold is not inert — `ceil` leaves it `NaN` and casting
    // that to an integer saturates to zero, so the Exit signals early recovery on its first
    // reconstructed polynomial. That is the *earliest* possible request against a gate whose entire
    // job is to refuse early ones.
    if !reconstructor_cfg.early_recovery_threshold.is_finite()
        || !(hopr_protocol_pix::MIN_EARLY_RECOVERY_THRESHOLD..=1.0)
            .contains(&reconstructor_cfg.early_recovery_threshold)
    {
        return Err(TransportSessionError::InvalidConfig(format!(
            "early_recovery_threshold ({}) must be a finite fraction between MIN_EARLY_RECOVERY_THRESHOLD ({}) and \
             1.0; a lower value asks for the next SSA batch before a conforming Entry admits the request",
            reconstructor_cfg.early_recovery_threshold,
            hopr_protocol_pix::MIN_EARLY_RECOVERY_THRESHOLD
        )));
    }
    // Documented invariant: tombstone must outlive the ack window.
    if cfg.tombstone_retention_window < reconstructor_cfg.max_ack_await_time {
        return Err(TransportSessionError::InvalidConfig(
            "tombstone_retention_window must be >= max_ack_await_time (otherwise late acks arrive after the tombstone \
             expires)"
                .into(),
        ));
    }
    // The supervisor must give up on a stalled SSA before the reconstructor reclaims the state it
    // would need to finish one. Written against `unused_verifier_lifetime` because that is now the
    // only duration governing a live cycle: it is measured from the last acknowledged share
    // *anywhere* in the cycle, so a cycle that is still being served never expires and the two
    // deadlines only ever race on a cycle that has genuinely stopped.
    //
    // This replaces a comparison against `incomplete_ssa_lifetime`, which no longer exists. That
    // field was inert in any case — it was clamped to the larger of the two lifetimes, so the
    // default configuration always resolved it to 1800 s rather than its own 600 s — which is
    // exactly the kind of hand-held lifetime pairing that scoping reclamation to the cycle removed.
    if cfg.max_recovery_idle >= reconstructor_cfg.unused_verifier_lifetime {
        return Err(TransportSessionError::InvalidConfig(
            "max_recovery_idle must be < unused_verifier_lifetime".into(),
        ));
    }
    // The share-silence bound is only useful between the idle rule and the reconstructor's reclaim: at or
    // below `max_recovery_idle` it pre-empts the idle rule, and at or above `unused_verifier_lifetime`
    // the reconstructor reclaims the cycle first (same reason as the idle bound above). With fill on,
    // it must also clear the heartbeat, whose shares are what refresh it.
    if cfg.max_recovery_silence <= cfg.max_recovery_idle {
        return Err(TransportSessionError::InvalidConfig(format!(
            "max_recovery_silence ({:?}) must be > max_recovery_idle ({:?})",
            cfg.max_recovery_silence, cfg.max_recovery_idle
        )));
    }
    if cfg.max_recovery_silence >= reconstructor_cfg.unused_verifier_lifetime {
        return Err(TransportSessionError::InvalidConfig(
            "max_recovery_silence must be < unused_verifier_lifetime".into(),
        ));
    }
    if cfg.fill.enabled && cfg.max_recovery_silence <= cfg.fill.heartbeat {
        return Err(TransportSessionError::InvalidConfig(format!(
            "max_recovery_silence ({:?}) must be > fill.heartbeat ({:?}); the heartbeat's shares are what refresh it",
            cfg.max_recovery_silence, cfg.fill.heartbeat
        )));
    }
    // Reject durations that would overflow the monotonic clock when used as
    // deadlines. See `MAX_SUPERVISOR_DURATION`.
    //
    // The first two are checked *as armed*, i.e. multiplied by the batch size, because that product
    // is the duration a deadline is actually set to. Checking the unscaled value would let a config
    // pass here and then be silently clamped at arming time, which is the failure mode this cap
    // exists to make loud.
    //
    // The other three are not scaled, so the scaling fact travels per entry rather than being
    // asserted for the whole loop. A blanket "as armed for a batch of N" invites the operator to
    // divide the reported figure by N and conclude they configured a value they did not — which is
    // the same class of misdirection the cap exists to prevent.
    for (name, dur, scaled) in [
        (
            "max_ssa_delivery_time",
            scaled_deadline(cfg.max_ssa_delivery_time, cfg.ssas_per_request),
            true,
        ),
        (
            "max_deposit_wait",
            scaled_deadline(cfg.max_deposit_wait, cfg.ssas_per_request),
            true,
        ),
        ("max_recovery_idle", cfg.max_recovery_idle, false),
        ("max_recovery_silence", cfg.max_recovery_silence, false),
        ("max_recovery_time", cfg.max_recovery_time, false),
        ("tombstone_retention_window", cfg.tombstone_retention_window, false),
        ("fill.heartbeat", cfg.fill.heartbeat, false),
    ] {
        if dur > MAX_SUPERVISOR_DURATION {
            let armed = if scaled {
                format!(", as armed for a batch of {}", cfg.ssas_per_request)
            } else {
                String::new()
            };
            return Err(TransportSessionError::InvalidConfig(format!(
                "{name} ({dur:?}{armed}) must not exceed {MAX_SUPERVISOR_DURATION:?}"
            )));
        }
    }
    // The registration rules below come after the representability cap, so that an absurd duration is
    // reported as that rather than as a window longer than the lifetime.
    // The last refresh of a silent batch's pending registration is its last (re-)send, and the
    // commitment deadline is one window after that send: the original request (opening re-sends move
    // no deadline), or a successor whose re-sends stopped at the front. The original request refreshes the
    // registration just before it goes out and again just before the deadline starts, so a slow
    // deposit pool does not eat into it. A window that is not shorter than
    // the lifetime lets the Entry answer in time but after the registration is gone, which the Exit
    // rejects as a missing commitment and closes the Session, after the Entry was told to deposit.
    // Strict `<` suffices because the driver refreshes when it carries out the send, which is after
    // the supervisor pushed the deadline. A dropped final successor re-send moves the deadline without
    // refreshing, but an answer to the request before it would then have to take longer than the whole
    // lifetime, which is already longer than the window. The widest window is taken; dynamic batching
    // only picks smaller batches.
    let window = scaled_deadline(cfg.max_ssa_delivery_time, cfg.ssas_per_request);
    if window >= reconstructor_cfg.incomplete_commitment_lifetime {
        return Err(TransportSessionError::InvalidConfig(format!(
            "max_ssa_delivery_time ({:?}) scaled by ssas_per_request ({}) gives a delivery window of {:?}, which must \
             be shorter than incomplete_commitment_lifetime ({:?}), or a request answered late in its window finds \
             its pending registration gone, after the Entry was told to deposit",
            cfg.max_ssa_delivery_time, cfg.ssas_per_request, window, reconstructor_cfg.incomplete_commitment_lifetime
        )));
    }
    // The two recovery clocks measure different things and only one of them is an anti-drip rule.
    // `max_recovery_idle` is service-gated, so it spares a Session that is merely quiet and closes
    // one that is consuming service while returning nothing. `max_recovery_time` is neither gated nor
    // refreshable — it is a resource backstop for the slot and the reconstructor state, and is
    // documented as such throughout this module.
    //
    // Set at or below the idle deadline, the backstop fires first on *every* cycle. The idle rule —
    // the only instrument that can tell a slow honest Session from a cheating one — becomes
    // unreachable, and honest Sessions are closed on `RecoveryDeadline` instead. Both values pass
    // every check above individually, so this inversion is invisible unless the two are compared.
    //
    // Checked after the cap loop deliberately. An over-cap `max_recovery_idle` cannot satisfy this
    // rule either — no legal `max_recovery_time` exceeds it — so running this first would make the
    // cap's own `max_recovery_idle` branch unreachable and swap a precise diagnostic for a vaguer
    // one. Representability first, then policy.
    if cfg.max_recovery_time <= cfg.max_recovery_idle {
        return Err(TransportSessionError::InvalidConfig(format!(
            "max_recovery_time ({:?}) must be > max_recovery_idle ({:?}); the hard deadline is a resource backstop, \
             and at or below the idle deadline it pre-empts the service-gated idle rule on every cycle",
            cfg.max_recovery_time, cfg.max_recovery_idle
        )));
    }
    Ok(())
}

/// Upper bound on any supervisor duration, as it is actually armed.
///
/// 24 h is far above anything a supervisor deadline should be, and the point is not the number but
/// the failure it forecloses: every phase reads an absent deadline as *no deadline*, and
/// `Instant::checked_add` returns `None` for a duration the monotonic clock cannot represent. So a
/// large enough configured value does not produce a long deadline, it produces none at all — the
/// supervisor silently stops enforcing that phase.
///
/// Enforced twice, and deliberately so. [`validate_pix_supervision`] *rejects* a config above it,
/// which is what an operator should see. `SessionManager::new` *clamps* to it, because nothing in
/// this crate calls `validate` and a programmatically assembled config would otherwise reach the
/// supervisor unchecked.
pub(crate) const MAX_SUPERVISOR_DURATION: Duration = Duration::from_secs(86400);

/// Upper bound on [`PixFillConfig::max_rate`], in packets per second.
///
/// Set where `RateController` stops being able to honour the request rather than at a bandwidth an
/// operator would recognise: its `MIN_DELAY` of 100 µs makes 10 000 packets/s the fastest rate it can
/// express, and anything above it is clamped without a word. A cap that is *silently* not applied is
/// the failure this constant forecloses; that it is also ~83 Mbps of keep-alives is a second reason,
/// not the first one.
pub(crate) const MAX_FILL_RATE: u32 = 10_000;

/// How often the fill planner re-derives the required rate.
///
/// One second is chosen against the two quantities it has to track. The required rate moves on the
/// scale of the recovery deadline (hours), so nothing is lost by sampling it slowly; the *organic*
/// rate moves on the scale of an application turning on, and a sampling interval far below the
/// [`ORGANIC_WINDOW`] would measure scheduler jitter rather than throughput. It is also the unit the
/// planner falls back to when the aim point is already in the past, which is why it must be a
/// duration a rate can meaningfully be quoted over.
pub(crate) const SAMPLING_INTERVAL: Duration = Duration::from_secs(1);

/// Time constant of the exponential average the planner keeps of organic egress.
///
/// The point of the average is to answer "is the application already covering the need", and to
/// answer it without either chasing bursts or lagging a genuine start. Ten seconds is roughly the
/// duration over which a Session's throughput is a meaningful number at all — below it a TCP-shaped
/// workload is all bursts, above it the planner keeps filling for ten seconds after the application
/// has stopped, which is exactly the case fill exists to catch.
pub(crate) const ORGANIC_WINDOW: Duration = Duration::from_secs(10);

/// A per-cycle deadline duration as it is actually armed for a batch of `ssas_per_request`.
///
/// One place computes this so the validator and the supervisor cannot disagree about what a
/// configuration means. `ssas_per_request` is clamped rather than trusted, because a supervisor can be
/// constructed from a config that never went through [`validate_pix_supervision`]; the multiplication
/// saturates for the same reason.
pub(crate) fn scaled_deadline(per_cycle: Duration, ssas_per_request: usize) -> Duration {
    per_cycle.saturating_mul(ssas_per_request.clamp(1, crate::MAX_SSA_BATCH_SIZE) as u32)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

// Deliberately *not* gated on `runtime-tokio`: every test below is a synchronous `#[test]` over the
// pure validator, and `default = []`, so a feature gate here removed the whole suite from
// `cargo test -p hopr-transport-session`. The gate was invisible because the workspace build
// unifies the feature in from other crates — the coverage was only missing for the one command an
// operator of this crate would run.
/// An arbitrary relayer, for the tests that have to name one in a `SessionPixEvent`.
#[cfg(test)]
pub(crate) fn test_peer() -> OffchainPublicKey {
    use hopr_api::{OffchainKeypair, types::crypto::prelude::Keypair};

    *OffchainKeypair::random().public()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hopr_protocol_pix::SsaReconstructorConfig;

    use super::*;

    fn valid_cfg() -> SupervisorConfig {
        SupervisorConfig {
            ssas_per_request: 1,
            allow_dynamic_ssa_batches: true,
            max_failed_cycles: 1,
            max_ssa_delivery_time: Duration::from_secs(20),
            commitment_recommit_interval: Duration::from_secs(3),
            ssa_request_resend_interval: Duration::from_secs(3),
            max_opening_ssa_request_resends: 2,
            max_deposit_wait: Duration::from_secs(60),
            max_recovery_idle: Duration::from_secs(60),
            max_recovery_silence: Duration::from_secs(360),
            max_shareless_surbs: 20_000,
            max_recovery_time: Duration::from_secs(3600),
            max_predeposit_packets: 1024,
            max_served_without_progress: 256,
            max_off_front_share_fraction: 0.25,
            min_share_order_sample: 16384,
            tombstone_retention_window: Duration::from_secs(30),
            fill: PixFillConfig::default(),
        }
    }

    fn valid_rcn_cfg() -> SsaReconstructorConfig {
        SsaReconstructorConfig {
            max_ack_await_time: Duration::from_secs(10),
            unused_verifier_lifetime: Duration::from_secs(600),
            ..Default::default()
        }
    }

    #[test]
    fn validation_accepts_valid_configs() {
        assert!(validate_pix_supervision(&valid_cfg(), &valid_rcn_cfg()).is_ok());
    }

    #[test]
    fn dynamic_ssa_batches_are_enabled_by_default() {
        assert!(SupervisorConfig::default().allow_dynamic_ssa_batches);
    }

    #[test]
    fn validation_rejects_zero_max_ssa_delivery_time() {
        let mut cfg = valid_cfg();
        cfg.max_ssa_delivery_time = Duration::ZERO;
        assert!(validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_err());
    }

    #[test]
    fn validation_rejects_zero_max_deposit_wait() {
        let mut cfg = valid_cfg();
        cfg.max_deposit_wait = Duration::ZERO;
        assert!(validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_err());
    }

    /// Both ends of the re-request interval are dead config, and invisible anywhere but here.
    ///
    /// Asserts on the messages: a zero interval also trips nothing else, but an interval at or above
    /// the delivery deadline would stay green under `is_err()` if the branch naming it were deleted,
    /// since a lone `is_err()` cannot see which guard fired.
    #[test]
    fn validation_rejects_a_recommit_interval_that_cannot_fire() {
        let message_of = |cfg: &SupervisorConfig| match validate_pix_supervision(cfg, &valid_rcn_cfg()) {
            Err(TransportSessionError::InvalidConfig(message)) => message,
            other => panic!("expected an invalid-config error, got {other:?}"),
        };

        let mut zero = valid_cfg();
        zero.commitment_recommit_interval = Duration::ZERO;
        assert!(
            message_of(&zero).contains("commitment_recommit_interval must be non-zero"),
            "a zero interval fires on the instant it is armed, so every arriving part answers itself"
        );

        let mut too_long = valid_cfg();
        too_long.commitment_recommit_interval = too_long.max_ssa_delivery_time;
        assert!(
            message_of(&too_long).contains("must be shorter than max_ssa_delivery_time"),
            "an interval at the deadline never fires before the Session closes"
        );

        // And the shipping default satisfies it, which is what makes the rule safe to enforce.
        assert!(validate_pix_supervision(&SupervisorConfig::default(), &SsaReconstructorConfig::default()).is_ok());
    }

    /// The cap on opening re-sends may not exceed the commitment retransmissions a cycle has to spend.
    #[test]
    fn validation_bounds_the_opening_resend_cap() -> anyhow::Result<()> {
        use anyhow::Context;

        let mut at_the_bound = valid_cfg();
        at_the_bound.max_opening_ssa_request_resends = u32::from(hopr_protocol_pix::MAX_COMMITMENT_RETRANSMISSIONS);
        validate_pix_supervision(&at_the_bound, &valid_rcn_cfg()).context("the bound itself is valid")?;

        let mut zero = valid_cfg();
        zero.max_opening_ssa_request_resends = 0;
        validate_pix_supervision(&zero, &valid_rcn_cfg()).context("zero turns the opening re-sends off")?;

        let mut over = valid_cfg();
        over.max_opening_ssa_request_resends = u32::from(hopr_protocol_pix::MAX_COMMITMENT_RETRANSMISSIONS) + 1;
        match validate_pix_supervision(&over, &valid_rcn_cfg()) {
            Err(TransportSessionError::InvalidConfig(message)) => {
                assert!(message.contains("max_opening_ssa_request_resends"), "got {message}")
            }
            other => anyhow::bail!("expected an invalid-config error, got {other:?}"),
        }

        validate_pix_supervision(&SupervisorConfig::default(), &SsaReconstructorConfig::default())
            .context("the shipping default is valid")?;
        Ok(())
    }

    /// Opening re-send gaps are not bounded on their own: a config is valid as long as the delivery window
    /// fits inside the registration's lifetime, however far apart the re-sends within it are.
    #[test]
    fn validation_accepts_opening_resend_gaps_inside_the_delivery_window() -> anyhow::Result<()> {
        use anyhow::Context;

        let rcn = SsaReconstructorConfig {
            incomplete_commitment_lifetime: Duration::from_secs(17),
            ..valid_rcn_cfg()
        };
        let mut cfg = valid_cfg();
        cfg.ssa_request_resend_interval = Duration::from_secs(3);
        cfg.max_opening_ssa_request_resends = 3;
        // Gaps 3, 6, 12: the last pair spans 18 s, longer than the 17 s lifetime. The window, 15 s, is inside it,
        // which is all that is required.
        cfg.max_ssa_delivery_time = Duration::from_secs(15);
        validate_pix_supervision(&cfg, &rcn).context("gaps longer than the lifetime are fine inside the window")?;
        Ok(())
    }

    /// The delivery window must be shorter than the registration's lifetime, whatever the re-send cap.
    #[test]
    fn validation_keeps_the_registration_alive_through_the_delivery_window() -> anyhow::Result<()> {
        use anyhow::Context;

        let mut cfg = valid_cfg();
        cfg.max_ssa_delivery_time = Duration::from_millis(2500);
        cfg.ssa_request_resend_interval = Duration::from_millis(500);
        cfg.commitment_recommit_interval = Duration::from_millis(500);
        let short = SsaReconstructorConfig {
            incomplete_commitment_lifetime: Duration::from_millis(1800),
            ..valid_rcn_cfg()
        };
        match validate_pix_supervision(&cfg, &short) {
            Err(TransportSessionError::InvalidConfig(message)) => assert!(
                message.contains("delivery window of"),
                "the window rule must be the one that fires, got {message}"
            ),
            other => anyhow::bail!("expected an invalid-config error, got {other:?}"),
        }

        let long_lived = SsaReconstructorConfig {
            incomplete_commitment_lifetime: Duration::from_secs(120),
            ..valid_rcn_cfg()
        };
        let mut batched = valid_cfg();
        batched.max_ssa_delivery_time = Duration::from_secs(20);
        batched.ssas_per_request = 6;
        match validate_pix_supervision(&batched, &long_lived) {
            Err(TransportSessionError::InvalidConfig(message)) => assert!(
                message.contains("delivery window of"),
                "6 x 20 s = 120 s is not shorter than 120 s, got {message}"
            ),
            other => anyhow::bail!("expected an invalid-config error, got {other:?}"),
        }
        batched.ssas_per_request = 5;
        validate_pix_supervision(&batched, &long_lived).context("5 x 20 s = 100 s fits inside 120 s")?;
        Ok(())
    }

    /// The re-send interval of an unanswered successor request has three ways to be dead config, and
    /// each is rejected by its own rule.
    ///
    /// Asserted on the messages for the reason the sibling above gives: a lone `is_err()` cannot see
    /// which guard fired, and the zero and the at-the-deadline values are the ones two guards could
    /// share between them.
    #[test]
    fn validation_rejects_a_resend_interval_that_cannot_work() -> anyhow::Result<()> {
        use anyhow::Context;

        let message_of = |cfg: &SupervisorConfig, rcn: &SsaReconstructorConfig| match validate_pix_supervision(cfg, rcn)
        {
            Err(TransportSessionError::InvalidConfig(message)) => message,
            other => panic!("expected an invalid-config error, got {other:?}"),
        };

        let mut zero = valid_cfg();
        zero.ssa_request_resend_interval = Duration::ZERO;
        assert!(
            message_of(&zero, &valid_rcn_cfg()).contains("ssa_request_resend_interval must be non-zero"),
            "a zero interval is refused rather than read as disabled"
        );

        let mut too_long = valid_cfg();
        too_long.ssa_request_resend_interval = too_long.max_ssa_delivery_time;
        assert!(
            message_of(&too_long, &valid_rcn_cfg()).contains("must be shorter than max_ssa_delivery_time"),
            "an interval at the delivery time finds the pushed deadline already gone at the next tick"
        );

        // Under the delivery deadline, so that is not the rule that fires — only the reconstructor's
        // pending-registration lifetime is left to refuse it. The bound is half of it: one missed
        // re-send must not be enough to let the registration lapse.
        let mut outlives_registration = valid_cfg();
        // Just under the lifetime below, which the delivery window must be.
        outlives_registration.max_ssa_delivery_time = Duration::from_secs(119);
        let short_lived = SsaReconstructorConfig {
            incomplete_commitment_lifetime: Duration::from_secs(120),
            ..valid_rcn_cfg()
        };
        // 120 s is not listed: with a delivery time under the lifetime, the delivery-time rule catches it first.
        for interval in [Duration::from_secs(61), Duration::from_secs(60)] {
            outlives_registration.ssa_request_resend_interval = interval;
            assert!(
                message_of(&outlives_registration, &short_lived)
                    .contains("must be shorter than half of incomplete_commitment_lifetime"),
                "{interval:?}: an interval at or above half the registration's lifetime lets one dropped re-send \
                 expire it"
            );
        }
        outlives_registration.ssa_request_resend_interval = Duration::from_millis(59_999);
        validate_pix_supervision(&outlives_registration, &short_lived)
            .context("an interval strictly inside all three limits must be valid")?;

        // The shipping default satisfies all three, which is what makes it safe to enforce them.
        validate_pix_supervision(&SupervisorConfig::default(), &SsaReconstructorConfig::default())
            .context("the shipped defaults must validate")?;
        Ok(())
    }

    /// Unlike its siblings, this one has to assert on the message.
    ///
    /// Zero is rejected twice over: by the non-zero check, and by
    /// `max_recovery_idle >= max_ack_await_time`, which `ZERO` also fails. `is_err()` cannot see
    /// which fired, so with it the test stays green after the branch it names is deleted. The other
    /// zero-value tests in this module target fields with no second guard and are sound as written.
    #[test]
    fn validation_rejects_zero_max_recovery_idle() {
        let mut cfg = valid_cfg();
        cfg.max_recovery_idle = Duration::ZERO;
        let msg = validate_pix_supervision(&cfg, &valid_rcn_cfg())
            .expect_err("a zero idle deadline must be rejected")
            .to_string();
        assert!(msg.contains("max_recovery_idle must be non-zero"), "{msg}");
    }

    /// Shadowed the same way: `ZERO` also fails `max_recovery_time > max_recovery_idle`.
    #[test]
    fn validation_rejects_zero_max_recovery_time() {
        let mut cfg = valid_cfg();
        cfg.max_recovery_time = Duration::ZERO;
        let msg = validate_pix_supervision(&cfg, &valid_rcn_cfg())
            .expect_err("a zero hard deadline must be rejected")
            .to_string();
        assert!(msg.contains("max_recovery_time must be non-zero"), "{msg}");
    }

    #[test]
    fn validation_rejects_zero_tombstone_retention_window() {
        let mut cfg = valid_cfg();
        cfg.tombstone_retention_window = Duration::ZERO;
        assert!(validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_err());
    }

    #[test]
    fn validation_rejects_zero_max_served_without_progress() {
        let mut cfg = valid_cfg();
        cfg.max_served_without_progress = 0;
        assert!(validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_err());
    }

    /// Both ends of the batch range, and the zero that the supervisor would otherwise clamp away.
    ///
    /// Zero is the one worth spelling out: the supervisor clamps `ssas_per_request` to at least one
    /// where it reads it, so a zero here does not fail loudly at runtime, it silently becomes a
    /// batch of one. This is the only place an operator is told the value was not honoured.
    #[test]
    fn validation_rejects_an_out_of_range_batch_size() {
        let rcn = valid_rcn_cfg();
        for batch in [0, crate::MAX_SSA_BATCH_SIZE + 1] {
            let mut cfg = valid_cfg();
            cfg.ssas_per_request = batch;
            assert!(
                validate_pix_supervision(&cfg, &rcn).is_err(),
                "ssas_per_request = {batch} is outside 1..={} and must be rejected",
                crate::MAX_SSA_BATCH_SIZE
            );
        }

        for batch in [1, crate::MAX_SSA_BATCH_SIZE] {
            let mut cfg = valid_cfg();
            cfg.ssas_per_request = batch;
            // Short enough that the widest batch's window still fits inside the registration's lifetime.
            cfg.max_ssa_delivery_time = Duration::from_secs(4);
            assert!(
                validate_pix_supervision(&cfg, &rcn).is_ok(),
                "ssas_per_request = {batch} is on the boundary and must be accepted"
            );
        }
    }

    /// Zero tolerated failures closes the Session on the first lost cycle.
    ///
    /// Reads as the consistent thing to allow next to the zero-value knobs that *are* legal, and is
    /// not: at the shipping batch of one it is indistinguishable from a limit of one, so it would
    /// pass unnoticed and then silently disable batching for anyone who raised `ssas_per_request`.
    #[test]
    fn validation_rejects_zero_max_failed_cycles() {
        let mut cfg = valid_cfg();
        cfg.max_failed_cycles = 0;
        assert!(validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_err());
    }

    #[test]
    fn validation_rejects_zero_max_shareless_surbs() {
        let mut cfg = valid_cfg();
        cfg.max_shareless_surbs = 0;
        assert!(validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_err());
    }

    /// The off-front fraction is a ratio, and a value outside `0.0..=1.0` is unreachable rather than
    /// strict — so a typo silently disables the check instead of tightening it.
    ///
    /// `NaN` is the case that needs the finiteness test in front of the range: every IEEE comparison
    /// against `NaN` is false, so a bare range test admits it, and an admitted `NaN` makes every
    /// later comparison against the fraction false too. That is the check disabled, not relaxed.
    #[test]
    fn validation_rejects_an_out_of_range_off_front_fraction() {
        let rcn = valid_rcn_cfg();
        for fraction in [-0.1, 1.1, f64::NAN, f64::INFINITY] {
            let mut cfg = valid_cfg();
            cfg.max_off_front_share_fraction = fraction;
            assert!(
                validate_pix_supervision(&cfg, &rcn).is_err(),
                "max_off_front_share_fraction = {fraction} must be rejected"
            );
        }

        for fraction in [0.0, 1.0] {
            let mut cfg = valid_cfg();
            cfg.max_off_front_share_fraction = fraction;
            assert!(
                validate_pix_supervision(&cfg, &rcn).is_ok(),
                "max_off_front_share_fraction = {fraction} is on the boundary and must be accepted"
            );
        }
    }

    /// A zero sample would judge the very first off-front share, which mixnet reordering alone
    /// produces on an entirely conforming Entry.
    #[test]
    fn validation_rejects_zero_min_share_order_sample() {
        let mut cfg = valid_cfg();
        cfg.min_share_order_sample = 0;
        assert!(validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_err());
    }

    /// Zero predeposit packets is strict prepay, and it has to stay a legal configuration.
    ///
    /// Worth an explicit test because the neighbouring zero-checks make rejecting this one look like
    /// the consistent thing to do, and it is not: an Exit that declines to serve anything before the
    /// deposit is expressing a policy, not misconfiguring itself. Nothing on the path to funding goes
    /// through the egress gate, so the Session still becomes fundable on a zero budget — see
    /// [`SupervisorConfig::max_predeposit_packets`]. Without this test, adding a
    /// `max_predeposit_packets == 0` rejection alongside the others would silently remove the option.
    #[test]
    fn validation_accepts_zero_predeposit_packets_for_strict_prepay() {
        let mut cfg = valid_cfg();
        cfg.max_predeposit_packets = 0;
        assert!(
            validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_ok(),
            "strict prepay (max_predeposit_packets = 0) must remain a supported configuration"
        );
    }

    #[test]
    fn validation_rejects_idle_shorter_than_ack_await() {
        let mut cfg = valid_cfg();
        cfg.max_recovery_idle = Duration::from_secs(5);
        let rcn = valid_rcn_cfg();
        // max_ack_await_time is 10 s, so 5 < 10 should fail.
        assert!(validate_pix_supervision(&cfg, &rcn).is_err());
    }

    /// The tombstone has to outlive the reconstructor's acknowledgement window, or a late ack arrives
    /// with its cycle record already gone.
    ///
    /// Non-zero but too short is the case that needs stating: `valid_cfg()`'s 30 s window never
    /// approaches `valid_rcn_cfg()`'s 10 s, and `validation_rejects_zero_tombstone_retention_window`
    /// reaches the zero check earlier in the validator rather than this rule. Without this test the
    /// branch could be deleted and the suite would stay green.
    #[test]
    fn validation_rejects_a_tombstone_shorter_than_the_ack_window() {
        let mut cfg = valid_cfg();
        let rcn = valid_rcn_cfg();
        // max_ack_await_time is 10 s.
        cfg.tombstone_retention_window = Duration::from_secs(9);
        assert!(validate_pix_supervision(&cfg, &rcn).is_err(), "9 < 10 must reject");
        cfg.tombstone_retention_window = Duration::from_secs(10);
        assert!(
            validate_pix_supervision(&cfg, &rcn).is_ok(),
            "equal is admissible — the rule is >=, unlike the verifier-lifetime rule above"
        );
    }

    /// The supervisor must give up on a stalled SSA before the reconstructor reclaims the state
    /// needed to finish it, or the session would sit waiting on shares that can never be applied.
    #[test]
    fn validation_rejects_idle_reaching_the_verifier_lifetime() {
        let mut cfg = valid_cfg();
        let rcn = valid_rcn_cfg();
        // unused_verifier_lifetime is 600 s.
        cfg.max_recovery_idle = Duration::from_secs(700);
        assert!(validate_pix_supervision(&cfg, &rcn).is_err(), "700 > 600 must reject");
        cfg.max_recovery_idle = Duration::from_secs(600);
        assert!(
            validate_pix_supervision(&cfg, &rcn).is_err(),
            "equal must reject too — the supervisor has to act first, not at the same instant"
        );
        // The silence bound has to fit between the idle bound and the lifetime as well.
        cfg.max_recovery_idle = Duration::from_secs(598);
        cfg.max_recovery_silence = Duration::from_secs(599);
        assert!(validate_pix_supervision(&cfg, &rcn).is_ok(), "598 < 600 must accept");
    }

    /// The silence bound has to sit above the idle rule, below the reconstructor's reclaim, and, with fill
    /// on, above the heartbeat whose shares refresh it.
    #[test]
    fn validation_rejects_a_silence_bound_outside_its_window() {
        let message_of = |cfg: &SupervisorConfig| match validate_pix_supervision(cfg, &valid_rcn_cfg()) {
            Err(TransportSessionError::InvalidConfig(message)) => message,
            other => panic!("expected an invalid-config error, got {other:?}"),
        };

        let mut cfg = valid_cfg();
        cfg.max_recovery_silence = cfg.max_recovery_idle;
        assert!(message_of(&cfg).contains("max_recovery_silence"), "at the idle bound");
        cfg.max_recovery_silence = cfg.max_recovery_idle - Duration::from_secs(1);
        assert!(
            message_of(&cfg).contains("max_recovery_silence"),
            "below the idle bound"
        );

        let mut cfg = valid_cfg();
        cfg.max_recovery_silence = valid_rcn_cfg().unused_verifier_lifetime;
        assert!(
            message_of(&cfg).contains("max_recovery_silence must be < unused_verifier_lifetime"),
            "at the reconstructor lifetime"
        );

        let mut cfg = valid_cfg();
        cfg.fill.heartbeat = Duration::from_secs(120);
        cfg.max_recovery_silence = Duration::from_secs(120);
        assert!(
            message_of(&cfg).contains("fill.heartbeat"),
            "at the heartbeat with fill on"
        );
        cfg.fill.enabled = false;
        assert!(
            validate_pix_supervision(&cfg, &valid_rcn_cfg()).is_ok(),
            "the heartbeat does not bind with fill off"
        );
    }

    /// Durations are used as `Instant` offsets, so an absurd one would be silently lost to
    /// `checked_add` returning `None` rather than producing a deadline. The cap is what makes that
    /// unreachable, so it has to reject rather than saturate.
    #[test]
    fn validation_rejects_durations_beyond_the_deadline_cap() {
        let rcn = valid_rcn_cfg();
        for mutate in [
            (|c: &mut SupervisorConfig| c.max_ssa_delivery_time = Duration::MAX) as fn(&mut SupervisorConfig),
            |c: &mut SupervisorConfig| c.max_deposit_wait = Duration::MAX,
            |c: &mut SupervisorConfig| c.max_recovery_time = Duration::MAX,
            |c: &mut SupervisorConfig| c.tombstone_retention_window = Duration::MAX,
        ] {
            let mut cfg = valid_cfg();
            mutate(&mut cfg);
            assert!(
                validate_pix_supervision(&cfg, &rcn).is_err(),
                "a duration of Duration::MAX must be rejected, not saturated"
            );
        }
    }

    /// The cap diagnostic must claim batch scaling only for the durations that are scaled.
    ///
    /// Only `max_ssa_delivery_time` and `max_deposit_wait` pass through `scaled_deadline`. Reporting
    /// "as armed for a batch of N" against the other three invites the operator to divide by N and
    /// conclude they configured a value they never set — at `ssas_per_request = 3`, an over-cap
    /// `max_recovery_time` would be read as a third of what it is. `is_err()` cannot see the
    /// difference, which is why the message itself is asserted here.
    #[test]
    fn the_deadline_cap_claims_batch_scaling_only_where_it_scales() {
        const BATCH: usize = 3;
        let rcn = valid_rcn_cfg();

        let mut cfg = valid_cfg();
        cfg.ssas_per_request = BATCH;
        cfg.max_recovery_time = Duration::MAX;
        let msg = validate_pix_supervision(&cfg, &rcn)
            .expect_err("Duration::MAX must be rejected")
            .to_string();
        assert!(
            msg.contains("max_recovery_time"),
            "the unscaled duration must be named: {msg}"
        );
        assert!(
            !msg.contains("as armed for a batch"),
            "max_recovery_time is not batch-scaled, so the message must not say it is: {msg}"
        );

        // The scaled side of the same loop, so the claim is shown to be carried where it is true
        // rather than merely dropped everywhere.
        let mut cfg = valid_cfg();
        cfg.ssas_per_request = BATCH;
        cfg.max_ssa_delivery_time = Duration::MAX;
        let msg = validate_pix_supervision(&cfg, &rcn)
            .expect_err("Duration::MAX must be rejected")
            .to_string();
        assert!(
            msg.contains("max_ssa_delivery_time") && msg.contains("as armed for a batch of 3"),
            "a batch-scaled duration must report the scaling: {msg}"
        );
    }

    /// An Exit below the protocol floor has every successor request refused by a conforming Entry
    /// until emission reaches the floor, so the mismatch has to be caught locally.
    ///
    /// The Entry's gate is computed at [`hopr_protocol_pix::MIN_EARLY_RECOVERY_THRESHOLD`] because
    /// this value never goes on the wire — see the constant. That makes a lower local setting a
    /// silent, remote cost: the request goes out early, the Entry drops it, and nothing acknowledges
    /// the refusal. The supervisor re-sends it while the predecessor is served, so the Session is no
    /// longer lost by it, but it pays a SURB per re-send for as long as it asks too early. This is the
    /// only place an operator can be told, so both individually valid halves have to be compared here.
    #[test]
    fn validation_rejects_an_early_recovery_threshold_below_the_protocol_floor() {
        let cfg = valid_cfg();
        let floor = hopr_protocol_pix::MIN_EARLY_RECOVERY_THRESHOLD;

        let below = SsaReconstructorConfig {
            early_recovery_threshold: floor - 0.05,
            ..valid_rcn_cfg()
        };
        assert!(
            validate_pix_supervision(&cfg, &below).is_err(),
            "an Exit asking earlier than any Entry admits must not start"
        );

        for accepted in [floor, 1.0] {
            let rcn = SsaReconstructorConfig {
                early_recovery_threshold: accepted,
                ..valid_rcn_cfg()
            };
            assert!(
                validate_pix_supervision(&cfg, &rcn).is_ok(),
                "{accepted} is at or above the floor and must be accepted"
            );
        }

        assert!(
            SsaReconstructorConfig::default().early_recovery_threshold >= floor,
            "the shipped default must itself be admissible"
        );
    }

    /// `NaN` is unordered, so a bare `< floor` check does not reject it. The reconstructor's
    /// derived range validator has the same problem: both `NaN < 0.0` and `NaN > 1.0` are false.
    /// Once admitted, casting `ceil(NaN)` to `usize` produces zero and the early notification fires
    /// on the first recovered polynomial, well before the Entry's successor gate opens.
    #[test]
    fn validation_rejects_a_non_finite_early_recovery_threshold() {
        let cfg = valid_cfg();
        let rcn = SsaReconstructorConfig {
            early_recovery_threshold: f64::NAN,
            ..valid_rcn_cfg()
        };

        assert!(
            validate_pix_supervision(&cfg, &rcn).is_err(),
            "a non-finite threshold must not bypass the protocol floor"
        );
    }

    /// The hard recovery deadline is a backstop, so it has to sit outside the rule that should bind.
    ///
    /// `max_recovery_idle` is service-gated and `max_recovery_time` is not, so inverting them does not
    /// merely reorder two timeouts: the ungated deadline fires on every cycle and the gated one — the
    /// only rule that distinguishes a quiet Session from a cheating one — is never consulted. Both
    /// values are individually legal at every boundary tested elsewhere in this module, so nothing
    /// short of comparing them catches it.
    #[test]
    fn validation_rejects_a_recovery_deadline_that_pre_empts_the_idle_rule() {
        let mut cfg = valid_cfg();
        let rcn = valid_rcn_cfg();
        let idle = cfg.max_recovery_idle;

        cfg.max_recovery_time = idle;
        assert!(
            validate_pix_supervision(&cfg, &rcn).is_err(),
            "equal must reject: a backstop that expires with the rule it backs up has replaced it"
        );

        cfg.max_recovery_time = idle - Duration::from_secs(1);
        assert!(validate_pix_supervision(&cfg, &rcn).is_err(), "below must reject");

        cfg.max_recovery_time = idle + Duration::from_secs(1);
        assert!(
            validate_pix_supervision(&cfg, &rcn).is_ok(),
            "strictly above is the whole requirement; how far above is an operator's call"
        );

        let shipped = SupervisorConfig::default();
        assert!(
            shipped.max_recovery_time > shipped.max_recovery_idle,
            "the shipped defaults must themselves satisfy the rule"
        );
    }

    /// `max_recovery_idle` is bounded from both directions, so its cap check must be reachable
    /// without first tripping the verifier-lifetime rule above.
    ///
    /// The recovery-clock pairing rule is checked after the duration cap for this reason: an idle
    /// deadline above the cap admits no legal `max_recovery_time` greater than it, so running the
    /// pairing first would make this branch unreachable.
    #[test]
    fn validation_rejects_an_over_cap_idle_against_a_long_verifier_lifetime() {
        let mut cfg = valid_cfg();
        cfg.max_recovery_idle = Duration::from_secs(86_401);
        let rcn = SsaReconstructorConfig {
            unused_verifier_lifetime: Duration::from_secs(200_000),
            ..valid_rcn_cfg()
        };
        assert!(validate_pix_supervision(&cfg, &rcn).is_err());
    }

    /// The `Display` value of every close reason is a metric label, so it is API.
    ///
    /// `crate::telemetry::pix::record_pix_closure` derives the `reason` label of
    /// `hopr_pix_closures_total` from `to_string()`. A variant rename, or a `strum`
    /// attribute added to one, silently renames a metric series and breaks whatever dashboards and
    /// alerts were built on the old name.
    ///
    /// The `Display` string is snapshotted rather than the `Debug` form used by the sibling guard in
    /// [`crate::types`], because `Display` is what actually reaches the label: `#[strum(serialize =
    /// "…")]` makes the two diverge, and only one of them is observable to an operator.
    ///
    /// The array is hand-maintained, so the wildcard-free match below is what keeps it honest — a new
    /// variant fails to compile *here*, next to the array it has to be added to, rather than
    /// quietly falling outside a snapshot that still reads as a guarantee.
    #[test]
    fn pix_close_reason_display_values_are_stable() {
        let reasons = [
            SessionPixCloseReason::CommitmentTimeout,
            SessionPixCloseReason::DepositTimeout,
            SessionPixCloseReason::DepositObserverClosed,
            SessionPixCloseReason::RecoveryIdle,
            SessionPixCloseReason::RecoverySilence,
            SessionPixCloseReason::SharelessSurbs,
            SessionPixCloseReason::RecoveryDeadline,
            SessionPixCloseReason::UnverifiableShares,
            SessionPixCloseReason::BatchServedOutOfOrder,
            SessionPixCloseReason::CounterRegression,
            SessionPixCloseReason::InvalidTransition,
            SessionPixCloseReason::NoSsaRemaining,
            SessionPixCloseReason::SupervisorUnavailable,
            SessionPixCloseReason::SessionClosed,
            SessionPixCloseReason::Drained,
        ];

        for reason in reasons {
            match reason {
                SessionPixCloseReason::CommitmentTimeout
                | SessionPixCloseReason::DepositTimeout
                | SessionPixCloseReason::DepositObserverClosed
                | SessionPixCloseReason::RecoveryIdle
                | SessionPixCloseReason::RecoverySilence
                | SessionPixCloseReason::SharelessSurbs
                | SessionPixCloseReason::RecoveryDeadline
                | SessionPixCloseReason::UnverifiableShares
                | SessionPixCloseReason::BatchServedOutOfOrder
                | SessionPixCloseReason::CounterRegression
                | SessionPixCloseReason::InvalidTransition
                | SessionPixCloseReason::NoSsaRemaining
                | SessionPixCloseReason::SupervisorUnavailable
                | SessionPixCloseReason::SessionClosed
                | SessionPixCloseReason::Drained => {}
            }
        }

        let labels = reasons.map(|reason| reason.to_string());
        insta::assert_debug_snapshot!(labels);
    }

    /// One unverifiable-share report must close the Session, and no configuration may change that.
    ///
    /// Pinned end-to-end through the public [`SupervisorConfig`] rather than the state machine's own
    /// internals, because that is the surface a tolerance would come back on. The two limits this
    /// replaces were shipped at zero and read `total > limit`, so re-introducing either — or any other
    /// knob that makes the close conditional — fails here rather than silently restoring tolerance for
    /// a failure that has already doomed the cycle.
    #[test]
    fn one_unverifiable_share_report_closes_the_session() -> anyhow::Result<()> {
        use hopr_api::types::crypto_random::Randomizable;

        use crate::supervision::supervisor::SessionPixSupervisor;

        let pseudonym = HoprPseudonym::random();
        let ssa_id = SsaId::new(pseudonym, hopr_protocol_pix::SsaIndex::MIN);
        let dims = PixParams::try_new(10, 5, 7, crate::types::LOCAL_PIX_SUITE)?;
        let now = std::time::Instant::now();

        let (mut supervisor, _) = SessionPixSupervisor::new(SupervisorConfig::default(), dims, pseudonym, now);
        supervisor.handle_event(&SessionPixEvent::SsaRequestSent(ssa_id), now, 0);

        let actions = supervisor.handle_event(
            &SessionPixEvent::UnverifiableShares {
                ssa_id,
                observed_total: 1,
                peer: crate::supervision::test_peer(),
            },
            now,
            0,
        );

        assert!(
            actions
                .iter()
                .any(|a| matches!(a, SessionPixAction::Close(SessionPixCloseReason::UnverifiableShares))),
            "one unverifiable share must close the session under the default config, got {actions:?}"
        );

        // And under a config whose every other tolerance is at its most permissive, so the close
        // cannot be attributed to something else being strict.
        let permissive = SupervisorConfig {
            max_failed_cycles: usize::MAX,
            max_off_front_share_fraction: 1.0,
            min_share_order_sample: u64::MAX,
            max_predeposit_packets: u64::MAX,
            max_served_without_progress: u64::MAX,
            ..SupervisorConfig::default()
        };
        let (mut supervisor, _) = SessionPixSupervisor::new(permissive, dims, pseudonym, now);
        supervisor.handle_event(&SessionPixEvent::SsaRequestSent(ssa_id), now, 0);

        let actions = supervisor.handle_event(
            &SessionPixEvent::UnverifiableShares {
                ssa_id,
                observed_total: 1,
                peer: crate::supervision::test_peer(),
            },
            now,
            0,
        );

        assert!(
            actions
                .iter()
                .any(|a| matches!(a, SessionPixAction::Close(SessionPixCloseReason::UnverifiableShares))),
            "no configuration may tolerate an unverifiable share, got {actions:?}"
        );

        Ok(())
    }

    // ---------------------------------------------------------------
    // PIX fill configuration
    // ---------------------------------------------------------------

    /// The shipped fill defaults must validate against the shipped reconstructor.
    ///
    /// Fill is on by default, so a default configuration that could not pass its own validator would
    /// not be a misconfiguration an operator had chosen — it would be a node that refuses to start.
    #[test]
    fn validation_accepts_the_shipped_fill_defaults() {
        let cfg = SupervisorConfig::default();
        assert!(cfg.fill.enabled, "fill ships on");
        validate_pix_supervision(&cfg, &SsaReconstructorConfig::default()).expect("the shipped defaults must validate");
    }

    /// Zero is not "fill as slowly as possible", and neither is anything the rate controller cannot
    /// express.
    ///
    /// A zero cap is a filler that is on but sends nothing, which is the one broken state an operator
    /// cannot read off the metrics: the rate gauge sits at the heartbeat and the cycles strand anyway.
    /// Above `MAX_FILL_RATE` the controller's `MIN_DELAY` silently clamps instead, and a silent clamp
    /// on the only bound on this node's self-generated egress is worse than a refusal.
    #[test]
    fn validation_rejects_a_fill_rate_ceiling_outside_what_the_controller_can_express() {
        for max_rate in [0, MAX_FILL_RATE + 1] {
            let cfg = SupervisorConfig {
                fill: PixFillConfig {
                    max_rate,
                    ..PixFillConfig::default()
                },
                ..valid_cfg()
            };
            let msg = validate_pix_supervision(&cfg, &valid_rcn_cfg())
                .expect_err("a ceiling outside the representable range must be rejected")
                .to_string();
            assert!(msg.contains("fill.max_rate"), "{msg}");
        }

        for max_rate in [1, MAX_FILL_RATE] {
            let cfg = SupervisorConfig {
                fill: PixFillConfig {
                    max_rate,
                    ..PixFillConfig::default()
                },
                ..valid_cfg()
            };
            validate_pix_supervision(&cfg, &valid_rcn_cfg())
                .unwrap_or_else(|error| panic!("{max_rate} is inside the range and must be accepted: {error}"));
        }
    }

    /// A `NaN` fraction is not inert, which is why finiteness is tested before the range.
    ///
    /// Every IEEE comparison against `NaN` is false, so a one-sided range check *admits* it. It then
    /// propagates: a `NaN` aim point makes the required rate `NaN`, and a `NaN` rate compares false
    /// against every hysteresis threshold — so the planner would hold whatever it last emitted for the
    /// life of the Session, which for a Session that never emitted anything is silence.
    #[test]
    fn validation_rejects_non_finite_fill_fractions() {
        for (name, fill) in [
            (
                "fill.finish_fraction",
                PixFillConfig {
                    finish_fraction: f64::NAN,
                    ..PixFillConfig::default()
                },
            ),
            (
                "fill.loss_margin",
                PixFillConfig {
                    loss_margin: f64::NAN,
                    ..PixFillConfig::default()
                },
            ),
        ] {
            let cfg = SupervisorConfig { fill, ..valid_cfg() };
            let msg = validate_pix_supervision(&cfg, &valid_rcn_cfg())
                .expect_err("a NaN fraction must be rejected")
                .to_string();
            assert!(msg.contains(name), "{msg}");
        }
    }

    /// The two fractions have deliberately different open ends, and both must be enforced.
    ///
    /// A `finish_fraction` of zero puts the aim point at the instant the cycle's clock started, so the
    /// planner demands a whole cycle's emission inside one sampling interval and pins itself to
    /// `max_rate` forever. A `loss_margin` of one doubles every cycle's emission budget, which is not
    /// loss tolerance but a second cycle's worth of traffic.
    #[test]
    fn validation_rejects_fill_fractions_outside_their_ranges() {
        let zero_finish = SupervisorConfig {
            fill: PixFillConfig {
                finish_fraction: 0.0,
                ..PixFillConfig::default()
            },
            ..valid_cfg()
        };
        assert!(validate_pix_supervision(&zero_finish, &valid_rcn_cfg()).is_err());

        let whole_finish = SupervisorConfig {
            fill: PixFillConfig {
                finish_fraction: 1.0,
                ..PixFillConfig::default()
            },
            ..valid_cfg()
        };
        validate_pix_supervision(&whole_finish, &valid_rcn_cfg())
            .expect("aiming exactly at the hard deadline is tight but legal");

        let whole_margin = SupervisorConfig {
            fill: PixFillConfig {
                loss_margin: 1.0,
                ..PixFillConfig::default()
            },
            ..valid_cfg()
        };
        assert!(validate_pix_supervision(&whole_margin, &valid_rcn_cfg()).is_err());

        // And the open end that is *included*: zero means "assume a lossless return path", which is
        // wrong but bounded — the per-second re-plan catches up. Asserted because the two fractions
        // have deliberately opposite open ends, and a range copied from one to the other would pass
        // every rejection above while quietly refusing a legal configuration.
        let no_margin = SupervisorConfig {
            fill: PixFillConfig {
                loss_margin: 0.0,
                ..PixFillConfig::default()
            },
            ..valid_cfg()
        };
        validate_pix_supervision(&no_margin, &valid_rcn_cfg())
            .expect("a zero loss margin is a lossless-path assumption, not an invalid one");
    }

    /// A zero heartbeat and a zero SURB reserve are both rejected, and neither for style.
    ///
    /// A zero period divides by zero in `FillRate::as_packets_per_sec` and trips an assertion inside
    /// `RateController::set_rate_per_unit`. A zero reserve lets fill spend the Session's last SURB,
    /// and a return packet that finds no SURB holds every packet this node originates for the
    /// resolver's whole `surb_resolution_wait` — so the filler would stall the Session it is filling
    /// for.
    #[test]
    fn validation_rejects_a_zero_heartbeat_or_surb_reserve() {
        let no_heartbeat = SupervisorConfig {
            fill: PixFillConfig {
                heartbeat: Duration::ZERO,
                ..PixFillConfig::default()
            },
            ..valid_cfg()
        };
        let msg = validate_pix_supervision(&no_heartbeat, &valid_rcn_cfg())
            .expect_err("a zero heartbeat must be rejected")
            .to_string();
        assert!(msg.contains("fill.heartbeat must be non-zero"), "{msg}");

        let no_reserve = SupervisorConfig {
            fill: PixFillConfig {
                min_surb_reserve: 0,
                ..PixFillConfig::default()
            },
            ..valid_cfg()
        };
        let msg = validate_pix_supervision(&no_reserve, &valid_rcn_cfg())
            .expect_err("a zero SURB reserve must be rejected")
            .to_string();
        assert!(msg.contains("fill.min_surb_reserve must be non-zero"), "{msg}");
    }

    /// The heartbeat is armed like every other deadline, so it takes the same 24-hour cap.
    #[test]
    fn validation_rejects_a_heartbeat_over_the_duration_cap() {
        let cfg = SupervisorConfig {
            fill: PixFillConfig {
                heartbeat: MAX_SUPERVISOR_DURATION + Duration::from_secs(1),
                ..PixFillConfig::default()
            },
            ..valid_cfg()
        };
        let msg = validate_pix_supervision(&cfg, &valid_rcn_cfg())
            .expect_err("a heartbeat above the cap must be rejected")
            .to_string();
        assert!(msg.contains("fill.heartbeat"), "{msg}");
    }
}
