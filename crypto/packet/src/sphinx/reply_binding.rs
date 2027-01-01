//! Regression tests for binding a reply-flagged packet to its SURB opener.

use bimap::BiHashMap;
use hex_literal::hex;
use hopr_protocol_pix::{SsaGeneratorConfig, SsaShareGenerator};
use hopr_types::{
    crypto::prelude::*,
    crypto_random::Randomizable,
    internal::{
        prelude::*,
        routing::{HoprSenderId, HoprSurbId},
    },
    primitive::prelude::*,
};

use super::{
    packet::{MetaPacket, SimpleBiMapper},
    routing::RoutingInfo,
    shared_keys::SphinxSuite,
};
use crate::{
    HoprReplyOpener, HoprSphinxHeaderSpec, HoprSphinxSuite, PAYLOAD_SIZE_INT,
    errors::PacketError,
    expand::{DirectKeyExpander, KeyExpander},
    packet::{HoprPacket, PacketRouting},
    sphinx::errors::SphinxError,
    types::PacketSignal,
};

fn peers() -> [(ChainKeypair, OffchainKeypair); 3] {
    [
        (
            hex!("a7c486ceccf5ab53bd428888ab1543dc2667abd2d5e80aae918da8d4b503a426"),
            hex!("5eb212d4d6aa5948c4f71574d45dad43afef6d330edb873fca69d0e1b197e906"),
        ),
        (
            hex!("9a82976f7182c05126313bead5617c623b93d11f9f9691c87b1a26f869d569ed"),
            hex!("e995db483ada5174666c46bafbf3628005aca449c94ebdc0c9239c3f65d61ae0"),
        ),
        (
            hex!("ca4bdfd54a8467b5283a0216288fdca7091122479ccf3cfb147dfa59d13f3486"),
            hex!("9dec751c00f49e50fceff7114823f726a0425a68a8dc6af0e4287badfea8f4a4"),
        ),
    ]
    .map(|(p1, p2)| {
        (
            ChainKeypair::from_secret(&p1).expect("valid chain key"),
            OffchainKeypair::from_secret(&p2).expect("valid offchain key"),
        )
    })
}

fn mapper(peers: &[(ChainKeypair, OffchainKeypair); 3]) -> SimpleBiMapper<HoprSphinxSuite, HoprSphinxHeaderSpec> {
    peers
        .iter()
        .enumerate()
        .map(|(i, (_, k))| (KeyIdent::from(i as u32), *k.public()))
        .collect::<BiHashMap<_, _>>()
        .into()
}

fn mock_ticket(next: &PublicKey, path_len: usize) -> TicketBuilder {
    if path_len > 1 {
        TicketBuilder::default()
            .counterparty(next.to_address())
            .amount(U256::from(10000000000000000u128) * U256::from(path_len as u64 - 1))
            .index(1)
            .win_prob(WinningProbability::ALWAYS)
            .channel_epoch(1)
            .eth_challenge(Default::default())
    } else {
        TicketBuilder::zero_hop().counterparty(next.to_address())
    }
}

/// Mints a forward packet with a return path ending at `peers[0]`, returning the SURB id and opener.
fn mint_victim_opener(
    peers: &[(ChainKeypair, OffchainKeypair); 3],
    mapper: &SimpleBiMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
    pseudonym: &HoprPseudonym,
) -> (HoprSurbId, HoprReplyOpener) {
    let ticket = mock_ticket(peers[1].0.public(), 2);
    let forward_path = TransportPath::new(peers[1..=2].iter().map(|kp| *kp.1.public())).unwrap();
    let return_path = TransportPath::new(peers[0..=1].iter().rev().map(|kp| *kp.1.public())).unwrap();
    let ssa_gen = SsaShareGenerator::new(SsaGeneratorConfig::default());

    let (_packet, mut openers) = HoprPacket::into_outgoing(
        b"forward payload that carries a SURB",
        pseudonym,
        PacketRouting::ForwardPath {
            forward_path,
            return_paths: vec![return_path],
            generation: 0,
        },
        &peers[0].0,
        ticket,
        mapper,
        &DirectKeyExpander,
        &Hash::default(),
        &ssa_gen,
        PacketSignal::OutOfSurbs,
    )
    .expect("forward packet with SURB should build");
    assert_eq!(openers.len(), 1, "expected exactly one opener");
    (openers[0].0, openers.pop().unwrap())
}

struct XorShift(u64);
impl XorShift {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            *b = (x >> 24) as u8;
        }
    }
}

/// Builds a 0-hop forward packet to `victim` with the reply flag, the victim SURB's sender id and a random
/// payload. Its header MAC verifies under the victim's key, but its alpha is not bound to the SURB.
fn forge_reply_probe(
    mapper: &SimpleBiMapper<HoprSphinxSuite, HoprSphinxHeaderSpec>,
    victim_pubkey: &OffchainPublicKey,
    victim_sid: &HoprSenderId,
    rng: &mut XorShift,
) -> Vec<u8> {
    let expanded = DirectKeyExpander
        .expand_path(&[*victim_pubkey])
        .expect("expand victim key");
    let sk = HoprSphinxSuite::new_shared_keys_expanded(&expanded).expect("shared keys for probe");
    let key_id = mapper.map_key_to_id(victim_pubkey).expect("victim key id");
    let routing = RoutingInfo::<HoprSphinxHeaderSpec>::new(&[key_id], &sk.secrets, &[], victim_sid, true, false)
        .expect("forged routing info");

    let meta_len = MetaPacket::<HoprSphinxSuite, HoprSphinxHeaderSpec, PAYLOAD_SIZE_INT>::PACKET_LEN;
    let mut wire = vec![0u8; HoprPacket::SIZE];
    let a: &[u8] = sk.alpha.as_ref();
    let r: &[u8] = routing.as_ref();
    wire[..a.len()].copy_from_slice(a);
    wire[a.len()..a.len() + r.len()].copy_from_slice(r);
    rng.fill(&mut wire[a.len() + r.len()..meta_len]);
    wire
}

fn is_accepted_final(p: &HoprPacket) -> bool {
    matches!(p, HoprPacket::Final(inc) if inc.ack_key.is_some())
}

/// A reply-flagged packet whose sender id names a stored opener is only a reply when its alpha yields the
/// opener's final shared secret. Otherwise it must fail exactly like a node without the opener, so it is never
/// acknowledged and cannot be used to probe which node holds the opener.
#[test]
fn forged_reply_probe_is_not_acknowledged_by_the_opener_holder() {
    const PROBES: usize = 1000;

    let peers = peers();
    let mapper = mapper(&peers);
    let victim_pubkey = *peers[0].1.public();
    let prev_hop = *peers[1].1.public();
    let pseudonym = SimplePseudonym::random();
    let (surb_id, (_opener_id, opener)) = mint_victim_opener(&peers, &mapper, &pseudonym);
    let victim_sid = HoprSenderId::from_pseudonym_and_id(&pseudonym, surb_id);

    let mut accepted_with_opener = 0usize;
    let mut missing_opener_with_opener = 0usize;
    let mut rng = XorShift(0x1234_5678_9abc_def0);
    for _ in 0..PROBES {
        let wire = forge_reply_probe(&mapper, &victim_pubkey, &victim_sid, &mut rng);
        match HoprPacket::from_incoming(&wire, &peers[0].1, prev_hop, &mapper, |sid: &HoprSenderId| {
            (sid.pseudonym() == victim_sid.pseudonym() && sid.surb_id() == victim_sid.surb_id()).then(|| opener.clone())
        }) {
            Ok(p) if is_accepted_final(&p) => accepted_with_opener += 1,
            Ok(_) => {}
            Err(PacketError::SphinxError(SphinxError::MissingReplyOpener(_))) => missing_opener_with_opener += 1,
            Err(error) => panic!("unexpected error for a forged reply probe: {error}"),
        }
    }

    let mut accepted_without_opener = 0usize;
    let mut missing_opener_without_opener = 0usize;
    let mut rng = XorShift(0x1234_5678_9abc_def0);
    for _ in 0..PROBES {
        let wire = forge_reply_probe(&mapper, &victim_pubkey, &victim_sid, &mut rng);
        match HoprPacket::from_incoming(&wire, &peers[0].1, prev_hop, &mapper, |_: &HoprSenderId| None) {
            Ok(p) if is_accepted_final(&p) => accepted_without_opener += 1,
            Ok(_) => {}
            Err(PacketError::SphinxError(SphinxError::MissingReplyOpener(_))) => missing_opener_without_opener += 1,
            Err(error) => panic!("unexpected error for a forged reply probe: {error}"),
        }
    }

    assert_eq!(
        accepted_with_opener, 0,
        "the opener holder must not acknowledge a reply probe that is not bound to the SURB"
    );
    assert_eq!(
        missing_opener_with_opener, PROBES,
        "every forged reply probe must fail like a missing opener"
    );
    assert_eq!(
        accepted_without_opener, 0,
        "a node without the opener must never acknowledge"
    );
    assert_eq!(
        missing_opener_without_opener, PROBES,
        "a node without the opener must report a missing opener for every probe"
    );
}
