use vsss_rs::{
    ReadableShareSet, Share, ShareElement,
    elliptic_curve::group::{Group, GroupEncoding},
};

use crate::{
    CONSTANT_TERM_COEFFICIENT, CoefficientIndex, CompletedShare, PartialSsaShare, PixGroup, PixGroupRepr, PixParams,
    PixScalar, PixSpec, PolynomialIndex, SsaCommitmentProof, SsaIndex, SsaPartCommitment, SsaPolynomialId,
    SsaRecoveryProgress, errors, into_completed_share, types::SsaId,
};

/// Relaxed ordering suffices for every progress counter in [`SsaCycle`].
///
/// The counters are pure telemetry: they are never read to decide whether a share may be applied,
/// and the [supervisor](SsaRecoveryProgress) that consumes them keeps its own monotonic maximum and
/// treats a stale snapshot as benign. So no counter needs to be ordered against the reconstruction
/// state it describes, and a snapshot taken while a concurrent batch is mid-flight is allowed to
/// straddle it.
const PROGRESS_ORDERING: std::sync::atomic::Ordering = std::sync::atomic::Ordering::Relaxed;

/// Progress counters whose lifetime can outlast the reconstruction buffers that produced them.
///
/// Full recovery releases the accumulator and every polynomial builder immediately, but shares are
/// bound into SURBs before that point and can still be waiting in the Exit's FIFO buffer. Keeping
/// only these counters lets those already-paid shares report liveness without retaining any secret
/// reconstruction material.
struct RecoveryCounters {
    useful_shares: std::sync::atomic::AtomicU64,
    shares_seen: std::sync::atomic::AtomicU64,
    recovered_polynomials: std::sync::atomic::AtomicU32,
    invalid_shares: std::sync::atomic::AtomicU64,
    target_useful_shares: u64,
}

impl RecoveryCounters {
    fn new(target_useful_shares: u64) -> Self {
        Self {
            useful_shares: Default::default(),
            shares_seen: Default::default(),
            recovered_polynomials: Default::default(),
            invalid_shares: Default::default(),
            target_useful_shares,
        }
    }

    fn record_useful_share(&self) {
        self.shares_seen.fetch_add(1, PROGRESS_ORDERING);
        self.useful_shares.fetch_add(1, PROGRESS_ORDERING);
    }

    fn record_surplus_share(&self) {
        self.shares_seen.fetch_add(1, PROGRESS_ORDERING);
    }

    fn record_completed_part(&self) {
        self.recovered_polynomials.fetch_add(1, PROGRESS_ORDERING);
    }

    fn record_invalid_share(&self) -> u64 {
        self.invalid_shares.fetch_add(1, PROGRESS_ORDERING) + 1
    }

    fn snapshot<P>(&self, ssa_id: SsaId<P>) -> SsaRecoveryProgress<P> {
        let useful_shares = self.useful_shares.load(PROGRESS_ORDERING);
        SsaRecoveryProgress {
            ssa_id,
            useful_shares,
            shares_seen: self.shares_seen.load(PROGRESS_ORDERING).max(useful_shares),
            target_useful_shares: self.target_useful_shares,
            recovered_polynomials: self.recovered_polynomials.load(PROGRESS_ORDERING).min(u16::MAX as u32) as u16,
        }
    }
}

/// Per-polynomial post-reconstruction allowance shared by a live cycle and its compact recovered
/// tail.
///
/// The shared atomics close the retirement race: an acknowledgement that acquired the live cycle
/// just before recovery and one that acquired the recovered tail just after it contend for the same
/// slot. Snapshotting ordinary integers at retirement would let that race credit one surplus share
/// twice.
#[derive(Clone)]
struct SurplusBudget {
    seen: std::sync::Arc<[std::sync::atomic::AtomicUsize]>,
    max_per_polynomial: usize,
}

impl SurplusBudget {
    fn new(num_polys: usize, max_per_polynomial: usize) -> Self {
        let seen = (0..num_polys)
            .map(|_| std::sync::atomic::AtomicUsize::new(0))
            .collect::<Vec<_>>();
        Self {
            seen: seen.into(),
            max_per_polynomial,
        }
    }

    fn try_credit(&self, poly_index: PolynomialIndex) -> Option<bool> {
        let seen = self.seen.get(poly_index as usize)?;
        Some(
            seen.fetch_update(PROGRESS_ORDERING, PROGRESS_ORDERING, |current| {
                (current < self.max_per_polynomial).then_some(current + 1)
            })
            .is_ok(),
        )
    }
}

/// Result of validating a share against a recovered cycle's compact tail.
pub(crate) enum RecoveredTailCredit<P> {
    /// A structurally valid share consumed one negotiated per-polynomial surplus slot.
    Credited(SsaRecoveryProgress<P>),
    /// The polynomial has already consumed every surplus slot the Entry paid for.
    OverBudget,
    /// A structurally invalid share, or one naming a polynomial outside the recovered cycle, with
    /// the cycle's aggregate fault total.
    InvalidShare(u64),
}

/// Minimal state retained after cryptographic recovery so buffered, already-paid SURBs can finish
/// draining.
///
/// There is no polynomial, commitment, share set, or recovered secret here. The only mutable state
/// is an absolute progress counter and one bounded counter per polynomial. The latter is
/// security-critical: a cycle-wide allowance would let an Entry replay one completed polynomial and
/// spend the surplus budget belonging to every other polynomial.
///
/// The polynomial commitment is deliberately not retained, so this path cannot prove that a new
/// evaluation belongs to the recovered polynomial. It therefore grants **liveness only**, never
/// useful/payment progress, and only from the per-polynomial allowance already included in the
/// cycle's paid quota. The supervisor independently caps the aggregate at the negotiated full-cycle
/// volume. Those bounds, rather than an authentication claim this compact state cannot make, are
/// what prevent an Entry-selected non-zero evaluation from buying unbounded service.
#[derive(Clone)]
pub(crate) struct RecoveredSsaTail {
    ssa_index: SsaIndex,
    num_polys: usize,
    counters: std::sync::Arc<RecoveryCounters>,
    surplus_budget: SurplusBudget,
}

impl RecoveredSsaTail {
    pub(crate) fn ssa_index(&self) -> SsaIndex {
        self.ssa_index
    }

    pub(crate) fn credit_share<S: PixSpec>(
        &self,
        ssa_id: SsaId<S::Pseudonym>,
        poly_index: PolynomialIndex,
        msg: PixScalar<S>,
        share: &PartialSsaShare<S>,
    ) -> errors::Result<RecoveredTailCredit<S::Pseudonym>, S::Pseudonym> {
        if poly_index as usize >= self.num_polys {
            return Ok(RecoveredTailCredit::InvalidShare(self.counters.record_invalid_share()));
        }

        // Validate before touching the budget. A malformed share must neither become liveness nor
        // burn a slot that a later conforming buffered SURB is entitled to use.
        match checked_completed_share(msg, share) {
            Ok(_) => {}
            Err(errors::PixError::VsssError(vsss_rs::Error::InvalidShare)) => {
                return Ok(RecoveredTailCredit::InvalidShare(self.counters.record_invalid_share()));
            }
            Err(error) => return Err(error),
        }

        match self.surplus_budget.try_credit(poly_index) {
            Some(true) => {
                self.counters.record_surplus_share();
                Ok(RecoveredTailCredit::Credited(self.counters.snapshot(ssa_id)))
            }
            Some(false) => Ok(RecoveredTailCredit::OverBudget),
            None => Ok(RecoveredTailCredit::InvalidShare(self.counters.record_invalid_share())),
        }
    }
}

/// All post-commitment state of one SSA cycle, held as a single unit.
///
/// ## Why one entry per cycle rather than one per polynomial
///
/// The accumulator and every part builder are produced by the same call — see
/// [`CommitmentProgress`] — needed by the same code path, and dead at the same moment. Splitting
/// them across caches previously required holding three lifetimes in lockstep by hand, and getting
/// that wrong was **H8**: the part builders were keyed per polynomial with an idle timer, so the
/// clock measured "time since a share for *this* polynomial arrived". Commitments land in a cycle's
/// opening moments while shares arrive polynomial-major across all of it, so any polynomial late in
/// the emission order had its builder reclaimed before its first share — unrecoverably, since the
/// commitment cannot be retransmitted.
///
/// Keyed by [`SsaId`], the whole cycle is one entry and stays live until explicit retirement
/// (`remove_cycle` on recovery or terminal failure, `retire_ssa` on Session teardown). It is never
/// reclaimed on an idle timer, so a committed successor waiting behind its predecessor keeps its
/// state and Exit secret until its shares arrive.
///
/// ## Locking
///
/// One mutex **per part**, plus one for the accumulator — never one around the whole cycle. A
/// single cycle-wide lock would serialise every share of a Session behind one mutex. Callers take
/// the part lock and the accumulator lock in that order, and never hold both.
pub struct SsaCycle<S: PixSpec> {
    id: SsaId<S::Pseudonym>,
    builder: parking_lot::Mutex<SsaBuilder<S>>,
    /// Part builders indexed by [`PolynomialIndex`]; length is always `num_polys`.
    parts: Box<[parking_lot::Mutex<SsaPartBuilder<S>>]>,
    /// Shared payment, liveness, completed-part, and fault counters. They remain reachable from
    /// [`RecoveredSsaTail`] after the heavyweight cycle is released.
    counters: std::sync::Arc<RecoveryCounters>,
    /// Per-polynomial surplus accounting shared with the compact post-recovery tail.
    surplus_budget: SurplusBudget,
}

impl<S: PixSpec> SsaCycle<S> {
    /// Assembles a cycle from the accumulator and the full set of part builders.
    ///
    /// `parts` arrives in arbitrary order — it is drained from a `HashMap` — so each builder is
    /// placed by its own polynomial index rather than by iteration order. A missing or duplicated
    /// index is rejected here, which is what makes [`part`](Self::part) safe to index by an
    /// untrusted value later. Each builder is also checked to belong to `id`, so a part cannot be
    /// filed under a cycle it does not describe.
    pub fn new(
        id: SsaId<S::Pseudonym>,
        builder: SsaBuilder<S>,
        parts: Vec<SsaPartBuilder<S>>,
    ) -> errors::Result<Self, S::Pseudonym> {
        let num_polys = builder.num_polys();
        let mut slots: Vec<Option<SsaPartBuilder<S>>> = (0..num_polys).map(|_| None).collect();

        for part in parts {
            let spi = part.spi();
            if spi.as_ref() != &id {
                return Err(errors::PixError::InvalidInput);
            }
            let slot = slots
                .get_mut(spi.poly_index() as usize)
                .ok_or(errors::PixError::InvalidInput)?;
            if slot.replace(part).is_some() {
                return Err(errors::PixError::DuplicateCommitment);
            }
        }

        let parts = slots
            .into_iter()
            .map(|slot| slot.ok_or(errors::PixError::InvalidInput))
            .collect::<errors::Result<Vec<_>, S::Pseudonym>>()?;

        // Taken from the negotiated `PixParams` by way of the builder, not recomputed here. This
        // number reaches `SsaRecoveryProgress::target_useful_shares`, which a consumer compares
        // against its own expectation to detect a protocol violation — so a second derivation of it
        // is a second thing that can disagree, and the disagreement would read as the violation.
        let target_useful_shares = builder.target_useful_shares();

        // A cycle with no polynomials can never recover, so it is refused here rather than built and
        // left to fail later. `PixParams::try_new` rejects `polys_per_ssa == 0`, which is what makes
        // this unreachable through the commitment path — but both this constructor and
        // `SsaBuilder::new` are public, so the guard is what makes that a property of this type
        // rather than of its current callers.
        //
        // A guard and not a `?` inside the assertion below: `debug_assert_eq!` compiles to nothing
        // when `debug_assertions` is off, so anything fallible inside it is control flow present in
        // one profile and absent in the other. This runs in both.
        let Some(first_part) = parts.first() else {
            return Err(errors::PixError::InvalidInput);
        };

        let max_credited_surplus = first_part.max_credited_surplus();
        if parts
            .iter()
            .any(|part| part.max_credited_surplus() != max_credited_surplus)
        {
            return Err(errors::PixError::InvalidInput);
        }

        // The old derivation, kept as a cross-check rather than deleted: every part builder was
        // handed the same `SsaCommitmentBuilder::poly_threshold`, so any of them reports the
        // negotiated threshold, and the product must match what the params said. Debug-only because
        // this is an internal consistency claim about two paths out of one `PixParams`, not
        // untrusted input — a release build has nothing to gain by re-checking it, and a test build
        // fails loudly if the two ever part company.
        debug_assert_eq!(
            target_useful_shares,
            num_polys as u64 * first_part.min_shares() as u64,
            "the params-derived recovery target disagrees with the part builders' own threshold"
        );

        Ok(Self {
            id,
            builder: parking_lot::Mutex::new(builder),
            parts: parts.into_iter().map(parking_lot::Mutex::new).collect(),
            counters: std::sync::Arc::new(RecoveryCounters::new(target_useful_shares)),
            surplus_budget: SurplusBudget::new(num_polys, max_credited_surplus),
        })
    }

    /// Number of polynomials this cycle is composed of.
    pub fn num_polys(&self) -> usize {
        self.parts.len()
    }

    /// Records a share that advanced reconstruction — both a useful share and a share seen.
    ///
    /// `shares_seen` first, so that in program order the counters never pass through a state where
    /// `useful_shares` leads. [`SsaRecoveryProgress::shares_seen`] promises to be at least
    /// `useful_shares`, and a consumer computing the surplus as the difference would otherwise
    /// underflow a `u64` on the intermediate state. The two are separate `Relaxed` atomics, so this
    /// alone does not settle what another thread observes — [`progress`](Self::progress) clamps for
    /// that — but it removes the window rather than only papering over it.
    pub fn record_useful_share(&self) {
        self.counters.record_useful_share();
    }

    /// Records a share that arrived for an already-reconstructed polynomial.
    ///
    /// Liveness only: the surplus a conforming Entry emits advances nothing, but it is still evidence
    /// that the Entry is serving this cycle, which is what the Exit's egress gate and recovery-idle
    /// deadline are asking about.
    pub fn record_surplus_share(&self) {
        self.counters.record_surplus_share();
    }

    /// Records a polynomial part that reconstructed and opened its commitment.
    pub fn record_completed_part(&self) {
        self.counters.record_completed_part();
    }

    /// Records a share that failed verification, returning the cycle's total afterwards.
    pub fn record_invalid_share(&self) -> u64 {
        self.counters.record_invalid_share()
    }

    /// Shares that have failed verification for this cycle so far, across all peers.
    #[cfg(test)]
    pub fn invalid_shares(&self) -> u64 {
        self.counters.invalid_shares.load(PROGRESS_ORDERING)
    }

    /// Absolute recovery progress for this cycle.
    ///
    /// The two share counters are independent `Relaxed` atomics, so a reader can observe them in
    /// either order regardless of the order they were written in. `useful_shares` is loaded first and
    /// `shares_seen` clamped up to it, which is what actually makes
    /// [`SsaRecoveryProgress::shares_seen`]'s "always at least `useful_shares`" a contract rather
    /// than a description: a consumer deriving the surplus as the difference cannot underflow. The
    /// clamp is engaged only for the instant a concurrent [`record_useful_share`](Self::record_useful_share)
    /// is mid-flight, and overstates `shares_seen` by at most the number of such writers.
    pub fn progress(&self) -> SsaRecoveryProgress<S::Pseudonym> {
        self.counters.snapshot(self.id)
    }

    /// Consumes one negotiated surplus slot for `poly_index`.
    ///
    /// Called only after [`SsaPartBuilder::add_share`] has decoded and validated the share as a
    /// post-reconstruction candidate. `None` means the untrusted polynomial index is out of range;
    /// `Some(false)` means the Entry has exhausted this polynomial's own budget.
    pub fn credit_surplus(&self, poly_index: PolynomialIndex) -> Option<bool> {
        self.surplus_budget.try_credit(poly_index)
    }

    /// Produces the compact state that survives full recovery while buffered SURBs drain.
    pub(crate) fn recovered_tail(&self) -> RecoveredSsaTail {
        RecoveredSsaTail {
            ssa_index: self.id.ssa_index(),
            num_polys: self.parts.len(),
            counters: self.counters.clone(),
            surplus_budget: self.surplus_budget.clone(),
        }
    }

    /// The part builder for one polynomial, or `None` if the index is out of range.
    ///
    /// The index originates from a peer-supplied share, so this is a checked lookup and must stay
    /// one.
    pub fn part(&self, poly_index: PolynomialIndex) -> Option<&parking_lot::Mutex<SsaPartBuilder<S>>> {
        self.parts.get(poly_index as usize)
    }

    /// Shares held by this cycle's part builders, i.e. by the polynomials still short of their
    /// threshold. Takes each part's lock in turn, briefly; meant for an occasional reading, not the
    /// share path.
    pub fn held_shares(&self) -> usize {
        self.parts.iter().map(|part| part.lock().verification_state_len()).sum()
    }

    /// The accumulator that sums recovered parts into the SSA scalar.
    pub fn builder(&self) -> &parking_lot::Mutex<SsaBuilder<S>> {
        &self.builder
    }
}

/// Reconstruct a single SSA from a set of SSA parts recovered from polynomials.
pub struct SsaBuilder<S: PixSpec> {
    pub full_commitment: PixGroup<S>,
    num_polys: usize,
    /// Carried from the negotiated [`PixParams`] rather than recomputed. See
    /// [`SsaCommitmentBuilder::target_useful_shares`].
    target_useful_shares: u64,
    builder: PixScalar<S>,
    received_indices: ahash::HashSet<PolynomialIndex>,
    early_notified: bool,
}

impl<S: PixSpec> SsaBuilder<S> {
    pub fn new(
        full_commitment: PixGroup<S>,
        exit_secret_scalar: PixScalar<S>,
        num_polys: usize,
        target_useful_shares: u64,
    ) -> Self {
        use ahash::HashSetExt;

        Self {
            full_commitment,
            builder: exit_secret_scalar,
            num_polys,
            target_useful_shares,
            received_indices: ahash::HashSet::with_capacity(num_polys),
            early_notified: false,
        }
    }

    /// Useful shares that constitute full recovery, as negotiated.
    pub fn target_useful_shares(&self) -> u64 {
        self.target_useful_shares
    }

    /// Number of polynomials this SSA is composed of.
    pub fn num_polys(&self) -> usize {
        self.num_polys
    }

    /// Returns `true` once, when the number of received polynomial parts reaches
    /// `ceil(threshold * num_polys)` for the first time. Subsequent calls return
    /// `false` (idempotent guard — fires at most once per SSA lifecycle).
    ///
    /// `threshold` is assumed finite, which
    /// [`validate_early_recovery_threshold`](super::validate_early_recovery_threshold) is what makes
    /// true — `SsaReconstructorConfig` is the only source of it, and its constructor validates. The
    /// cast below is why that matters rather than being a formality: `NaN` survives the multiply and
    /// the `ceil`, then saturates to `0`, so an unvalidated threshold fires this on the first part
    /// instead of the configured fraction of them.
    pub fn check_early_threshold(&mut self, threshold: f64) -> bool {
        if self.early_notified {
            return false;
        }
        let needed = (threshold * self.num_polys as f64).ceil() as usize;
        if self.received_indices.len() >= needed {
            self.early_notified = true;
            true
        } else {
            false
        }
    }

    pub fn add_recovered_ssa_part(
        &mut self,
        index: PolynomialIndex,
        sub_secret: PixScalar<S>,
    ) -> errors::Result<Option<PixScalar<S>>, S::Pseudonym> {
        if !self.received_indices.insert(index) {
            return Ok(None);
        }

        self.builder += sub_secret;

        if self.received_indices.len() < self.num_polys {
            // SSA private scalar is not yet complete
            return Ok(None);
        }

        // This is computed only once when we have all the polynomials reconstructed
        if self.full_commitment == (PixGroup::<S>::generator() * self.builder) {
            self.early_notified = true;
            Ok(Some(self.builder))
        } else {
            Err(errors::PixError::InvalidSsa)
        }
    }
}

/// What a share contributed to its polynomial.
///
/// The non-contributing outcomes are kept apart because they are not equivalent to a caller
/// counting progress: a `Duplicate` says the peer re-sent an evaluation point, a `Surplus` is a
/// structurally valid candidate for the cycle's bounded post-reconstruction allowance, and
/// `Absorbed` says the polynomial has already failed and nothing can change that.
pub enum AddShareOutcome<S: PixSpec> {
    /// Same evaluation identifier as a share already collected for this polynomial.
    Duplicate,
    /// Arrived after the polynomial was already reconstructed and passed structural validation.
    /// The cycle's shared per-polynomial counter decides whether budget remains.
    Surplus,
    /// Arrived after the polynomial failed to open its commitment, and was discarded.
    Absorbed,
    /// New and distinct, but the threshold is not reached yet.
    Useful,
    /// Reached the threshold; the constant term reconstructed and opened its commitment.
    Completed(PixScalar<S>),
}

/// Collects shares of a single polynomial and reconstructs its constant term.
///
/// ## Where verification happens
///
/// Nothing is checked per share beyond what interpolation itself requires (a non-zero, distinct
/// x-coordinate and a decodable y). The one cryptographic check is against
/// [`SsaPartCommitment`], run **once**, on the reconstructed constant term. See that type for why
/// this is sufficient here and what it costs — briefly: PIX has a single shareholder, so
/// "the recovered `a₀` is the committed one" is the whole property, and it is exact.
pub struct SsaPartBuilder<S: PixSpec> {
    commitment: SsaPartCommitment<S>,
    /// Shares needed to interpolate, i.e. the negotiated polynomial threshold.
    ///
    /// Comes from [`SsaCommitmentBuilder::poly_threshold`], never from the commitment: there is
    /// only one commitment per polynomial now, so its size says nothing about the degree.
    min_shares: usize,
    shares: Vec<CompletedShare<S>>,
    reconstructed: Option<PixScalar<S>>,
    /// Set when the part could not be reconstructed — either the interpolation itself failed, or
    /// the value it produced failed to open [`Self::commitment`].
    ///
    /// The failure is reported exactly once; every later share for this polynomial is absorbed
    /// silently. There is nothing to be gained from re-running the interpolation — the share set
    /// cannot be repaired without knowing *which* share is bad, and the cycle is already lost
    /// because [`SsaBuilder`] needs every polynomial. Both failure paths must therefore set this
    /// *and* release the share buffer, or the "exactly once" only holds for one of them.
    failed: bool,
    /// How many post-reconstruction shares this polynomial may contribute as liveness evidence.
    /// [`SsaCycle::new`] verifies that every part received the same negotiated value, then builds
    /// the shared per-polynomial counters that enforce it across the retirement boundary.
    ///
    /// The negotiated `surplus_shares`, i.e. exactly what a conforming Entry emits per polynomial
    /// once the threshold is met — and, since `20845807ae`, exactly what the per-SSA quota charges
    /// for. Crediting to the negotiated figure therefore credits precisely the traffic that was paid
    /// for, and nothing beyond it.
    ///
    /// A bound is needed at all because reconstruction releases the collected share set, so
    /// duplicate detection is gone from that moment on: every later share for the polynomial is
    /// indistinguishable from every other. Without a cap an Entry could complete one polynomial,
    /// replay its shares forever, and keep the Exit's egress gate and idle deadline refreshed while
    /// touching none of the remaining `polys - 1`. The cap makes the free ride finite —
    /// `polys × surplus_shares` per cycle, which is the conforming volume.
    max_credited_surplus: usize,
}

impl<S: PixSpec> SsaPartBuilder<S> {
    pub fn new(commitment: SsaPartCommitment<S>, min_shares: usize, max_credited_surplus: usize) -> Self {
        Self {
            commitment,
            min_shares,
            shares: Vec::new(),
            reconstructed: None,
            failed: false,
            max_credited_surplus,
        }
    }

    /// [`SsaPolynomialId`] of the polynomial this builder reconstructs.
    ///
    /// Remains valid after the collected shares have been released.
    pub(crate) fn spi(&self) -> SsaPolynomialId<S::Pseudonym> {
        self.commitment.spi
    }

    /// Shares needed to interpolate this polynomial — the negotiated threshold.
    pub(crate) fn min_shares(&self) -> usize {
        self.min_shares
    }

    pub(crate) fn max_credited_surplus(&self) -> usize {
        self.max_credited_surplus
    }

    /// Frees the collected shares, which are only needed until the part is reconstructed.
    ///
    /// After that point they cannot be read again — the early returns in
    /// [`add_share`](Self::add_share) short-circuit every later call before it touches them.
    ///
    /// At production dimensions this buffer is `threshold × size_of::<CompletedShare>()` held for
    /// *every* one of the `polys` polynomials until the cycle is retired. Since the Entry emits
    /// shares polynomial-major, releasing here means only the polynomials still in flight hold any.
    ///
    /// Assigns a fresh empty `Vec` rather than `clear()`, so the backing allocation is actually
    /// returned instead of being retained at capacity.
    fn release_verification_state(&mut self) {
        self.shares = Vec::new();
    }

    /// Number of collected shares still held.
    ///
    /// Drops to zero once the part is reconstructed, or once it has failed its commitment. This is
    /// the occupancy `hopr_pix_held_shares` reports, summed over every live part of every cycle.
    pub(crate) fn verification_state_len(&self) -> usize {
        self.shares.len()
    }

    pub fn add_share(
        &mut self,
        msg: PixScalar<S>,
        share: PartialSsaShare<S>,
    ) -> errors::Result<AddShareOutcome<S>, S::Pseudonym> {
        // First, and before decoding: a failed part reports its fault exactly once, and every later
        // share for it is absorbed in silence. Validating ahead of this would turn each of those
        // into another `InvalidShare`, and the Session layer closes on the first one it is told
        // about — so one already-doomed polynomial would report a close once per remaining share
        // instead of once.
        if self.failed {
            return Ok(AddShareOutcome::Absorbed);
        }

        let share = checked_completed_share(msg, &share)?;

        if self.reconstructed.is_some() {
            return Ok(AddShareOutcome::Surplus);
        }

        // Reject duplicate shares — the same identifier is the same X-coordinate, which carries no
        // new information and makes the interpolation singular.
        //
        // Scanning the collected shares is sufficient to classify duplicates, and no separate set of
        // seen identifiers is needed: `self.shares` is only released once the part is reconstructed
        // or has failed, and both of those short-circuit above. So every call that reaches here
        // still has the full set in hand.
        if self.shares.iter().any(|s| s.identifier == share.identifier) {
            return Ok(AddShareOutcome::Duplicate);
        }

        self.shares.push(share);

        if self.shares.len() < self.min_shares {
            return Ok(AddShareOutcome::Useful);
        }

        let reconstructed = match self.shares.combine() {
            Ok(combined) => combined.0,
            Err(error) => {
                // Terminal, exactly like a failed commitment opening below, so it has to be
                // recorded the same way. Propagating with `?` alone would leave the part with a
                // full share set, no `reconstructed` and no `failed`, so neither early return
                // above would fire: every remaining share for this polynomial would be pushed and
                // re-run the interpolation over a larger set, and would re-report the same fault.
                self.release_verification_state();
                self.failed = true;
                return Err(error.into());
            }
        };
        self.release_verification_state();

        // The only elliptic curve operation on the share path: one fixed-base multiplication per
        // polynomial, against `threshold` per share previously.
        if !self.commitment.verify_reconstructed(&reconstructed) {
            self.failed = true;
            return Err(vsss_rs::Error::InvalidShare.into());
        }

        self.reconstructed = Some(reconstructed);
        Ok(AddShareOutcome::Completed(reconstructed))
    }
}

/// Decodes a partial share and enforces the inexpensive structural checks that must precede both
/// live-cycle and recovered-tail liveness accounting.
fn checked_completed_share<S: PixSpec>(
    msg: PixScalar<S>,
    share: &PartialSsaShare<S>,
) -> errors::Result<CompletedShare<S>, S::Pseudonym> {
    let share = into_completed_share(msg, share)?;

    // A zero x-coordinate evaluates the polynomial at its constant term and would divide by zero
    // in the Lagrange basis. A zero y is a valid evaluation and is accepted. This used to open the
    // per-share Feldman check and is the part worth keeping, since it costs nothing.
    //
    // This must run before either post-reconstruction path consumes a surplus slot. Otherwise a
    // completed polynomial becomes a laundering channel: malformed shares addressed to it count as
    // evidence that the Entry is alive.
    if share.identifier().is_zero().into() {
        return Err(vsss_rs::Error::InvalidShare.into());
    }

    Ok(share)
}

/// Incremental outcome of feeding coefficient commitments into an [`SsaCommitmentBuilder`].
///
/// Everything happens on one call: the constant-term set completing is simultaneously the moment
/// the SSA commitment becomes known *and* the moment every polynomial becomes reconstructible,
/// since a polynomial's whole commitment is its constant term. The fields stay separate because
/// the caller must publish them in a specific order — see `insert_coefficient_commitments`.
pub struct CommitmentProgress<S: PixSpec> {
    /// Full SSA commitment (Client + Exit), once every constant term has arrived.
    pub full_commitment: Option<PixGroup<S>>,
    /// The SSA part accumulator, yielded exactly once — on the call that completes the
    /// constant-term set. The caller must publish it before any share can be reconstructed.
    pub ssa_builder: Option<SsaBuilder<S>>,
    /// Per-polynomial part builders, all yielded together on that same call.
    pub new_verifiers: Vec<SsaPartBuilder<S>>,
    /// `true` on the call that hands the part builders out.
    pub fully_committed: bool,
}

impl<S: PixSpec> CommitmentProgress<S> {
    fn empty() -> Self {
        Self {
            full_commitment: None,
            ssa_builder: None,
            new_verifiers: Vec::new(),
            fully_committed: false,
        }
    }
}

/// Builds a complete SSA from the incoming client constant-term commitments of the SSA-part
/// polynomials for a specific Session Stealth Address (SSA).
///
/// One commitment per polynomial arrives, so "the SSA commitment is known" and "every polynomial
/// is reconstructible" are the same event: `committed_polynomials.len() == num_polys`.
pub struct SsaCommitmentBuilder<S: PixSpec> {
    id: SsaId<S::Pseudonym>,
    /// Shares needed to reconstruct one polynomial, as negotiated at session establishment.
    ///
    /// The commitments no longer carry the degree, so this is the only source for it. It is
    /// handed to every [`SsaPartBuilder`] as its `min_shares`.
    poly_threshold: usize,
    /// Shares the peer said it would emit per polynomial *beyond* [`Self::poly_threshold`], as
    /// negotiated at session establishment.
    ///
    /// Handed to every [`SsaPartBuilder`] as its `max_credited_surplus`. Kept alongside the
    /// threshold rather than derived from it: the two are independent halves of the negotiated
    /// [`PixParams`] word, and the ratio between them is an operator choice.
    poly_surplus: usize,
    num_polys: usize,
    /// Useful shares that constitute full recovery, taken from
    /// [`PixParams::target_useful_shares`] rather than recomputed here.
    ///
    /// Carried down to [`SsaCycle`] so the number a consumer compares against its own expectation
    /// has one source. It reaches [`SsaRecoveryProgress::target_useful_shares`], which is documented
    /// as a protocol-violation detector — and two derivations of a detector can disagree, at which
    /// point the disagreement reads as the violation.
    target_useful_shares: u64,
    /// Constant-term commitments received so far, **decoded**: each is decompressed and
    /// subgroup-checked exactly once, on arrival. Keeping the compressed representation instead
    /// would force a second decompression when the part builders are created, and decompression
    /// is the dominant per-commitment cost.
    ///
    /// Drained when the part builders are handed out.
    committed_polynomials: std::collections::HashMap<PolynomialIndex, PixGroup<S>>,
    /// The wire representation of each entry of `committed_polynomials`, so that a re-delivered
    /// commitment is recognised without decoding it. Drained together with it.
    committed_reprs: std::collections::HashMap<PolynomialIndex, PixGroupRepr<S>>,
    /// Commitments received so far, counted across polynomials that have since been handed out.
    /// Used for `is_empty`, which would otherwise report empty again after the drain.
    total_committed: usize,
    complete: bool,
    exit_commitment_secret: PixScalar<S>,
    exit_commitment_public: PixGroup<S>,
    /// First [`SsaCommitmentProof`] the peer supplied, checked once the constant-term set is
    /// complete — that is the point at which the commitment it opens becomes known.
    ///
    /// Only the first is kept: any single valid proof is sufficient, and Schnorr proofs are
    /// randomised, so there is nothing to reconcile between several of them.
    commitment_proof: Option<SsaCommitmentProof<S>>,
    full_ssa_commitment: Option<(PixGroup<S>, S::DepositAddress)>,
}

impl<S: PixSpec> SsaCommitmentBuilder<S> {
    /// Takes the whole negotiated triple rather than the two fields it used to read.
    ///
    /// The surplus is the third, and it was the one previously dropped on the floor at the call
    /// site: the Session layer held a [`PixParams`] and destructured two fields out of it. Keeping
    /// the type intact is what makes the per-polynomial surplus budget available down here — see
    /// [`SsaPartBuilder::max_credited_surplus`].
    pub fn new(
        id: SsaId<S::Pseudonym>,
        params: PixParams,
        exit_commitment_secret: PixScalar<S>,
        exit_commitment_public: PixGroup<S>,
    ) -> Self {
        Self {
            id,
            poly_threshold: params.shares_per_poly() as usize,
            poly_surplus: params.surplus_shares() as usize,
            num_polys: params.polys_per_ssa() as usize,
            target_useful_shares: params.target_useful_shares(),
            exit_commitment_secret,
            exit_commitment_public,
            committed_polynomials: std::collections::HashMap::new(),
            committed_reprs: std::collections::HashMap::new(),
            total_committed: 0,
            complete: false,
            commitment_proof: None,
            full_ssa_commitment: None,
        }
    }

    /// `true` if not a single coefficient commitment has been received yet.
    ///
    /// Counts rather than inspecting `committed_polynomials`, which is drained when the part
    /// builders are handed out and would therefore report empty again afterwards.
    pub fn is_empty(&self) -> bool {
        self.total_committed == 0
    }

    pub fn get_deposit_address(&self) -> Option<&S::DepositAddress> {
        self.full_ssa_commitment.as_ref().map(|(_, a)| a)
    }

    /// Polynomial-index runs whose constant-term commitment has not arrived, lowest first.
    ///
    /// Empty once the set is complete. The runs are what the Exit puts on the wire to ask the peer
    /// to re-send the pieces a lost packet took with it: loss is chunk-shaped, because the sender
    /// splits the set into packet-sized slices of *consecutive* polynomial indices, so one lost
    /// packet is one run of a couple of dozen indices and "nothing arrived at all" is a single run.
    ///
    /// Truncated to `max_runs`, which is how many the asking message can carry. Lowest-first rather
    /// than an arbitrary subset so that successive asks converge on the same prefix instead of
    /// interleaving, and so the answer to one is never a subset of the answer to the next.
    ///
    /// An empty result therefore means the set is *complete*, and nothing else — `max_runs` is raised
    /// to one rather than honoured at zero, so a caller that branches on emptiness cannot be told
    /// "nothing is missing" by its own budget.
    pub fn missing_runs(&self, max_runs: usize) -> Vec<(PolynomialIndex, PolynomialIndex)> {
        // Not merely an optimisation: the map is drained when the part builders are handed out, so
        // reading it after completion would report every polynomial as missing.
        if self.complete {
            return Vec::new();
        }

        let max_runs = max_runs.max(1);
        let mut runs: Vec<(PolynomialIndex, PolynomialIndex)> = Vec::new();
        for index in 0..self.num_polys as PolynomialIndex {
            if self.committed_polynomials.contains_key(&index) {
                continue;
            }
            match runs.last_mut() {
                // Extends the open run rather than starting a new one; `index` only ever grows.
                Some((_, last)) if *last + 1 == index => *last = index,
                _ => {
                    if runs.len() == max_runs {
                        break;
                    }
                    runs.push((index, index));
                }
            }
        }
        runs
    }

    pub fn add_transposed(
        &mut self,
        coeff_index: CoefficientIndex,
        proof: Option<SsaCommitmentProof<S>>,
        polynomial_coeff_commitments: impl Iterator<Item = (PolynomialIndex, PixGroupRepr<S>)>,
    ) -> errors::Result<CommitmentProgress<S>, S::Pseudonym> {
        // Commitments to non-constant coefficients carry nothing this side can use: shares are
        // checked in aggregate, against the constant term, once the part is reconstructed (see
        // `SsaPartCommitment`). Ignore rather than reject, so a peer that still sends the full
        // Feldman matrix merely wastes its own bandwidth.
        //
        // Deliberately ahead of the `complete` guard below: such a peer sends the bulk of them
        // *after* the constant-term pass has finished, and those must not be mistaken for a
        // duplicate-commitment attack. Nothing is decoded here either, so the ~152 µs per
        // commitment is not spent on data that is about to be dropped.
        if coeff_index != CONSTANT_TERM_COEFFICIENT {
            tracing::debug!(
                id = %self.id,
                coeff_index,
                "ignoring commitments to a non-constant polynomial coefficient"
            );
            return Ok(CommitmentProgress {
                full_commitment: self.full_ssa_commitment.as_ref().map(|(c, _)| *c),
                // Report the state as it stands; ignoring a message must not make a completed
                // cycle look incomplete.
                fully_committed: self.complete,
                ..CommitmentProgress::empty()
            });
        }

        // Every slot is already filled, so nothing this message carries can change the outcome.
        //
        // Reported as the completed state rather than as a duplicate: the peer re-sends parts of the
        // set on request (see `missing_runs`), and a re-sent copy travels the same mixed path as the
        // original it repairs, so it can arrive after the set completed. The per-slot check below
        // cannot speak for these — the map is drained at completion — which is the only reason this
        // guard exists at all.
        if self.complete {
            tracing::trace!(id = %self.id, "ignoring commitments for an already complete ssa");
            return Ok(CommitmentProgress {
                full_commitment: self.full_ssa_commitment.as_ref().map(|(c, _)| *c),
                fully_committed: true,
                ..CommitmentProgress::empty()
            });
        }

        // Retain the first proof offered. It cannot be checked yet: the commitment it opens is the
        // sum of *all* constant terms, so verification waits for the milestone below. Recorded
        // before the transactional insert so that a batch which later bails on a duplicate still
        // leaves the proof available — it is not part of the state the duplicate check protects.
        if self.commitment_proof.is_none() {
            self.commitment_proof = proof;
        }

        // Classify every entry against the slots, and decode only those for vacant slots, all before
        // any insertion (transactional).
        //
        // Decoding is the *only* decode of each commitment: the resulting group element is what gets
        // stored, so building the part builders below never decompresses again. It is also the
        // dominant cost, so an entry for an occupied slot is classified by its wire representation
        // and never decoded: a re-delivered chunk costs a lookup, not a decompression.
        //
        // The check is `decode_commitment` — decodable *and* inside the prime-order subgroup. It
        // must not be weaker: a commitment that passes here occupies its slot permanently, because
        // re-insertion is rejected as a duplicate. A weaker check would let a
        // decodable-but-small-order point take a slot and then fail unconditionally at completion,
        // with no way to retransmit a correction.
        //
        // A slot re-offered the commitment it already holds is *skipped*, not rejected. The peer
        // re-sends parts of the set on request (see `missing_runs`), and those travel the same mixed
        // path as the burst they repair, so a re-sent copy and its original can overtake one another;
        // refusing the whole message over one such overlap would drop the very entries the ask was
        // for. Only a *different* commitment for an occupied slot is an error, which is exactly the
        // single-assignment invariant this two-phase check exists to enforce — a slot that has been
        // decoded and accepted can never be rebound.
        //
        // A repeat *within* the batch is classified the same way, and against `seen` rather than only
        // against `committed_reprs`: two entries sharing an index would both see a vacant slot,
        // the second insert would silently rebind the first, and `total_committed` would count two
        // occupants of one slot — so a batch of `num_polys` entries containing a repeat could never
        // complete the set. The wire decoder rejects intra-message duplicates today, but this builder
        // is not meant to depend on that.
        let mut seen: std::collections::HashMap<PolynomialIndex, PixGroupRepr<S>> = std::collections::HashMap::new();
        let mut fresh: Vec<(PolynomialIndex, PixGroupRepr<S>, PixGroup<S>)> = Vec::new();
        for (polynomial_index, repr) in polynomial_coeff_commitments {
            if polynomial_index >= self.num_polys as PolynomialIndex {
                return Err(errors::PixError::InvalidInput);
            }
            let occupant = self
                .committed_reprs
                .get(&polynomial_index)
                .or_else(|| seen.get(&polynomial_index));
            match occupant {
                Some(held) if held.as_ref() == repr.as_ref() => {
                    tracing::trace!(id = %self.id, polynomial_index, "ignoring a re-delivered commitment");
                }
                Some(_) => return Err(errors::PixError::DuplicateCommitment),
                None => {
                    let commitment = SsaPartCommitment::<S>::decode_commitment(&repr)?;
                    seen.insert(polynomial_index, repr);
                    fresh.push((polynomial_index, repr, commitment));
                }
            }
        }

        // Second phase: insert into confirmed-vacant slots, maintaining the progress counter.
        for (polynomial_index, repr, polynomial_coeff_commitment) in fresh {
            self.committed_reprs.insert(polynomial_index, repr);
            self.committed_polynomials
                .insert(polynomial_index, polynomial_coeff_commitment);
            self.total_committed += 1;
        }

        tracing::trace!(
            id = %self.id,
            "SSA commitment is {:.2}% complete",
            self.total_committed as f64 * 100.0 / self.num_polys as f64
        );

        let mut progress = CommitmentProgress::empty();

        // The one milestone: every constant term is in, so the SSA commitment — and with it the
        // deposit address, the part accumulator and every polynomial's part builder — becomes
        // known. Reading the map must happen before the drain below empties it.
        if self.full_ssa_commitment.is_none() && self.committed_polynomials.len() == self.num_polys {
            // Constant terms are already decoded; summing them needs no decompression.
            let client_ssa_commitment = self.committed_polynomials.values().copied().sum::<PixGroup<S>>();
            tracing::debug!(id = %self.id, commitment = const_hex::encode(client_ssa_commitment.to_bytes()), "SSA client commitment");

            // The client commitment is now known, so its proof of knowledge can finally be checked.
            //
            // This gate must sit *before* `full_ssa_commitment` is recorded and before the
            // `SsaBuilder` is handed out: those are what produce the deposit address and make the
            // cycle live. Rejecting here means an unproven commitment never reaches the deposit
            // path at all, which is the whole point — a peer that does not know the discrete
            // logarithm of what it published may know the discrete logarithm of the *sum* with our
            // own commitment, and could then sweep the deposit itself.
            if !self
                .commitment_proof
                .as_ref()
                .is_some_and(|proof| proof.verify(&self.id, &client_ssa_commitment))
            {
                tracing::error!(id = %self.id, "client ssa commitment has no valid proof of knowledge");
                return Err(errors::PixError::UnprovenSsaCommitment);
            }

            let full_ssa_commitment = client_ssa_commitment + self.exit_commitment_public;

            // Treat the failed conversion to deposit address as error
            let deposit_addr =
                S::group_to_deposit_address(full_ssa_commitment).ok_or(errors::PixError::InvalidInput)?;

            // A zero threshold would make every part builder reconstruct from no shares at all.
            // `PixParams` cannot hold one — `try_new` enforces `MIN_POLY_THRESHOLD` — so this is
            // defensive, but it must be checked before the drain below, so a failure cannot strand
            // the commitments it has already taken.
            if self.poly_threshold == 0 {
                return Err(errors::PixError::InvalidInput);
            }

            self.full_ssa_commitment = Some((full_ssa_commitment, deposit_addr));
            progress.ssa_builder = Some(SsaBuilder::new(
                full_ssa_commitment,
                self.exit_commitment_secret,
                self.num_polys,
                self.target_useful_shares,
            ));

            // Hand out every polynomial's part builder in this same call. Each commitment was
            // decoded and subgroup-checked on arrival, so this costs no elliptic curve work, and
            // the map is drained as it goes so the builder never holds both representations.
            //
            // They all become available at once because a polynomial's entire commitment *is* its
            // constant term: there is no partially committed row to wait on. Shares that arrived
            // before this point were deferred by the reconstructor and are redeemed by the caller
            // right after these are installed.
            progress.new_verifiers.reserve(self.committed_polynomials.len());
            self.committed_reprs = std::collections::HashMap::new();
            for (poly_index, constant_term) in self.committed_polynomials.drain() {
                progress.new_verifiers.push(SsaPartBuilder::new(
                    SsaPartCommitment::from_decoded_commitment(
                        SsaPolynomialId::new(self.id, poly_index),
                        constant_term,
                    ),
                    self.poly_threshold,
                    self.poly_surplus,
                ));
            }

            tracing::debug!(id = %self.id, "SSA is fully committed for verification");
            self.complete = true;
            progress.fully_committed = true;
        }

        progress.full_commitment = self.full_ssa_commitment.as_ref().map(|(c, _)| *c);

        Ok(progress)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use vsss_rs::Share;

    use super::{SurplusBudget, checked_completed_share};
    use crate::{PartialSsaShare, PixScalar, tests::TestSpec};

    /// A share with `y = 0` is a valid evaluation of a polynomial and must not be refused.
    #[test]
    fn a_share_with_a_zero_value_is_accepted() -> anyhow::Result<()> {
        let completed =
            checked_completed_share::<TestSpec>(PixScalar::<TestSpec>::from(7u64), &PartialSsaShare::default())
                .context("a zero evaluation must be accepted")?;
        assert!(bool::from(completed.value().is_zero()));

        Ok(())
    }

    /// The live-cycle and recovered-tail views are clones of this same allocation. Even if an
    /// acknowledgement races retirement, exactly one view may spend the final paid slot.
    #[test]
    fn surplus_budget_clones_cannot_double_spend_a_slot() {
        const CONTENDERS: usize = 32;
        let budget = SurplusBudget::new(1, 1);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(CONTENDERS));
        let contenders = (0..CONTENDERS)
            .map(|_| {
                let budget = budget.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    budget.try_credit(0) == Some(true)
                })
            })
            .collect::<Vec<_>>();

        let credited = contenders
            .into_iter()
            .map(|contender| contender.join().expect("surplus-budget contender must not panic"))
            .filter(|credited| *credited)
            .count();
        assert_eq!(1, credited, "a retirement race must not duplicate paid liveness");
        assert_eq!(Some(false), budget.try_credit(0), "the shared slot must remain spent");
    }
}
