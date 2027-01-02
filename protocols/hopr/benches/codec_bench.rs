#[path = "../src/utils.rs"]
mod utils;

use std::sync::Arc;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use hopr_api::types::{
    crypto::prelude::*,
    crypto_random::Randomizable,
    internal::{
        path::ValidatedPath,
        prelude::{HoprPseudonym, VerifiedAcknowledgement},
        routing::ResolvedTransportRouting,
    },
};
use hopr_chain_connector::{
    HoprBlockchainSafeConnector,
    testing::{BlokliTestClient, StaticState},
};
use hopr_crypto_packet::{HoprPixSpec, prelude::HoprPacket};
use hopr_protocol_hopr::{
    HoprCodecConfig, HoprDecoder, HoprEncoder, MemorySurbStore, PacketDecoder, PacketEncoder, SurbStoreConfig,
};
use hopr_protocol_pix::SsaGeneratorConfig;
use hopr_ticket_manager::{HoprTicketFactory, RedbStore};

use crate::utils::{Node, PEERS, create_blokli_client, create_node};

type TestEncoder = HoprEncoder<
    Arc<HoprBlockchainSafeConnector<BlokliTestClient<StaticState>>>,
    Arc<hopr_protocol_pix::SsaShareGenerator<HoprPixSpec>>,
    MemorySurbStore,
    HoprTicketFactory<RedbStore>,
>;

type TestDecoder = HoprDecoder<
    Arc<HoprBlockchainSafeConnector<BlokliTestClient<StaticState>>>,
    MemorySurbStore,
    HoprTicketFactory<RedbStore>,
>;

pub fn create_encoder(sender: &Node) -> TestEncoder {
    HoprEncoder::new(
        sender.chain_key.clone(),
        sender.chain_api.clone(),
        MemorySurbStore::new(SurbStoreConfig::default()),
        HoprTicketFactory::new(RedbStore::new_temp().unwrap()),
        Hash::default(),
        Arc::new(hopr_protocol_pix::SsaShareGenerator::new(SsaGeneratorConfig::default())),
        HoprCodecConfig::default(),
    )
}

pub fn create_decoder(receiver: &Node) -> TestDecoder {
    HoprDecoder::new(
        (receiver.offchain_key.clone(), receiver.chain_key.clone()),
        receiver.chain_api.clone(),
        MemorySurbStore::new(SurbStoreConfig::default()),
        HoprTicketFactory::new(RedbStore::new_temp().unwrap()),
        Hash::default(),
        HoprCodecConfig {
            min_incoming_ticket_value: hopr_api::types::primitive::balance::HoprBalance::zero(),
            ..Default::default()
        },
        Arc::new(hopr_protocol_hopr::UnackedValueLedger::new(
            std::time::Duration::from_secs(30),
        )),
    )
}

/// Pairs of (hops, surb_count) to benchmark.
#[cfg(feature = "all-benchmarks")]
const PACKET_BENCHMARK: &[(usize, usize)] = &[
    (0, 0), // 0-hop 0 SURBs = used for packet acknowledgements
    (1, 1), // 1-hop 1 SURB = common GnosisVPN use-case
    (1, 2), // 1-hop 2 SURBs = GnosisVPN use-case with asymmetric traffic (non-TCP)
    (2, 1), // 2-hop 1 SURB = common GnosisVPN use-case
    (2, 2), // 2-hop 2 SURBs = GnosisVPN use-case with asymmetric traffic (non-TCP)
    (3, 1), // 3-hop 1 SURB = common GnosisVPN use-case
    (3, 2), // 3-hop 2 SURBs = GnosisVPN use-case with asymmetric traffic (non-TCP)
];
#[cfg(not(feature = "all-benchmarks"))]
const PACKET_BENCHMARK: &[(usize, usize)] = &[
    (3, 2), // 3-hop 2 SURBs = worst case
];

fn hopr_encoder_bench(c: &mut Criterion) {
    let blokli_client = create_blokli_client().unwrap();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let sender = runtime.block_on(async { create_node(0, &blokli_client).await.unwrap() });

    let mut group = c.benchmark_group("hopr_encoder");
    group.throughput(Throughput::Elements(1));

    for &(hops, rps) in PACKET_BENCHMARK {
        let path = runtime
            .block_on(async {
                ValidatedPath::new(
                    PEERS[0].0.public().to_address(),
                    PEERS[1..]
                        .iter()
                        .map(|p| p.0.public().to_address())
                        .take(hops + 1)
                        .collect::<Vec<_>>(),
                    &sender.chain_api.as_path_resolver(),
                )
                .await
            })
            .unwrap();

        let return_path = runtime.block_on(async {
            ValidatedPath::new(
                PEERS[4].0.public().to_address(),
                PEERS[0..=3]
                    .iter()
                    .rev()
                    .map(|p| p.0.public().to_address())
                    .take(hops + 1)
                    .collect::<Vec<_>>(),
                &sender.chain_api.as_path_resolver(),
            )
            .await
            .unwrap()
        });

        let routing = ResolvedTransportRouting::Forward {
            pseudonym: HoprPseudonym::random(),
            forward_path: path.clone(),
            return_paths: (0..rps).map(|_| return_path.clone()).collect::<Vec<_>>(),
        };

        let mut data = vec![0_u8; HoprPacket::max_message_with_surbs(rps)];
        hopr_api::types::crypto_random::random_fill(&mut data);

        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{}hop_{}surbs_{}b", hops, rps, data.len())),
            &routing,
            |b, routing| {
                // The encoder is built once, as a node builds it once: it owns a SURB store, a
                // ticket factory backed by a redb file and a memoizing key expander, none of
                // which a per-iteration rebuild would let warm up.
                let encoder = create_encoder(&sender);
                b.iter_batched(
                    || (data.clone(), routing.clone()),
                    |(data, routing)| encoder.encode_packet(data, routing, None, None).unwrap(),
                    BatchSize::SmallInput,
                )
            },
        );
    }

    let ack_recipient = *PEERS[1].1.public();
    {
        let num_acks = 10;
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("ack_batch_{num_acks}")),
            &num_acks,
            |b, num_acks| {
                let acks = (0..*num_acks)
                    .map(|_| VerifiedAcknowledgement::random(&PEERS[0].1))
                    .collect::<Vec<_>>();
                let encoder = create_encoder(&sender);
                b.iter_batched(
                    || acks.clone(),
                    |acks| encoder.encode_acknowledgements(&acks, &ack_recipient).unwrap(),
                    BatchSize::SmallInput,
                )
            },
        );
    }
}

fn hopr_decoder_bench(c: &mut Criterion) {
    let blokli_client = create_blokli_client().unwrap();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (sender, relay, recipient) = runtime.block_on(async {
        (
            create_node(0, &blokli_client).await.unwrap(),
            create_node(1, &blokli_client).await.unwrap(),
            create_node(2, &blokli_client).await.unwrap(),
        )
    });

    let data = hopr_api::types::crypto_random::random_bytes::<1024>();

    let mut group = c.benchmark_group("hopr_decoder");
    group.throughput(Throughput::Elements(1));

    let path = runtime
        .block_on(async {
            ValidatedPath::new(
                PEERS[0].0.public().to_address(),
                PEERS[1..=2]
                    .iter()
                    .map(|p| p.0.public().to_address())
                    .collect::<Vec<_>>(),
                &sender.chain_api.as_path_resolver(),
            )
            .await
        })
        .unwrap();

    let routing = ResolvedTransportRouting::Forward {
        pseudonym: HoprPseudonym::random(),
        forward_path: path.clone(),
        return_paths: vec![],
    };

    let encoder = create_encoder(&sender);
    let relay_packet = encoder.encode_packet(data, routing.clone(), None, None).unwrap();
    let ack_packet = {
        let acks = (0..10)
            .map(|_| VerifiedAcknowledgement::random(&PEERS[0].1))
            .collect::<Vec<_>>();
        encoder.encode_acknowledgements(&acks, PEERS[1].1.public()).unwrap()
    };

    let prev_hop: PeerId = PEERS[0].1.public().into();
    group.bench_with_input("relay", &relay_packet, |b, packet| {
        b.iter_batched(
            || (create_decoder(&relay), packet.data.clone()),
            |(decoder, data)| decoder.decode(prev_hop, data),
            BatchSize::PerIteration,
        )
    });

    let prev_hop: PeerId = PEERS[0].1.public().into();
    group.bench_with_input("ack_recipient", &ack_packet, |b, packet| {
        b.iter_batched(
            || (create_decoder(&relay), packet.data.clone()),
            |(decoder, data)| decoder.decode(prev_hop, data),
            BatchSize::PerIteration,
        )
    });

    let decoder = create_decoder(&relay);
    let final_packet = decoder.decode(prev_hop, relay_packet.data.clone()).unwrap();

    let prev_hop: PeerId = PEERS[1].1.public().into();
    group.bench_with_input("recipient", &final_packet, |b, packet| {
        b.iter_batched(
            || {
                (
                    create_decoder(&recipient),
                    packet.try_as_forwarded_ref().unwrap().data.clone(),
                )
            },
            |(decoder, data)| decoder.decode(prev_hop, data),
            BatchSize::PerIteration,
        )
    });

    // A replay that has been seen before costs the shared-secret derivation plus a hash and two bit checks: the tag
    // is checked as soon as the secret exists, before the header MAC, payload permutation and message parse.
    // Compare against `relay` above, which is the same packet decoded from scratch: the difference is what the
    // drop avoids.
    let relay_prev_hop: PeerId = PEERS[0].1.public().into();
    let replayed = {
        let decoder = create_decoder(&relay);
        decoder
            .decode(relay_prev_hop, relay_packet.data.clone())
            .expect("the first decode must succeed");
        (decoder, relay_packet.data.clone())
    };
    group.bench_with_input("relay_replay", &replayed, |b, (decoder, data)| {
        b.iter(|| decoder.decode(relay_prev_hop, data.clone()))
    });

    // A fresh packet (new encoder, so a new packet tag) whose ticket carries an index the decoder has already
    // accepted: it passes the replay filter and is refused by the ticket index check.
    let repeated_index_decoder = create_decoder(&relay);
    repeated_index_decoder
        .decode(relay_prev_hop, relay_packet.data.clone())
        .expect("the first decode must succeed");
    group.bench_function("relay_repeated_index", |b| {
        b.iter_batched(
            || {
                create_encoder(&sender)
                    .encode_packet(data, routing.clone(), None, None)
                    .unwrap()
                    .data
            },
            |packet| repeated_index_decoder.decode(relay_prev_hop, packet),
            BatchSize::PerIteration,
        )
    });
}

criterion_group!(benches, hopr_encoder_bench, hopr_decoder_bench);
criterion_main!(benches);
