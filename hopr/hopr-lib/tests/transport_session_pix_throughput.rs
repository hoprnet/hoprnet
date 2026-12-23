//! High-throughput PIX Exit regression (hoprnet#8380): gate pressure and SSA rollover.
//!
//! One 1-hop Session at 1024 polynomials x (32 threshold + 8 surplus) shares per SSA (two emission windows,
//! 40 960 packets per cycle), `ssas_per_request = 3`, driven by a pipelined writer/reader pair so far more than
//! the stock 2048-packet window is outstanding. The transfer ends once the successor batch is funded. Asserts,
//! from protocol events and counters only (no host-speed-dependent condition):
//!
//!  1. liveness under credit pacing: while a cycle is funded and the writer is writing, egress advances at least every
//!     [`GAP`], and no stretch over [`FALSE_STALL`] has `share_lag` blocks and returned shares but no egress; nor does
//!     the gate park twice on `share_lag` with nothing to reopen it in between;
//!  2. per cycle, egress stays within `min(quota, earned) + slack` and within `quota + slack`, from the supervisor's
//!     per-cycle histograms with strict prepay, and the echoed packets read back stay within the sum of those bounds
//!     (guards: a healthy run ends each cycle below them);
//!  3. every cycle sees a contiguous surplus-only run of at least 2048 shares;
//!  4. rollover: cycles recover in order and the successor batch is requested before the batch's last SSA recovers;
//!  5. integrity: every byte written is read back intact.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context;
use futures::{AsyncReadExt, AsyncWriteExt, StreamExt};
use hopr_lib::{
    SurbBalancerConfig,
    exports::transport::{
        SessionCapability,
        config::PixGlobalConfig,
        session::{IncomingSessionPixConfig, PIX_QUOTA_BYTES_PER_SHARE, SupervisorConfig},
    },
    testing::{
        dummies::EchoServer,
        fixtures::{
            PixClusterChain, PixMilestone, TEST_GLOBAL_TIMEOUT, build_pix_cluster_with_global_config,
            establish_pix_session_with_capabilities, spawn_exit_pix_driver_with_probe,
        },
    },
};
use serial_test::serial;
use tokio::sync::{Semaphore, watch};

const POLYS: u16 = 1024;
const SHARES: u8 = 32;
const SURPLUS: u8 = 8;
const SSA_BATCH: usize = 3;

/// Echo chunk size: one share's worth of payload.
const CHUNK: usize = PIX_QUOTA_BYTES_PER_SHARE as usize;

/// Chunks the writer may have in flight, well above the stock 2048-packet gate window.
const WINDOW_CHUNKS: usize = 2560;

/// Longest the reader may wait for the next echoed byte before the run is declared stalled.
const MAX_READ_GAP: Duration = Duration::from_secs(45);

/// Wall-clock budget for the transfer, three quarters of the test timeout so that setup and the diagnostics still fit.
/// [`MAX_READ_GAP`] catches stalls; this only bounds a slow host.
const TRANSFER_BUDGET: Duration = TEST_GLOBAL_TIMEOUT.saturating_mul(3);

/// Smallest contiguous surplus-only run (stock gate window) every cycle must contain.
const MIN_SURPLUS_RUN: f64 = 2048.0;

/// Longest egress may stand still inside a funded cycle while the writer is writing.
const GAP: Duration = Duration::from_secs(10);

/// Longest a stretch with returned shares and `share_lag` blocks but no egress may last.
const FALSE_STALL: Duration = Duration::from_secs(2);

/// Packets of rounding allowed on the per-cycle bounds (the histograms carry the accepted shares as a fraction).
const BOUND_TOL: u64 = 8;

/// How often the PIX counters are sampled.
const SAMPLE_EVERY: Duration = Duration::from_millis(100);

/// Deterministic, position-dependent content.
fn pattern_byte(offset: u64) -> u8 {
    (offset.wrapping_mul(131).wrapping_add(offset >> 9)) as u8
}

/// Sum of the samples of `name` whose label set contains `label="value"`; absent means zero.
fn metric(text: &str, name: &str, label: &str, value: &str) -> f64 {
    let needle = format!("{label}=\"{value}\"");
    text.lines()
        .filter(|l| l.starts_with(name) && l[name.len()..].starts_with('{') && l.contains(&needle))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .fold(0.0, |a, b| a + b)
}

fn metrics_text() -> anyhow::Result<String> {
    hopr_api::types::telemetry::gather_all_metrics()
        .map_err(|e| anyhow::anyhow!("{e}"))
        .context("gather_all_metrics")
}

#[derive(Debug)]
struct TransferStats {
    read: u64,
    longest_gap: Duration,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Instant,
    share_lag: f64,
    /// `share_lag` episodes begun and not yet ended.
    share_lag_open: f64,
    surplus: f64,
    useful: f64,
    /// Packets admitted by the egress gates, all modes.
    egress: f64,
    /// Cycles finalized, and the sums of their egress packets and accepted-share fractions.
    cycles: f64,
    cycle_egress: f64,
    cycle_accepted: f64,
}

/// Sum of every sample of `name`, whatever its labels.
fn family(text: &str, name: &str) -> f64 {
    text.lines()
        .filter(|l| l.starts_with(name) && l[name.len()..].starts_with('{'))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum()
}

fn sample(text: &str, before: &str) -> Sample {
    let d =
        |name: &str, label: &str, value: &str| metric(text, name, label, value) - metric(before, name, label, value);
    let f = |name: &str| family(text, name) - family(before, name);
    let share_lag = d("hopr_pix_gate_blocks_total", "reason", "share_lag");
    Sample {
        at: Instant::now(),
        share_lag,
        // An episode is counted when it begins and observed in the duration histogram when it ends.
        share_lag_open: share_lag - d("hopr_pix_gate_block_seconds_count", "reason", "share_lag"),
        surplus: d("hopr_pix_shares_total", "kind", "surplus"),
        useful: d("hopr_pix_shares_total", "kind", "useful"),
        egress: f("hopr_pix_egress_packets_total"),
        cycles: f("hopr_pix_cycle_egress_packets_count"),
        cycle_egress: f("hopr_pix_cycle_egress_packets_sum"),
        cycle_accepted: f("hopr_pix_cycle_accepted_share_fraction_sum"),
    }
}

type Milestones = Vec<(PixMilestone, Instant)>;

/// Useful shares counted by the driver as each milestone's event arrived, or why it could not count them.
type Baselines = Vec<(PixMilestone, Result<f64, String>)>;

/// The baseline taken at the milestone `wanted`, `None` if it never happened, and an error if it could not be read.
fn useful_at(baselines: &Baselines, wanted: impl Fn(&PixMilestone) -> bool) -> anyhow::Result<Option<f64>> {
    baselines
        .iter()
        .find(|(m, _)| wanted(m))
        .map(|(m, useful)| {
            useful
                .clone()
                .map_err(|error| anyhow::anyhow!("no useful-share baseline at {m:?}: {error}"))
        })
        .transpose()
}

fn first_at(seen: &Milestones, wanted: impl Fn(&PixMilestone) -> bool) -> Option<Instant> {
    seen.iter().find(|(m, _)| wanted(m)).map(|(_, at)| *at)
}

fn requested_at(seen: &Milestones, ssa: u32) -> Option<Instant> {
    first_at(
        seen,
        |m| matches!(m, PixMilestone::Requested(id) if id.ssa_index().get() == ssa),
    )
}

fn funded_at(seen: &Milestones, ssa: u32) -> Option<Instant> {
    first_at(
        seen,
        |m| matches!(m, PixMilestone::Funded(id) if id.ssa_index().get() == ssa),
    )
}

fn recovered_at(seen: &Milestones, ssa: u32) -> Option<Instant> {
    first_at(
        seen,
        |m| matches!(m, PixMilestone::Recovered(id) if id.ssa_index().get() == ssa),
    )
}

/// Front cycle (the lowest SSA not yet recovered) at `t`.
fn front_cycle(seen: &Milestones, t: Instant) -> u32 {
    (1..)
        .find(|n| recovered_at(seen, *n).is_none_or(|at| at > t))
        .expect("unbounded range")
}

/// The useful-share count above which a share belongs to `front` alone: its funding or its predecessor's recovery,
/// whichever came last. `None` if `front` was never funded.
fn cycle_baseline(baselines: &Baselines, front: u32) -> anyhow::Result<Option<f64>> {
    let Some(funded) = useful_at(
        baselines,
        |m| matches!(m, PixMilestone::Funded(id) if id.ssa_index().get() == front),
    )?
    else {
        return Ok(None);
    };
    if front == 1 {
        return Ok(Some(funded));
    }
    let recovered = useful_at(
        baselines,
        |m| matches!(m, PixMilestone::Recovered(id) if id.ssa_index().get() == front - 1),
    )?
    .with_context(|| format!("cycle {} recovered without a recorded milestone", front - 1))?;
    Ok(Some(funded.max(recovered)))
}

/// The `share_lag` blocks seen between samples, as (time of the previous sample, count, front cycle, false stall).
/// A block is a false stall only when the same front cycle's useful shares had grown past their count at its funding
/// and its predecessor's recovery, at both ends of the sample interval and without spanning a recovery: under load
/// the first share round trip after funding can outlast the 2048-packet window, so a block before it is legitimate.
/// Fails when a boundary the classification needs has no baseline.
fn share_lag_blocks(
    samples: &[Sample],
    seen: &Milestones,
    baselines: &Baselines,
) -> anyhow::Result<Vec<(Instant, f64, u32, bool)>> {
    samples
        .windows(2)
        .filter(|w| w[1].share_lag > w[0].share_lag)
        .map(|w| {
            let front = front_cycle(seen, w[0].at);
            let baseline = cycle_baseline(baselines, front)?;
            let in_cycle = front_cycle(seen, w[1].at) == front
                && w.iter().all(|s| baseline.is_some_and(|baseline| s.useful > baseline));
            Ok((w[0].at, w[1].share_lag - w[0].share_lag, front, in_cycle))
        })
        .collect()
}

/// The `share_lag` blocks with nothing to reopen the gate since the block before, as (time of the previous sample,
/// count). Only an accepted share, a recovered predecessor's tail included, or a funding reopens it, so a handoff may
/// park more than once, but never twice without one of these. An interval holding one is skipped.
fn repeated_blocks(samples: &[Sample], seen: &Milestones) -> Vec<(Instant, f64)> {
    let mut since_reopened = 0.0;
    samples
        .windows(2)
        .filter_map(|w| {
            let funded = seen
                .iter()
                .any(|(m, at)| matches!(m, PixMilestone::Funded(_)) && (w[0].at..=w[1].at).contains(at));
            if funded || w[1].useful > w[0].useful || w[1].surplus > w[0].surplus {
                since_reopened = 0.0;
                return None;
            }
            let blocks = w[1].share_lag - w[0].share_lag;
            since_reopened += blocks;
            (blocks > 0.0 && since_reopened > 1.0).then_some((w[0].at, blocks))
        })
        .collect()
}

/// A stretch of one funded cycle's span during which egress did not advance.
#[derive(Debug, Clone, Copy)]
struct Standstill {
    cycle: u32,
    /// Measured between samples, so the real standstill can be up to two [`SAMPLE_EVERY`] longer.
    length: Duration,
    /// `share_lag` episodes begun in the stretch or still open at its start, and cycle-own shares (useful ones above
    /// its baseline, surplus after the first of them) in the stretch. Shares that arrive in the sample interval in
    /// which egress advances count for neither stretch, so a false stall can be missed but not invented.
    blocks: f64,
    shares: f64,
}

impl Standstill {
    /// Returned shares and blocks but no egress for longer than [`FALSE_STALL`]: the gate is not using credit it holds.
    fn false_stall(&self) -> bool {
        self.length > FALSE_STALL && self.blocks > 0.0 && self.shares >= 2.0
    }
}

/// The stretches without egress inside each cycle's funded span while the writer was writing, from its funding (or
/// its predecessor's recovery, if later) to its recovery or the writer's stop. Spans are taken over the whole run, so a
/// cycle funded after the writer stopped has none.
fn standstills(
    samples: &[Sample],
    seen: &Milestones,
    baselines: &Baselines,
    stopped: Option<Instant>,
) -> anyhow::Result<Vec<Standstill>> {
    let mut out = Vec::new();
    for cycle in 1..=SSA_BATCH as u32 + 1 {
        let Some(funded) = funded_at(seen, cycle) else {
            continue;
        };
        // A cycle funded behind a predecessor that never recovered was never the front.
        let start = match cycle {
            1 => funded,
            n => match recovered_at(seen, n - 1) {
                Some(recovered) => funded.max(recovered),
                None => continue,
            },
        };
        let end = [recovered_at(seen, cycle), stopped].into_iter().flatten().min();
        let span: Vec<&Sample> = samples
            .iter()
            .filter(|s| s.at >= start && end.is_none_or(|end| s.at <= end))
            .collect();
        let baseline = cycle_baseline(baselines, cycle)?.unwrap_or(f64::MAX);
        if span.is_empty() {
            continue;
        }
        let mut push = |stretch: &[&Sample]| {
            let (from, to) = (stretch[0], stretch[stretch.len() - 1]);
            // Useful shares above the baseline are the cycle's own wherever the stretch starts; surplus counts once
            // the first of them is in, so a predecessor's tail cannot.
            let useful = (to.useful - from.useful.max(baseline)).max(0.0);
            let surplus = stretch
                .iter()
                .find(|s| s.useful > baseline)
                .map_or(0.0, |s| to.surplus - s.surplus);
            out.push(Standstill {
                cycle,
                length: to.at.saturating_duration_since(from.at),
                blocks: to.share_lag - from.share_lag + from.share_lag_open,
                shares: useful + surplus,
            });
        };
        let mut first = 0;
        for (i, w) in span.windows(2).enumerate() {
            if w[1].egress > w[0].egress {
                push(&span[first..=i]);
                first = i + 1;
            }
        }
        push(&span[first..]);
    }
    Ok(out)
}

/// What one finalized cycle served and had accepted, from the supervisor's per-cycle histograms: (egress packets,
/// accepted shares). Fails if two cycles finalized within one sample interval.
fn finalized_cycles(samples: &[Sample], target_useful: u64) -> anyhow::Result<Vec<(u64, u64)>> {
    samples
        .windows(2)
        .filter(|w| w[1].cycles > w[0].cycles)
        .map(|w| {
            anyhow::ensure!(
                w[1].cycles - w[0].cycles == 1.0,
                "two cycles finalized within one sample interval"
            );
            Ok((
                (w[1].cycle_egress - w[0].cycle_egress).round() as u64,
                ((w[1].cycle_accepted - w[0].cycle_accepted) * target_useful as f64).round() as u64,
            ))
        })
        .collect()
}

/// Longest contiguous surplus-only run (surplus advancing, useful not) inside each cycle's own span.
/// The harness sees only aggregate counters, not per-SSA progress, so a run counts for a cycle only after that
/// cycle's own useful shares started advancing: the predecessor's recovered tail (which precedes them) is
/// excluded, and intervals spanning a recovery are skipped. It proves a mid-cycle run, not which SSA id sent it.
fn surplus_runs(samples: &[Sample], seen: &Milestones, cycles: u32) -> Vec<f64> {
    let mut best = vec![0.0f64; cycles as usize];
    let (mut run, mut started, mut current) = (0.0, false, 1);
    for w in samples.windows(2) {
        let (front, end) = (front_cycle(seen, w[0].at), front_cycle(seen, w[1].at));
        if front != current {
            (run, started, current) = (0.0, false, front);
        }
        if end != front {
            run = 0.0;
            continue;
        }
        let (ds, du) = (w[1].surplus - w[0].surplus, w[1].useful - w[0].useful);
        if du > 0.0 {
            (run, started) = (0.0, true);
        } else if ds > 0.0 && started {
            run += ds;
        }
        if let Some(b) = best.get_mut(front as usize - 1) {
            *b = b.max(run);
        }
    }
    best
}

#[rstest::rstest]
#[case(1)]
#[serial]
#[ignore = "minutes: a saturated PIX Exit over several cycles; run explicitly (see CLAUDE.md)"]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT * 4)]
async fn saturated_pix_exit_rolls_over_ssas_without_gate_pressure(#[case] hops: usize) -> anyhow::Result<()> {
    let params = hopr_lib::PixParams::try_new(POLYS, SHARES, SURPLUS, hopr_lib::LOCAL_PIX_SUITE)
        .context("PIX params in range")?;
    let cycle_packets = params.polys_per_ssa() as u64 * params.emitted_shares_per_poly() as u64;
    let quota_per_ssa = cycle_packets * PIX_QUOTA_BYTES_PER_SHARE;
    let batch_quota = quota_per_ssa * SSA_BATCH as u64;

    let cluster = build_pix_cluster_with_global_config(
        hops,
        IncomingSessionPixConfig {
            resume_window: IncomingSessionPixConfig::default().resume_window,
            quota_range: batch_quota..=batch_quota,
            enforce_pix: false,
            max_live_cycle_bytes: IncomingSessionPixConfig::default().max_live_cycle_bytes,
            pools: IncomingSessionPixConfig::default().pools,
            supervision: SupervisorConfig {
                ssas_per_request: SSA_BATCH,
                // Production Exits run strict prepay: no unfunded service, so the credit bound has no allowance.
                max_predeposit_packets: 0,
                ..Default::default()
            },
        },
        Duration::from_secs(120),
        PixGlobalConfig {
            num_ssa_parts: POLYS as usize,
            ssa_part_size: SHARES as usize,
            additional_shares: Some(SURPLUS as usize),
            max_ssas_per_request: SSA_BATCH,
            ..Default::default()
        },
        EchoServer::new(),
        None,
        PixClusterChain::Stress,
    )
    .await?;

    let before = metrics_text()?;
    // Before the Session exists: the first SsaRequest waits on the deposit pool for only seconds. Each milestone
    // carries the useful-share count read as its event arrives, before a deposit is signalled.
    let (driver, mut milestone_rx) = {
        let before = before.clone();
        spawn_exit_pix_driver_with_probe(&cluster, move |_| {
            metrics_text()
                .map(|now| sample(&now, &before).useful)
                .map_err(|error| format!("{error:#}"))
        })
    };

    let run_start = Instant::now();
    // Production shape (#8849): a SURB balancer and rate control stay on, or the Exit's return path starves of
    // SURBs and the Session loses frames.
    let session = establish_pix_session_with_capabilities(
        &cluster,
        hops,
        Some(SurbBalancerConfig::default()),
        SessionCapability::Segmentation | SessionCapability::UsePIX | SessionCapability::RetransmissionAck,
        1,
        None,
    )
    .await?;

    // ── Observers: milestones (stopping the transfer once the successor batch is funded) and counters ──
    let (stop_tx, stop_rx) = watch::channel(false);
    let seen: Arc<Mutex<Milestones>> = Arc::default();
    let baselines: Arc<Mutex<Baselines>> = Arc::default();
    // When the transfer was told to stop: the writer is writing until then.
    let stopped: Arc<Mutex<Option<Instant>>> = Arc::default();
    let observer = {
        let (seen, baselines, stopped) = (seen.clone(), baselines.clone(), stopped.clone());
        tokio::spawn(async move {
            while let Some((m, at, useful)) = milestone_rx.next().await {
                baselines.lock().unwrap().push((m, useful));
                let mut seen = seen.lock().unwrap();
                seen.push((m, at));
                if funded_at(&seen, SSA_BATCH as u32 + 1).is_some() && recovered_at(&seen, SSA_BATCH as u32).is_some() {
                    stopped.lock().unwrap().get_or_insert_with(Instant::now);
                    stop_tx.send_replace(true);
                }
            }
        })
    };
    let samples: Arc<Mutex<Vec<Sample>>> = Arc::default();
    let sampler = {
        let (samples, before) = (samples.clone(), before.clone());
        tokio::spawn(async move {
            loop {
                if let Ok(now) = metrics_text() {
                    samples.lock().unwrap().push(sample(&now, &before));
                }
                tokio::time::sleep(SAMPLE_EVERY).await;
            }
        })
    };

    // ── Pipelined transfer: writer and reader tasks, bounded by a chunk window ──
    let window = Arc::new(Semaphore::new(WINDOW_CHUNKS));
    let written = Arc::new(AtomicU64::new(0));
    // Set by the writer once it has stopped: the total the reader must read back.
    let (total_tx, total_rx) = watch::channel(None::<u64>);
    let (mut rd, mut wr) = session.split();

    let mut writer = {
        let (window, written, mut stop_rx) = (window.clone(), written.clone(), stop_rx.clone());
        tokio::spawn(async move {
            let mut offset = 0u64;
            let mut buf = vec![0u8; CHUNK];
            loop {
                let permit = tokio::select! {
                    permit = window.acquire() => permit.context("window closed")?,
                    _ = stop_rx.wait_for(|stop| *stop) => break,
                };
                permit.forget();
                for (i, b) in buf.iter_mut().enumerate() {
                    *b = pattern_byte(offset + i as u64);
                }
                wr.write_all(&buf).await.context("write failed: the Session closed")?;
                wr.flush().await.context("flush failed: the Session closed")?;
                offset += CHUNK as u64;
                written.store(offset, Ordering::Relaxed);
            }
            total_tx.send_replace(Some(offset));
            anyhow::Ok(offset)
        })
    };

    let mut reader = {
        let (window, written, mut total_rx) = (window.clone(), written.clone(), total_rx.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * CHUNK];
            let (mut read, mut chunk_bytes, mut longest_gap) = (0u64, 0usize, Duration::ZERO);
            // The gap and its deadline run from the last successful read, so the total's arrival cannot restart them.
            let mut last_read = Instant::now();
            loop {
                let total = *total_rx.borrow();
                if total.is_some_and(|t| read >= t) {
                    break;
                }
                let deadline = tokio::time::Instant::from_std(last_read + MAX_READ_GAP);
                let n = tokio::select! {
                    n = tokio::time::timeout_at(deadline, rd.read(&mut buf)) => n
                        .with_context(|| {
                            format!(
                                "no echoed data for {MAX_READ_GAP:?}: stalled after {read} bytes read ({} written)",
                                written.load(Ordering::Relaxed)
                            )
                        })?
                        .context("read failed: the Session closed")?,
                    changed = total_rx.changed(), if total.is_none() => {
                        changed.context("the writer ended without publishing a total")?;
                        continue;
                    }
                };
                anyhow::ensure!(n > 0, "the Session ended after {read} bytes");
                longest_gap = longest_gap.max(last_read.elapsed());
                last_read = Instant::now();
                for (i, b) in buf[..n].iter().enumerate() {
                    anyhow::ensure!(
                        *b == pattern_byte(read + i as u64),
                        "echo corrupted at offset {}",
                        read + i as u64
                    );
                }
                let before = read / (1024 * CHUNK as u64);
                read += n as u64;
                if read / (1024 * CHUNK as u64) != before {
                    tracing::info!(read, "echo progress");
                }
                chunk_bytes += n;
                window.add_permits(chunk_bytes / CHUNK);
                chunk_bytes %= CHUNK;
            }
            anyhow::Ok(TransferStats { read, longest_gap })
        })
    };

    let started = Instant::now();
    // Both tasks are awaited so that either one failing ends the run; a bare `try_join!` over the
    // handles would wait forever on the writer once the reader has given up.
    let transfer = async {
        let writer = async { (&mut writer).await.context("writer task panicked")? };
        let reader = async { (&mut reader).await.context("reader task panicked")? };
        tokio::try_join!(writer, reader)
    };
    let outcome = tokio::time::timeout(TRANSFER_BUDGET, transfer).await;
    let elapsed = started.elapsed();
    writer.abort();
    reader.abort();
    for handle in [&sampler, &observer, &driver] {
        handle.abort();
    }
    let samples: Vec<Sample> = samples.lock().unwrap().clone();
    let seen: Milestones = seen.lock().unwrap().clone();
    let baselines: Baselines = baselines.lock().unwrap().clone();
    let stopped: Option<Instant> = *stopped.lock().unwrap();
    let at = |i: Option<Instant>| i.map(|i| format!("{:.1}s", i.saturating_duration_since(run_start).as_secs_f64()));
    let blocks = share_lag_blocks(&samples, &seen, &baselines)?;
    let stills = standstills(&samples, &seen, &baselines, stopped)?;
    let longest_gap = |cycle: u32| {
        stills
            .iter()
            .filter(|s| s.cycle == cycle)
            .map(|s| s.length)
            .max()
            .map(|d| d.as_secs_f64())
    };
    let gaps: Vec<_> = (1..=SSA_BATCH as u32 + 1).map(|n| (n, longest_gap(n))).collect();
    let longest_false = stills
        .iter()
        .filter(|s| s.blocks > 0.0 && s.shares >= 2.0)
        .map(|s| (s.cycle, s.length.as_secs_f64()))
        .max_by(|a, b| a.1.total_cmp(&b.1));
    let runs = surplus_runs(&samples, &seen, SSA_BATCH as u32);
    let last = samples.last().copied();
    let diagnostics = format!(
        "after {elapsed:?}; this run: share_lag blocks (at, n, front cycle, false stall)={:?}, surplus={:?} \
         useful={:?}, longest surplus run per cycle={runs:?}, longest egress gap per cycle={gaps:?}, longest stretch \
         with blocks and shares but no egress={longest_false:?}; per cycle (requested, funded, recovered)={:?}",
        blocks
            .iter()
            .map(|(t, n, f, bad)| (at(Some(*t)), *n, *f, *bad))
            .collect::<Vec<_>>(),
        last.map(|s| s.surplus),
        last.map(|s| s.useful),
        (1..=SSA_BATCH as u32 + 1)
            .map(|n| (
                n,
                at(requested_at(&seen, n)),
                at(funded_at(&seen, n)),
                at(recovered_at(&seen, n))
            ))
            .collect::<Vec<_>>(),
    );
    let (written_total, stats) = match outcome {
        Ok(Ok(done)) => done,
        Ok(Err(error)) => return Err(error.context(format!("transfer failed {diagnostics}"))),
        Err(_) => anyhow::bail!("transfer did not finish in {TRANSFER_BUDGET:?}: {diagnostics}"),
    };
    tracing::info!(?stats, "transfer finished {diagnostics}");

    // ── 5. Integrity ────────────────────────────────────────────────────────
    assert_eq!(stats.read, written_total, "reader did not read everything back");
    assert!(
        stats.longest_gap < MAX_READ_GAP,
        "service paused for {:?} between echoed reads",
        stats.longest_gap
    );

    // ── 4. Rollover, from the Exit's event order ────────────────────────────
    let recovered: Vec<u32> = seen
        .iter()
        .filter_map(|(m, _)| match m {
            PixMilestone::Recovered(id) => Some(id.ssa_index().get()),
            _ => None,
        })
        .collect();
    assert_eq!(
        recovered,
        (1..=recovered.len() as u32).collect::<Vec<_>>(),
        "cycles must recover in order; {diagnostics}"
    );
    let last_recovered = recovered_at(&seen, SSA_BATCH as u32).context("the batch's last SSA never recovered")?;
    let successor_requested =
        requested_at(&seen, SSA_BATCH as u32 + 1).context("the successor batch was never requested")?;
    anyhow::ensure!(
        successor_requested < last_recovered,
        "the successor batch was requested only after the batch's last SSA recovered; {diagnostics}"
    );

    // ── 1. Liveness: credit pacing is fine, standing still is not ───────────
    let stalled: Vec<_> = stills.iter().filter(|s| s.length >= GAP || s.false_stall()).collect();
    assert!(
        stalled.is_empty(),
        "egress stood still inside a funded cycle for {GAP:?}, or for {FALSE_STALL:?} with blocks and returned \
         shares: {stalled:?}; {diagnostics}"
    );
    let repeated: Vec<_> = repeated_blocks(&samples, &seen)
        .into_iter()
        .map(|(t, n)| (at(Some(t)), n))
        .collect();
    assert!(
        repeated.is_empty(),
        "the gate parked on share_lag again with nothing to reopen it since (at, n): {repeated:?}; {diagnostics}"
    );
    let failed = metric(&metrics_text()?, "hopr_pix_cycles_total", "event", "failed")
        - metric(&before, "hopr_pix_cycles_total", "event", "failed");
    assert_eq!(failed, 0.0, "{failed} PIX cycle(s) failed");

    // ── 2. Per-cycle bounds, from the supervisor's histograms ───────────────
    let slack = SupervisorConfig::default().max_served_without_progress;
    // A final sample, so that a cycle finalized after the sampler's last wake is counted.
    let last = sample(&metrics_text()?, &before);
    let finalized = finalized_cycles(&[samples.as_slice(), &[last]].concat(), params.target_useful_shares())?;
    anyhow::ensure!(
        finalized.len() >= SSA_BATCH,
        "only {} cycles finalized: {diagnostics}",
        finalized.len()
    );
    let mut total_bound = cycle_packets + slack;
    let mut table = Vec::new();
    for (i, (egress, accepted)) in finalized.iter().enumerate() {
        let earned =
            (accepted * params.emitted_shares_per_poly() as u64 / params.shares_per_poly() as u64).min(cycle_packets);
        let bound = earned + slack + BOUND_TOL;
        table.push((i + 1, *egress, *accepted, bound));
        assert!(
            *egress <= bound && *egress <= cycle_packets + slack + BOUND_TOL,
            "cycle {} served {egress} packets for {accepted} accepted shares (bound {bound}, quota {cycle_packets} + \
             slack {slack}): {table:?}; {diagnostics}",
            i + 1
        );
        total_bound += bound;
    }
    tracing::info!(?table, "per-cycle (cycle, egress, accepted shares, bound)");
    // Entry side: what the reader got back cannot exceed what every cycle that held the front could be served.
    let read_packets = stats.read / CHUNK as u64;
    assert!(
        read_packets <= total_bound,
        "the reader got {read_packets} packets back, more than the cycles' bounds allow ({total_bound}); {diagnostics}"
    );

    // ── 3. Every cycle crossed a surplus run at the stock window ────────────
    assert!(
        runs.iter().all(|r| *r >= MIN_SURPLUS_RUN),
        "a cycle had no contiguous surplus-only run of {MIN_SURPLUS_RUN} shares: {diagnostics}"
    );

    Ok(())
}
