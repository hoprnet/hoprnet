use std::time::SystemTime;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use hopr_crypto_packet::prelude::validate_unacknowledged_ticket;
use hopr_types::{crypto::prelude::*, internal::prelude::*, primitive::prelude::HoprBalance};

// Avoid musl's default allocator due to degraded performance
//
// https://nickb.dev/blog/default-musl-allocator-considered-harmful-to-performance
#[cfg(all(feature = "allocator-mimalloc", feature = "allocator-jemalloc"))]
compile_error!("feature \"allocator-jemalloc\" and feature \"allocator-mimalloc\" cannot be enabled at the same time");
#[cfg(all(target_os = "linux", feature = "allocator-mimalloc"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
#[cfg(all(target_os = "linux", feature = "allocator-jemalloc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const SAMPLE_SIZE: usize = 100_000;

pub fn validate_ticket_bench(c: &mut Criterion) {
    let source = ChainKeypair::random();
    let dest = ChainKeypair::random();

    let channel = ChannelEntry::builder()
        .between(&source, &dest)
        .balance(HoprBalance::new_base(1000))
        .ticket_index(1)
        .status(ChannelStatus::Open)
        .epoch(1)
        .build()
        .unwrap();

    let ticket = TicketBuilder::default()
        .counterparty(dest.public().to_address())
        .balance(HoprBalance::new_base(100))
        .index(1)
        .eth_challenge(Default::default())
        .win_prob(WinningProbability::ALWAYS)
        .channel_epoch(1)
        .build_signed(&source, &Hash::default())
        .unwrap();

    let now = SystemTime::now();
    let min_incoming_ticket_value = HoprBalance::new_base(1);
    let mut group = c.benchmark_group("validate_ticket_bench");
    group.sample_size(SAMPLE_SIZE);
    group.throughput(Throughput::Elements(1));
    group.bench_function("validate_unack_ticket", |b| {
        b.iter(|| {
            validate_unacknowledged_ticket(
                ticket.leak(),
                &channel,
                HoprBalance::new_base(10),
                min_incoming_ticket_value,
                WinningProbability::ALWAYS,
                1,
                HoprBalance::new_base(200),
                &Default::default(),
                now,
            )
            .unwrap();
        })
    });
}

criterion_group!(benches, validate_ticket_bench);
criterion_main!(benches);
