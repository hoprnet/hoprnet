//! High-throughput PIX Exit regression (hoprnet#8380): gate pressure and SSA rollover.
//!
//! One 1-hop Session at 256 polynomials x (64 threshold + 16 surplus) shares per SSA (20 480 packets
//! per cycle), `ssas_per_request = 3`, driven by a pipelined writer/reader pair so far more than the
//! stock 2048-packet window is outstanding. Observes:
//!
//!  1. no false gate pressure: the funded gate never parks on `share_lag` (`hopr_pix_gate_blocks_total`);
//!  2. rollover: cycles recover in order, the successor batch is requested and the echoed stream does not stall;
//!  3. integrity: every byte written is read back intact.

use std::{
    sync::{
        Arc,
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
            establish_pix_session_with_capabilities, spawn_exit_pix_driver,
        },
    },
};
use serial_test::serial;
use tokio::sync::Semaphore;

const POLYS: u16 = 256;
const SHARES: u8 = 64;
const SURPLUS: u8 = 16;
const SSA_BATCH: usize = 3;

/// Cycles whose recovery the test waits for: one whole batch.
const CYCLES: usize = SSA_BATCH;

/// Echo chunk size: one share's worth of payload.
const CHUNK: usize = PIX_QUOTA_BYTES_PER_SHARE as usize;

/// Chunks the writer may have in flight, well above the stock 2048-packet gate window.
const WINDOW_CHUNKS: usize = 2560;

/// Longest the reader may wait for the next echoed byte before the run is declared stalled.
const MAX_READ_GAP: Duration = Duration::from_secs(45);

/// Wall-clock budget for the whole transfer.
const TRANSFER_BUDGET: Duration = Duration::from_secs(900);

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
        .sum()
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

#[rstest::rstest]
#[case(1)]
#[serial]
#[ignore = "~3.5 min: 89 MB through a saturated PIX Exit; run explicitly (see CLAUDE.md)"]
#[test_log::test(tokio::test)]
#[timeout(TEST_GLOBAL_TIMEOUT * 4)]
async fn saturated_pix_exit_rolls_over_ssas_without_gate_pressure(#[case] hops: usize) -> anyhow::Result<()> {
    let params = hopr_lib::PixParams::try_new(POLYS, SHARES, SURPLUS, hopr_lib::LOCAL_PIX_SUITE)
        .context("PIX params in range")?;
    let cycle_packets = params.polys_per_ssa() as u64 * params.emitted_shares_per_poly() as u64;
    let quota_per_ssa = cycle_packets * PIX_QUOTA_BYTES_PER_SHARE;
    let batch_quota = quota_per_ssa * SSA_BATCH as u64;

    // Enough for CYCLES whole cycles; the successor batch is requested well before the last recovers.
    let total_bytes = quota_per_ssa * CYCLES as u64;

    let cluster = build_pix_cluster_with_global_config(
        hops,
        IncomingSessionPixConfig {
            resume_window: IncomingSessionPixConfig::default().resume_window,
            quota_range: batch_quota..=batch_quota,
            enforce_pix: false,
            max_live_cycle_bytes: IncomingSessionPixConfig::default().max_live_cycle_bytes,
            supervision: SupervisorConfig {
                ssas_per_request: SSA_BATCH,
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

    // Before the Session exists: the first SsaRequest waits on the deposit pool for only seconds.
    let (driver, mut milestones) = spawn_exit_pix_driver(&cluster);

    let before = metrics_text()?;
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

    // ── Pipelined transfer: writer and reader tasks, bounded by a chunk window ──
    let window = Arc::new(Semaphore::new(WINDOW_CHUNKS));
    let written = Arc::new(AtomicU64::new(0));
    let (mut rd, mut wr) = session.split();

    let writer = {
        let (window, written) = (window.clone(), written.clone());
        tokio::spawn(async move {
            let mut offset = 0u64;
            let mut buf = vec![0u8; CHUNK];
            while offset < total_bytes {
                window.acquire().await.context("window closed")?.forget();
                let n = CHUNK.min((total_bytes - offset) as usize);
                for (i, b) in buf[..n].iter_mut().enumerate() {
                    *b = pattern_byte(offset + i as u64);
                }
                wr.write_all(&buf[..n])
                    .await
                    .context("write failed: the Session closed")?;
                wr.flush().await.context("flush failed: the Session closed")?;
                offset += n as u64;
                written.store(offset, Ordering::Relaxed);
            }
            anyhow::Ok(offset)
        })
    };

    let reader = {
        let (window, written) = (window.clone(), written.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * CHUNK];
            let (mut read, mut chunk_bytes, mut longest_gap) = (0u64, 0usize, Duration::ZERO);
            while read < total_bytes {
                let started = Instant::now();
                let n = tokio::time::timeout(MAX_READ_GAP, rd.read(&mut buf))
                    .await
                    .with_context(|| {
                        format!(
                            "no echoed data for {MAX_READ_GAP:?}: stalled after {read} of {total_bytes} bytes read \
                             ({} written)",
                            written.load(Ordering::Relaxed)
                        )
                    })?
                    .context("read failed: the Session closed")?;
                anyhow::ensure!(n > 0, "the Session ended after {read} of {total_bytes} bytes");
                longest_gap = longest_gap.max(started.elapsed());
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
                    tracing::info!(read, total_bytes, "echo progress");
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
        let writer = async { writer.await.context("writer task panicked")? };
        let reader = async { reader.await.context("reader task panicked")? };
        tokio::try_join!(writer, reader)
    };
    let (written_total, stats) = match tokio::time::timeout(TRANSFER_BUDGET, transfer).await {
        Ok(Ok(done)) => done,
        failure => {
            let now = metrics_text()?;
            let gate = |reason: &str| metric(&now, "hopr_pix_gate_blocks_total", "reason", reason);
            let error = match failure {
                Ok(Err(error)) => error,
                _ => anyhow::anyhow!("transfer did not finish in {TRANSFER_BUDGET:?}"),
            };
            return Err(error.context(format!(
                "transfer failed after {:?}; gate blocks: share_lag={} predeposit_exhausted={} closed={}; surplus \
                 shares={}, useful shares={}",
                started.elapsed(),
                gate("share_lag"),
                gate("predeposit_exhausted"),
                gate("closed"),
                metric(&now, "hopr_pix_shares_total", "kind", "surplus"),
                metric(&now, "hopr_pix_shares_total", "kind", "useful"),
            )));
        }
    };
    tracing::info!(elapsed = ?started.elapsed(), ?stats, "transfer finished");

    // ── 3. Integrity ────────────────────────────────────────────────────────
    assert_eq!(written_total, total_bytes, "writer did not write everything");
    assert_eq!(stats.read, total_bytes, "reader did not read everything back");
    assert!(
        stats.longest_gap < MAX_READ_GAP,
        "service paused for {:?} between echoed reads",
        stats.longest_gap
    );

    // ── 2. Rollover, from the Exit's event order ────────────────────────────
    // The last cycle's recovery can trail the last echoed byte slightly.
    let mut seen: Vec<PixMilestone> = Vec::new();
    let collect = async {
        while seen.iter().filter(|m| matches!(m, PixMilestone::Recovered(_))).count() < CYCLES {
            let (m, _) = milestones.next().await.context("PIX driver ended")?;
            seen.push(m);
        }
        anyhow::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(60), collect)
        .await
        .with_context(|| format!("fewer than {CYCLES} cycles recovered; milestones: {seen:?}"))??;
    // Anything that already arrived behind them.
    while let Ok((m, _)) = milestones.try_recv() {
        seen.push(m);
    }

    let recovered: Vec<u32> = seen
        .iter()
        .filter_map(|m| match m {
            PixMilestone::Recovered(id) => Some(id.ssa_index().get()),
            _ => None,
        })
        .collect();
    // The echo keeps cycling while the milestones drain, so more than `CYCLES` may have recovered.
    assert_eq!(
        recovered,
        (1..=recovered.len() as u32).collect::<Vec<_>>(),
        "cycles must recover in order; milestones: {seen:?}"
    );

    // The successor batch is requested once the first batch is exhausted; the stream must not stall for it
    // (checked by the read-gap limit above).
    anyhow::ensure!(
        seen.iter()
            .any(|m| matches!(m, PixMilestone::Funded(id) if id.ssa_index().get() == SSA_BATCH as u32 + 1)),
        "the successor batch was never requested; milestones: {seen:?}"
    );

    // ── 1. No false gate pressure, read off the Exit's gate counters ─────────
    let after = metrics_text()?;
    let delta =
        |name: &str, label: &str, value: &str| metric(&after, name, label, value) - metric(&before, name, label, value);
    let share_lag = delta("hopr_pix_gate_blocks_total", "reason", "share_lag");
    let surplus = delta("hopr_pix_shares_total", "kind", "surplus");
    let useful = delta("hopr_pix_shares_total", "kind", "useful");
    let failed = delta("hopr_pix_cycles_total", "event", "failed");
    tracing::info!(share_lag, surplus, useful, failed, "PIX gate and share counters");

    assert_eq!(
        share_lag, 0.0,
        "the funded gate parked on share_lag {share_lag} time(s)"
    );
    assert_eq!(failed, 0.0, "{failed} PIX cycle(s) failed");
    assert!(
        surplus > 2048.0,
        "only {surplus} surplus shares were accepted; the run did not cross the stock 2048 window"
    );

    driver.abort();
    Ok(())
}
