//! Structured round trip of every `HoprStartProtocol` variant and the SSA commitment chunking.
//!
//! [`run`] turns raw fuzz bytes into a well-formed message (or a commitment to split), encodes it, decodes it again
//! and asserts on the outcome. It lives in the library so that `gen_seeds` can check what its seeds exercise.
//!
//! Input layout: byte 0 selects the mode (even: round trip, odd: chunking); the rest is consumed by
//! [`arbitrary::Unstructured`] in the order the generators below read it.

use std::{
    collections::{BTreeMap, HashMap},
    sync::OnceLock,
};

use arbitrary::{Result as AResult, Unstructured};
use hopr_crypto_packet::prelude::{
    HOPR_PIX_COMMITMENT_PROOF_SIZE, HoprPixCommitmentProof, HoprPixGroupElement, HoprPixGroupRepr, HoprPixSpec,
};
use hopr_protocol_app::prelude::ApplicationData;
use hopr_protocol_pix::{
    Group, GroupEncoding, MAX_POLYS_PER_SSA, PixGroup, PixParams, SsaCommitment, SsaCommitmentProof, SsaId, SsaIndex,
};
use hopr_protocol_start::{
    ErrorIdentifier, ForwardReceiptsMessage, KeepAliveFlags, KeepAliveMessage, MAX_FORWARD_RECEIPT_TAGS,
    SsaClientCommitmentMessage, SsaServerCommitmentMessage, StartErrorReason, StartErrorType, StartEstablished,
    StartInitiation, StartResumed,
};
use hopr_transport_session::{
    Capabilities, HoprSessionCapabilities, HoprStartProtocol as P, IpOrHost, SealedHost, SessionId, SessionTarget,
};

type Msg = P;
type CommitMsg = SsaClientCommitmentMessage<SessionId, HoprPixGroupElement, HoprPixCommitmentProof>;

/// Raw input is truncated to this size; bulk is generated from patterns, so little input is needed.
const MAX_INPUT: usize = 1024;
const POOL: usize = 64;

/// What one [`run`] exercised; used by `gen_seeds` to check its seeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The input did not yield a message.
    Skipped,
    /// A message of the named variant was generated; `encoded` tells whether `encode` accepted it.
    RoundTrip { variant: &'static str, encoded: bool },
    /// A commitment was split into this many constant-term and higher-coefficient chunks.
    Chunked { constant_term: usize, higher: usize },
}

/// Whether `encode` must accept or reject a generated message.
#[derive(Clone, Copy)]
enum Expect {
    Accept,
    Reject,
}

/// Runs one fuzz input.
pub fn run(data: &[u8]) -> Outcome {
    let data = &data[..data.len().min(MAX_INPUT)];
    let mut u = Unstructured::new(data);
    let out = match u.arbitrary::<u8>() {
        Ok(mode) if mode & 1 == 0 => round_trip(&mut u),
        Ok(_) => chunking(&mut u),
        Err(e) => Err(e),
    };
    out.unwrap_or(Outcome::Skipped)
}

// ---------------------------------------------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------------------------------------------

fn session_id(u: &mut Unstructured) -> AResult<SessionId> {
    let bytes: [u8; 10] = u.arbitrary()?;
    SessionId::try_from(bytes.as_slice()).map_err(|_| arbitrary::Error::IncorrectFormat)
}

/// A deterministic group-element-sized blob that differs per `(seed, i)`.
fn group(seed: u8, i: usize) -> HoprPixGroupElement {
    let bytes: Vec<u8> = (0..size_of::<HoprPixGroupElement>())
        .map(|j| seed ^ (i.wrapping_mul(31).wrapping_add(j) as u8))
        .collect();
    HoprPixGroupElement::try_from(bytes.as_slice()).expect("exact size")
}

fn proof(seed: u8) -> HoprPixCommitmentProof {
    HoprPixCommitmentProof([seed; HOPR_PIX_COMMITMENT_PROOF_SIZE])
}

/// `n` bytes derived from `seed`, so large payloads need little input.
fn pattern(seed: u8, n: usize) -> Vec<u8> {
    (0..n).map(|i| seed.wrapping_add(i as u8)).collect()
}

/// `count` distinct `u16` values: `start + i * step` with an odd step is injective modulo 2^16.
fn distinct_u16(u: &mut Unstructured, count: usize) -> AResult<Vec<u16>> {
    let start: u16 = u.arbitrary()?;
    let step = u.arbitrary::<u16>()? | 1;
    Ok((0..count)
        .map(|i| start.wrapping_add((i as u16).wrapping_mul(step)))
        .collect())
}

/// `count` distinct non-zero SSA indices.
fn distinct_ssa(u: &mut Unstructured, count: usize) -> AResult<Vec<SsaIndex>> {
    let base = 1 + u64::from(u.arbitrary::<u32>()? >> 3);
    let step = u64::from(u.int_in_range(1..=1000u16)?);
    Ok((0..count as u64)
        .map(|i| SsaIndex::new((base + i * step) as u32).expect("non-zero"))
        .collect())
}

fn target(u: &mut Unstructured) -> AResult<SessionTarget> {
    let host = |u: &mut Unstructured| -> AResult<SealedHost> {
        Ok(match u.int_in_range(0..=2u8)? {
            0 => {
                let n = u.int_in_range(0..=900usize)?;
                let seed: u8 = u.arbitrary()?;
                SealedHost::Plain(IpOrHost::Dns(
                    pattern(seed, n).iter().map(|b| char::from(b'a' + b % 26)).collect(),
                    u.arbitrary()?,
                ))
            }
            1 => SealedHost::Plain(IpOrHost::Ip(match u.arbitrary::<bool>()? {
                true => std::net::SocketAddr::from((u.arbitrary::<[u8; 4]>()?, u.arbitrary::<u16>()?)),
                false => std::net::SocketAddr::from((u.arbitrary::<[u8; 16]>()?, u.arbitrary::<u16>()?)),
            })),
            _ => {
                let n = u.int_in_range(0..=900usize)?;
                SealedHost::Sealed(pattern(u.arbitrary()?, n).into_boxed_slice())
            }
        })
    };
    Ok(match u.int_in_range(0..=2u8)? {
        0 => SessionTarget::UdpStream(host(u)?),
        1 => SessionTarget::TcpStream(host(u)?),
        _ => SessionTarget::ExitNode(u.arbitrary()?),
    })
}

fn capabilities(u: &mut Unstructured) -> AResult<HoprSessionCapabilities> {
    let bits = u.arbitrary::<u8>()? & Capabilities::full().bits();
    Ok(HoprSessionCapabilities::try_from(bits).unwrap_or_else(|_| HoprSessionCapabilities::empty()))
}

// ---------------------------------------------------------------------------------------------------------------
// Round trip of all variants
// ---------------------------------------------------------------------------------------------------------------

fn round_trip(u: &mut Unstructured) -> AResult<Outcome> {
    let sid = session_id(u)?;
    let sid_len = serde_cbor_2::to_vec(&sid)
        .map_err(|_| arbitrary::Error::IncorrectFormat)?
        .len();
    let fits = |len: usize| {
        if len <= ApplicationData::PAYLOAD_SIZE {
            Expect::Accept
        } else {
            Expect::Reject
        }
    };

    let (variant, msg, expect): (&'static str, Msg, Expect) = match u.int_in_range(0..=7u8)? {
        0 => {
            let target = target(u)?;
            let len = 4
                + 8
                + 1
                + 16
                + serde_cbor_2::to_vec(&target)
                    .map_err(|_| arbitrary::Error::IncorrectFormat)?
                    .len();
            (
                "StartSession",
                P::StartSession(StartInitiation {
                    challenge: u.arbitrary()?,
                    target,
                    capabilities: capabilities(u)?,
                    additional_data: u.arbitrary()?,
                }),
                fits(len),
            )
        }
        1 => (
            "SessionEstablished",
            P::SessionEstablished(StartEstablished {
                orig_challenge: u.arbitrary()?,
                session_id: sid,
            }),
            Expect::Accept,
        ),
        2 => commit_variant(u, sid, sid_len)?,
        3 => request_variant(u, sid, sid_len)?,
        4 => {
            let identifier = if u.arbitrary()? {
                ErrorIdentifier::Challenge(u.arbitrary()?)
            } else {
                ErrorIdentifier::SessionId(sid)
            };
            // Every reason `from_repr` knows, so a new variant is covered without touching this target.
            let reasons: Vec<_> = (0..=u8::MAX).filter_map(StartErrorReason::from_repr).collect();
            let reason = *u.choose(&reasons)?;
            (
                "SessionError",
                P::SessionError(StartErrorType { identifier, reason }),
                Expect::Accept,
            )
        }
        5 => (
            "KeepAlive",
            P::KeepAlive(KeepAliveMessage {
                session_id: sid,
                flags: KeepAliveFlags::new_truncated(u.arbitrary()?),
                additional_data: u.arbitrary()?,
            }),
            Expect::Accept,
        ),
        6 => {
            let seq: u32 = u.arbitrary()?;
            let count = u.int_in_range(0..=MAX_FORWARD_RECEIPT_TAGS + 8)?;
            let first_seq = u.int_in_range(0..=seq)?;
            let base: u32 = u.arbitrary()?;
            let tags: Vec<u32> = (0..count as u32)
                .map(|i| base.wrapping_add(i.wrapping_mul(0x9e37_79b1)))
                .collect();
            let expect = if count > MAX_FORWARD_RECEIPT_TAGS {
                Expect::Reject
            } else {
                fits(4 + 4 + 4 + 2 + 4 * count + sid_len)
            };
            (
                "ForwardReceipts",
                P::ForwardReceipts(ForwardReceiptsMessage {
                    session_id: sid,
                    seq,
                    first_seq,
                    tags,
                }),
                expect,
            )
        }
        _ => (
            "SessionResumed",
            P::SessionResumed(StartResumed {
                orig_challenge: u.arbitrary()?,
                session_id: sid,
                stream_base: u.arbitrary()?,
            }),
            Expect::Accept,
        ),
    };

    let encoded = check_encode(&msg, expect);
    Ok(Outcome::RoundTrip { variant, encoded })
}

/// A directly built `SsaCommit`: well formed (constant term with proof, or higher coefficient without), or one of the
/// two proof/coefficient mismatches the encoder must refuse.
fn commit_variant(u: &mut Unstructured, sid: SessionId, sid_len: usize) -> AResult<(&'static str, Msg, Expect)> {
    let caps = P::ssa_commit_chunking(&sid).expect("chunking");
    // Exact entry caps, without the `max(1)` clamp.
    let per_entry = size_of::<u16>() + size_of::<HoprPixGroupElement>();
    let budget = ApplicationData::PAYLOAD_SIZE - (12 + sid_len);
    debug_assert_eq!(caps.max_commitments_per_message, budget / per_entry);
    let cap_const = (budget - HOPR_PIX_COMMITMENT_PROOF_SIZE) / per_entry;
    let cap_full = budget / per_entry;

    // Shapes: 0 constant term with proof, 1 higher coefficient without (both valid); 2 constant term without proof,
    // 3 higher coefficient with proof (both must be refused).
    let shape = u.int_in_range(0..=3u8)?;
    let seed: u8 = u.arbitrary()?;
    let coefficient_index = if shape == 0 || shape == 2 {
        0
    } else {
        u.int_in_range(1..=u16::MAX)?
    };
    let commitment_proof = (shape == 0 || shape == 3).then(|| proof(seed));
    let cap = if coefficient_index == 0 { cap_const } else { cap_full };
    let count = u.int_in_range(0..=cap + 2)?;
    let coefficient_commitments: HashMap<u16, HoprPixGroupElement> = distinct_u16(u, count)?
        .into_iter()
        .enumerate()
        .map(|(i, poly)| (poly, group(seed, i)))
        .collect();
    let expect = if shape <= 1 && (1..=cap).contains(&count) {
        Expect::Accept
    } else {
        Expect::Reject
    };
    Ok((
        "SsaCommit",
        P::SsaCommit(SsaClientCommitmentMessage {
            session_id: sid,
            ssa_index: SsaIndex::new(u.arbitrary::<u32>()?.max(1)).expect("non-zero"),
            coefficient_index,
            commitment_proof,
            coefficient_commitments,
        }),
        expect,
    ))
}

/// A directly built `SsaRequest`: new SSAs, a retransmission request, or one of the combinations that must be refused.
fn request_variant(u: &mut Unstructured, sid: SessionId, sid_len: usize) -> AResult<(&'static str, Msg, Expect)> {
    let params = PixParams::try_new_for::<HoprPixSpec>(
        u.int_in_range(1..=MAX_POLYS_PER_SSA)?,
        u.int_in_range(2..=u8::MAX)?,
        u.arbitrary()?,
    )
    .map_err(|_| arbitrary::Error::IncorrectFormat)?;
    let seed: u8 = u.arbitrary()?;
    let kind = u.int_in_range(0..=5u8)?;

    // Kinds: 0 new SSAs, 1 retransmission, 2 both, 3 neither, 4 retransmission with deposit data, 5 inverted run.
    let n_commitments = match kind {
        0 | 2 => u.int_in_range(1..=usize::from(P::MAX_SSAS_PER_REQUEST) + 3)?,
        _ => 0,
    };
    let n_ssas = if matches!(kind, 1 | 2 | 4 | 5) {
        u.int_in_range(1..=4usize)?
    } else {
        0
    };
    let n_deposits = if matches!(kind, 0 | 4) {
        u.int_in_range(0..=6usize)?
    } else {
        0
    };

    let commitments = distinct_ssa(u, n_commitments)?
        .into_iter()
        .enumerate()
        .map(|(i, ssa)| (ssa, group(seed, i)));

    let mut deposits = Vec::new();
    for ssa in distinct_ssa(u, n_deposits)? {
        let len = u.int_in_range(0..=300usize)?;
        // CBOR byte string, the wire form of the (crate-private) deposit payload type.
        let mut cbor = match len {
            0..24 => vec![0x40 | len as u8],
            24..256 => vec![0x58, len as u8],
            _ => vec![0x59, (len >> 8) as u8, len as u8],
        };
        cbor.extend(pattern(seed, len));
        deposits.push((
            ssa,
            serde_cbor_2::from_slice(&cbor).map_err(|_| arbitrary::Error::IncorrectFormat)?,
        ));
    }

    let mut missing: BTreeMap<SsaIndex, Vec<(u16, u16)>> = BTreeMap::new();
    let mut total_runs = 0usize;
    for ssa in distinct_ssa(u, n_ssas)? {
        // Ascending, disjoint, non-empty runs below the polynomial bound.
        let mut next = u32::from(u.int_in_range(0..=300u16)?);
        let mut runs = Vec::new();
        for _ in 0..u.int_in_range(1..=40usize)? {
            let first = next + u32::from(u.int_in_range(0..=40u16)?);
            let last = first + u32::from(u.int_in_range(0..=40u16)?);
            if last >= u32::from(MAX_POLYS_PER_SSA) {
                break;
            }
            runs.push((first as u16, last as u16));
            next = last + 1;
        }
        if runs.is_empty() {
            runs.push((0, 0));
        }
        total_runs += runs.len();
        missing.insert(ssa, runs);
    }
    if kind == 5 {
        let runs = missing.values_mut().next().expect("one SSA");
        runs[0] = (runs[0].1.saturating_add(1), runs[0].0);
        if runs[0].0 <= runs[0].1 {
            runs[0] = (5, 4);
        }
    }

    let mut req = if kind == 1 || kind == 4 || kind == 5 {
        SsaServerCommitmentMessage::recommit(sid, params, missing)
    } else {
        let mut r = SsaServerCommitmentMessage::new(sid, params, commitments, deposits.drain(..).filter(|_| kind != 4));
        if kind == 2 {
            r.missing = missing;
        }
        r
    };
    if kind == 4 {
        req.deposit_data = deposits.into_iter().collect();
        if req.deposit_data.is_empty() {
            let ssa = SsaIndex::MIN;
            req.deposit_data.insert(
                ssa,
                serde_cbor_2::from_slice(&[0x40]).map_err(|_| arbitrary::Error::IncorrectFormat)?,
            );
        }
    }

    let deposit_len = serde_cbor_2::to_vec(&req.deposit_data.iter().collect::<BTreeMap<_, _>>())
        .map_err(|_| arbitrary::Error::IncorrectFormat)?
        .len();
    let len = 4
        + 4
        + deposit_len
        + 2
        + (size_of::<SsaIndex>() + size_of::<HoprPixGroupElement>()) * req.commitments.len()
        + 2
        + P::MISSING_RUN_ENTRY_SIZE * total_runs
        + sid_len;
    let expect = if kind <= 1 && deposit_len <= P::MAX_DEPOSIT_DATA_SIZE && len <= ApplicationData::PAYLOAD_SIZE {
        Expect::Accept
    } else {
        Expect::Reject
    };
    Ok(("SsaRequest", P::SsaRequest(req), expect))
}

/// Encodes `msg`, checks the verdict, and for accepted messages the framing and the decode round trip.
/// Returns whether `encode` accepted it.
fn check_encode(msg: &Msg, expect: Expect) -> bool {
    match (msg.clone().encode(), expect) {
        (Ok((tag, bytes)), Expect::Accept) => {
            assert_eq!(tag, P::START_PROTOCOL_MESSAGE_TAG);
            assert!(
                bytes.len() <= ApplicationData::PAYLOAD_SIZE,
                "encoded message of {} bytes exceeds the payload limit {}",
                bytes.len(),
                ApplicationData::PAYLOAD_SIZE
            );
            assert_eq!(bytes[0], P::START_PROTOCOL_VERSION);
            assert_eq!(
                usize::from(u16::from_be_bytes([bytes[2], bytes[3]])),
                bytes.len() - 4,
                "body length field"
            );
            let decoded =
                P::decode(tag, &bytes).unwrap_or_else(|e| panic!("encoded message must decode: {e}: {msg:?}"));
            assert_eq!(&decoded, msg, "round trip changed the message");
            ApplicationData::new(tag, &*bytes).expect("an encoded message must fit ApplicationData");
            true
        }
        (Ok((_, bytes)), Expect::Reject) => {
            panic!(
                "encode accepted a message that must be rejected ({} bytes): {msg:?}",
                bytes.len()
            )
        }
        (Err(_), Expect::Reject) => false,
        (Err(e), Expect::Accept) => panic!("encode rejected a well-formed message: {e}: {msg:?}"),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Commitment chunking
// ---------------------------------------------------------------------------------------------------------------

struct Fixture {
    pool: Vec<HoprPixGroupRepr>,
    ssa_commitment: PixGroup<HoprPixSpec>,
    proof: SsaCommitmentProof<HoprPixSpec>,
    pseudonym: SessionId,
}

/// Valid curve points (multiples of the generator) and a fixed proof, built once and fully deterministic.
fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let generator = PixGroup::<HoprPixSpec>::generator();
        let mut point = generator;
        let pool = (0..POOL)
            .map(|_| {
                point += generator;
                point.to_bytes()
            })
            .collect();
        let proof_bytes: Vec<u8> = (0..SsaCommitmentProof::<HoprPixSpec>::SIZE)
            .map(|i| i as u8 ^ 0x5a)
            .collect();
        Fixture {
            pool,
            ssa_commitment: generator,
            proof: SsaCommitmentProof::try_from_bytes(&proof_bytes).expect("exact size"),
            pseudonym: SessionId::try_from([7u8; 10].as_slice()).expect("pseudonym"),
        }
    })
}

/// The commitment the fixture assigns to polynomial `poly` of coefficient `coef`.
fn expected_commitment(f: &Fixture, coef: u16, poly: u16) -> HoprPixGroupElement {
    HoprPixGroupElement::from(f.pool[(usize::from(coef) * 7 + usize::from(poly)) % POOL])
}

/// A count at, one below or one above a multiple of `cap`, or arbitrary.
fn boundary_count(u: &mut Unstructured, cap: usize, max_blocks: usize) -> AResult<usize> {
    Ok(match u.int_in_range(0..=3u8)? {
        0 => u.int_in_range(0..=cap * max_blocks + 2)?,
        1 => (cap * u.int_in_range(1..=max_blocks)?).saturating_sub(1),
        2 => cap * u.int_in_range(0..=max_blocks)?,
        _ => cap * u.int_in_range(0..=max_blocks)? + 1,
    })
}

fn chunking(u: &mut Unstructured) -> AResult<Outcome> {
    let f = fixture();
    let sid = session_id(u)?;
    let ssa_index = SsaIndex::new(u.arbitrary::<u32>()?.max(1)).expect("non-zero");
    let caps = P::ssa_commit_chunking(&sid).map_err(|_| arbitrary::Error::IncorrectFormat)?;
    let (cap_const, cap_full) = (caps.max_constant_terms_per_message, caps.max_commitments_per_message);

    // Constant terms (phase 1) and up to three higher coefficients (phase 2), each with its own polynomial set.
    let mut layout: BTreeMap<u16, Vec<u16>> = BTreeMap::new();
    let n_const = boundary_count(u, cap_const, 4)?;
    if n_const > 0 {
        layout.insert(0, distinct_u16(u, n_const)?);
    }
    for _ in 0..u.int_in_range(0..=3usize)? {
        let coef = u.int_in_range(1..=u16::MAX)?;
        let n = boundary_count(u, cap_full, 3)?;
        if n > 0 {
            layout.insert(coef, distinct_u16(u, n)?);
        }
    }
    // The chunker splits each coefficient in ascending polynomial order.
    for polys in layout.values_mut() {
        polys.sort_unstable();
    }

    let verifiers = layout
        .iter()
        .map(|(&coef, polys)| {
            (
                coef,
                polys
                    .iter()
                    .map(|&p| (p, f.pool[(usize::from(coef) * 7 + usize::from(p)) % POOL]))
                    .collect(),
            )
        })
        .collect();
    let commitment = SsaCommitment::<HoprPixSpec, SessionId> {
        ssa_id: SsaId::new(f.pseudonym, ssa_index),
        ssa_commitment: f.ssa_commitment,
        commitment_proof: f.proof,
        verifiers,
    };

    let messages: Vec<CommitMsg> = CommitMsg::new_multiple::<HoprPixSpec>(sid, commitment)
        .unwrap_or_else(|e| panic!("new_multiple failed for a well-formed commitment: {e}"));

    // Expected chunk counts: one run of constant-term chunks, then per higher coefficient its blocks.
    let n_const_chunks = layout.get(&0).map_or(0, |p| p.len().div_ceil(cap_const));
    let n_higher_chunks: usize = layout
        .iter()
        .filter(|(c, _)| **c != 0)
        .map(|(_, p)| p.len().div_ceil(cap_full))
        .sum();
    assert_eq!(
        messages.len(),
        n_const_chunks + n_higher_chunks,
        "unexpected number of chunks"
    );

    let mut seen: BTreeMap<(u16, u16), HoprPixGroupElement> = BTreeMap::new();
    let mut chunks_per_coef: BTreeMap<u16, Vec<Vec<u16>>> = BTreeMap::new();
    let mut phase2_started = false;
    for (i, message) in messages.iter().enumerate() {
        assert_eq!(message.session_id, sid);
        assert_eq!(message.ssa_index, ssa_index);
        assert!(!message.coefficient_commitments.is_empty(), "chunk {i} is empty");

        // Phase 1 (constant terms, carrying the proof) strictly precedes phase 2 (higher coefficients, no proof).
        let constant = message.coefficient_index == 0;
        assert!(
            !(constant && phase2_started),
            "a constant-term chunk follows a higher-coefficient one"
        );
        phase2_started |= !constant;
        assert_eq!(
            message.commitment_proof.is_some(),
            constant,
            "the proof must be on exactly the constant-term chunks"
        );
        if let Some(p) = &message.commitment_proof {
            assert_eq!(*p, HoprPixCommitmentProof::from(f.proof));
        }
        let cap = if constant { cap_const } else { cap_full };
        assert!(
            message.coefficient_commitments.len() <= cap,
            "chunk {i} exceeds its entry cap"
        );

        // The chunk survives encode and decode and fits an application payload.
        let (tag, bytes) = P::SsaCommit(message.clone())
            .encode()
            .unwrap_or_else(|e| panic!("chunk {i} does not encode: {e}"));
        assert!(
            bytes.len() <= ApplicationData::PAYLOAD_SIZE,
            "chunk {i} is {} bytes",
            bytes.len()
        );
        ApplicationData::new(tag, &*bytes).expect("chunk must fit ApplicationData");
        match P::decode(tag, &bytes) {
            Ok(P::SsaCommit(decoded)) => assert_eq!(&decoded, message, "chunk {i} changed in the round trip"),
            other => panic!("chunk {i} decoded to {other:?}"),
        }

        let mut polys: Vec<u16> = message.coefficient_commitments.keys().copied().collect();
        polys.sort_unstable();
        for (&poly, commitment) in &message.coefficient_commitments {
            assert_eq!(
                *commitment,
                expected_commitment(f, message.coefficient_index, poly),
                "wrong commitment"
            );
            assert!(
                seen.insert((message.coefficient_index, poly), *commitment).is_none(),
                "entry ({}, {poly}) appears twice",
                message.coefficient_index
            );
        }
        chunks_per_coef
            .entry(message.coefficient_index)
            .or_default()
            .push(polys);
    }

    // Every expected entry appears, and each coefficient is cut into consecutive slices of its sorted polynomials.
    let expected_entries: usize = layout.values().map(Vec::len).sum();
    assert_eq!(seen.len(), expected_entries, "entries lost or invented");
    for (coef, polys) in &layout {
        let cap = if *coef == 0 { cap_const } else { cap_full };
        let got = &chunks_per_coef[coef];
        let want: Vec<&[u16]> = polys.chunks(cap).collect();
        assert_eq!(got.len(), want.len(), "chunk count of coefficient {coef}");
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(
                g.as_slice(),
                *w,
                "coefficient {coef} is not cut into consecutive slices"
            );
        }
    }

    Ok(Outcome::Chunked {
        constant_term: n_const_chunks,
        higher: n_higher_chunks,
    })
}
