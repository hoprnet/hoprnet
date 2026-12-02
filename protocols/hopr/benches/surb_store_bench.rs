//! Cost of the SURB store's set-aside handling: the one-pass `set_aside_relayer` over every ring (corroborated and
//! not), and the per-pop check of the ring's marks.
//!
//! SURBs are real [`HoprSurb`] values built from their wire layout, with two-hop return paths, spread evenly over `k`
//! first relayers, half of them carrying a PIX share.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use hopr_api::types::{
    crypto::crypto_traits::Randomizable,
    internal::{prelude::HoprPseudonym, routing::SurbMatcher},
    primitive::prelude::BytesRepresentable,
};
use hopr_crypto_packet::{prelude::*, sphinx::prelude::SphinxHeaderSpec};
use hopr_protocol_hopr::{MemorySurbStore, SetAsideOutcome, SurbStore, SurbStoreConfig};

const TWO_HOP: u8 = 2;
/// Pops per measured iteration of the `pop_*` scenarios.
const POPS: usize = 10_000;
/// SURBs per `insert_surbs` batch.
const BATCH: usize = 1_000;

/// Wire-layout templates, one per first relayer: `[share-less, share-bearing]`.
struct Templates(Vec<[Vec<u8>; 2]>);

impl Templates {
    fn new(k: usize) -> Self {
        let share_at = HoprSurb::SIZE - 1 - HoprEncryptedPartialSsaShare::SIZE;
        Self(
            (0..k)
                .map(|r| {
                    let relayer = HoprKeyIdent::from(r as u32 + 1);
                    let mut plain = vec![0u8; HoprSurb::SIZE];
                    plain[..HoprSphinxHeaderSpec::KEY_ID_SIZE.get()].copy_from_slice(relayer.as_ref());
                    plain[HoprSurb::SIZE - HoprSphinxHeaderSpec::SURB_RECEIVER_DATA_SIZE] = TWO_HOP;
                    let mut share = plain.clone();
                    // The SSA index (non-zero) marks a share-bearing SURB; the store reads nothing else of it.
                    share[share_at..share_at + 4].copy_from_slice(&1u32.to_be_bytes());
                    [plain, share]
                })
                .collect(),
        )
    }

    fn surb(&self, relayer: usize, share: bool) -> HoprSurb {
        let surb = HoprSurb::try_from(self.0[relayer][usize::from(share)].as_slice()).expect("valid SURB layout");
        assert_eq!(HoprKeyIdent::from(relayer as u32 + 1), surb.first_relayer);
        surb
    }
}

/// SURBs number `first..first + n`, spread evenly over the first `k` relayers (round robin), alternating share-less /
/// share-bearing every `k` entries so that each relayer has both kinds.
fn make_surbs(t: &Templates, k: usize, first: usize, n: usize) -> Vec<(HoprSurbId, HoprSurb)> {
    (first..first + n)
        .map(|i| {
            let id = (i as u64).to_be_bytes();
            (id, t.surb(i % k, (i / k) % 2 == 1))
        })
        .collect()
}

fn fill(store: &MemorySurbStore, pseudonym: HoprPseudonym, t: &Templates, k: usize, n: usize) {
    store.admit(&pseudonym, n);
    let mut sent = 0;
    while sent < n {
        let m = BATCH.min(n - sent);
        let out = store.insert_surbs(pseudonym, make_surbs(t, k, sent, m));
        assert_eq!(0, out.evicted, "ring too small for the fixture");
        sent += m;
    }
    assert_eq!(
        Some(n),
        store
            .tier_lens(&pseudonym)
            .zip(store.held_lens(&pseudonym))
            .map(|((s, p), (hs, hp))| s + p + hs + hp),
        "fixture: unexpected ring content"
    );
}

fn build_store(sessions: usize, n: usize, k: usize, t: &Templates) -> (MemorySurbStore, Vec<HoprPseudonym>) {
    let store = MemorySurbStore::new(SurbStoreConfig::default());
    let pseudonyms: Vec<_> = (0..sessions).map(|_| HoprPseudonym::random()).collect();
    for p in &pseudonyms {
        fill(&store, *p, t, k, n);
    }
    assert_eq!(sessions * n, store.surbs_held(), "fixture: unexpected store content");
    (store, pseudonyms)
}

fn purge_bench(c: &mut Criterion) {
    let entry = size_of::<(HoprSurbId, HoprSurb)>();
    eprintln!("size_of::<(HoprSurbId, HoprSurb)>() = {entry} bytes");

    let mut group = c.benchmark_group("purge");
    // (label, sessions, SURBs per session, k relayers, sample size)
    let cases: [(&str, usize, usize, usize, usize); 4] = [
        ("1x7000_k7", 1, 7_000, 7, 50),
        ("1x20000_k3", 1, 20_000, 3, 50),
        ("100x7000_k7", 100, 7_000, 7, 10),
        ("100x20000_k3", 100, 20_000, 3, 10),
    ];
    for (label, sessions, n, k, samples) in cases {
        let total = sessions * n;
        let gib = (total * entry) as f64 / (1u64 << 30) as f64;
        eprintln!("{label}: {total} SURBs, ~{gib:.2} GiB of entries");
        if gib > 4.0 {
            eprintln!("{label}: skipped, needs more than 4 GiB");
            continue;
        }
        let t = Templates::new(k);
        group.sample_size(samples);
        // `set_aside_relayer`, one pass: corroborated (relayer 2 answers, so the SURBs of relayer 1 are purged) and
        // uncorroborated (nobody who holds SURBs answers: every ring is scanned, nothing is removed or marked).
        // The store is built on the first run of the closure, so a filtered run of other benchmarks builds none.
        {
            let mut fixture = None;
            let none = HashSet::from([HoprKeyIdent::from(9_999u32)]);
            let relayer = HoprKeyIdent::from(1u32);
            group.bench_function(format!("{label}/set_aside_uncorroborated"), |b| {
                let (store, _) = fixture.get_or_insert_with(|| {
                    let (store, pseudonyms) = build_store(sessions, n, k, &t);
                    let outcome = store.set_aside_relayer(&relayer, &none);
                    assert_eq!(SetAsideOutcome::Uncorroborated { stock_rings: sessions }, outcome);
                    assert_eq!(0, store.silenced_relayer_count());
                    (store, pseudonyms)
                });
                // Nothing is marked, so every pass finds the same.
                b.iter(|| store.set_aside_relayer(&relayer, &none))
            });
        }
        // The hold: a hold pass moves the relayer's SURBs aside, taking it back puts them back at the places their
        // arrival gives them, giving it up drops them.
        group.bench_function(format!("{label}/hold_pass"), |b| {
            b.iter_batched(
                || build_store(sessions, n, k, &t),
                |(store, pseudonyms)| {
                    let answering = HashSet::from([HoprKeyIdent::from(2u32)]);
                    let outcome = store.hold_relayer_aside(&HoprKeyIdent::from(1u32), &answering);
                    (outcome, store, pseudonyms)
                },
                BatchSize::PerIteration,
            )
        });
        let held_store = || {
            let (store, pseudonyms) = build_store(sessions, n, k, &t);
            let answering = HashSet::from([HoprKeyIdent::from(2u32)]);
            let outcome = store.hold_relayer_aside(&HoprKeyIdent::from(1u32), &answering);
            assert!(matches!(outcome, SetAsideOutcome::SetAside { marked_rings, .. } if marked_rings == sessions));
            (store, pseudonyms)
        };
        group.bench_function(format!("{label}/take_back"), |b| {
            b.iter_batched(
                held_store,
                |(store, pseudonyms)| {
                    let returned = store.unsilence_relayer(&HoprKeyIdent::from(1u32));
                    (returned, store, pseudonyms)
                },
                BatchSize::PerIteration,
            )
        });
        group.bench_function(format!("{label}/give_up"), |b| {
            b.iter_batched(
                held_store,
                |(store, pseudonyms)| {
                    let answering = HashSet::from([HoprKeyIdent::from(2u32)]);
                    let outcome = store.set_aside_relayer(&HoprKeyIdent::from(1u32), &answering);
                    (outcome, store, pseudonyms)
                },
                BatchSize::PerIteration,
            )
        });
        // The purged count is reported once, from the first run.
        let mut reported = false;
        group.bench_function(format!("{label}/set_aside_corroborated"), |b| {
            b.iter_batched(
                || build_store(sessions, n, k, &t),
                |(store, pseudonyms)| {
                    let answering = HashSet::from([HoprKeyIdent::from(2u32)]);
                    let outcome = store.set_aside_relayer(&HoprKeyIdent::from(1u32), &answering);
                    if !std::mem::replace(&mut reported, true) {
                        let SetAsideOutcome::SetAside { purged, .. } = &outcome else {
                            panic!("fixture: the rings are corroborated");
                        };
                        let purged: usize = purged.iter().map(|(_, d)| d.shares + d.plain).sum();
                        eprintln!("{label}: purged {purged} of {total} SURBs");
                    }
                    (outcome, store, pseudonyms)
                },
                BatchSize::PerIteration,
            )
        });
    }
    group.finish();
}

/// Marks the (still small) ring of `pseudonym` for relayer number `dead` (key id `dead`), with relayer number `alive`
/// answering (held when `hold`, else refused), and leaves it empty.
fn mark_ring(
    store: &MemorySurbStore,
    pseudonym: HoprPseudonym,
    n: usize,
    dead: usize,
    alive: usize,
    t: &Templates,
    hold: bool,
) {
    store.admit(&pseudonym, n);
    let first = 1_000_000;
    let batch = vec![
        ((first as u64).to_be_bytes(), t.surb(dead - 1, false)),
        ((first as u64 + 1).to_be_bytes(), t.surb(alive - 1, false)),
    ];
    store.insert_surbs(pseudonym, batch);
    let answering = HashSet::from([HoprKeyIdent::from(alive as u32)]);
    let relayer = HoprKeyIdent::from(dead as u32);
    let outcome = if hold {
        store.hold_relayer_aside(&relayer, &answering)
    } else {
        store.set_aside_relayer(&relayer, &answering)
    };
    assert!(
        matches!(outcome, SetAsideOutcome::SetAside { marked_rings: 1, .. }),
        "{outcome:?}"
    );
    assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_some());
    if hold {
        // The held SURB of the relayer is what is left; a last-resort pop takes it, and the ring is empty.
        assert!(store.find_surb(SurbMatcher::Pseudonym(pseudonym)).is_some());
    }
    assert_eq!(Some(0), store.tier_lens(&pseudonym).map(|(s, p)| s + p));
    assert_eq!(Some(0), store.held_lens(&pseudonym).map(|(s, p)| s + p));
}

/// Time of `POPS` successful pops from the single ring of `store`.
fn pop_bench_case(c: &mut Criterion, name: &str, silence_other: bool, lazy: bool, hold: bool) {
    let (n, k) = (20_000usize, 3usize);
    // One relayer more than the fill uses: `pop_other_silenced` marks it, so none of what is popped is refused.
    let t = Templates::new(k + 1);
    let mut group = c.benchmark_group(name);
    group.sample_size(30);
    group.throughput(criterion::Throughput::Elements(POPS as u64));
    group.bench_function(format!("{POPS}_pops_of_{n}_k{k}"), |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let store = MemorySurbStore::new(SurbStoreConfig::default());
                let pseudonym = HoprPseudonym::random();
                if silence_other {
                    // A relayer that is set aside in the ring but has no SURB in the fill (the held case needs one for
                    // its held set): the pop pays the lookup of the ring's marks for every SURB, none is refused.
                    mark_ring(&store, pseudonym, n, if hold { 3 } else { k + 1 }, 2, &t, hold);
                }
                if lazy {
                    // Marked while the ring holds only a few SURBs: everything inserted below through relayer 1 is
                    // refused at pop time.
                    mark_ring(&store, pseudonym, n, 1, 2, &t, false);
                }
                fill(&store, pseudonym, &t, k, n);
                let start = Instant::now();
                for _ in 0..POPS {
                    let found = store.find_surb(SurbMatcher::Pseudonym(pseudonym));
                    std::hint::black_box(&found);
                    assert!(found.is_some(), "ring ran dry");
                }
                total += start.elapsed();
                if silence_other && !hold {
                    assert_eq!(
                        0,
                        store.take_discarded_surbs(&pseudonym).total(),
                        "the pops refused SURBs"
                    );
                }
            }
            total
        })
    });
    group.finish();
}

fn pop_benches(c: &mut Criterion) {
    pop_bench_case(c, "pop_baseline", false, false, false);
    pop_bench_case(c, "pop_other_silenced", true, false, false);
    pop_bench_case(c, "pop_lazy_refusal", false, true, false);
    // A relayer held in the ring: a third of what is pushed goes to the held set, the pops are served by the tiers.
    pop_bench_case(c, "pop_with_held", true, false, true);
}

criterion_group!(benches, purge_bench, pop_benches);
criterion_main!(benches);
