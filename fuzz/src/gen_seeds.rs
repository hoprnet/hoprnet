//! Writes the deterministic seed corpus for `start_decode` into `fuzz/seeds/start_decode/`.
//!
//! Usage: `cargo run --features pix-secp256k1 --bin gen_seeds -- fuzz/seeds/start_decode`
//! Each seed is the `start_decode` input: selector byte `0x00` (Start tag) followed by the wire message.
//! Seeds are curve-specific in the width of commitments and proofs, so each curve gets its own subdirectory.

use std::{fs, path::PathBuf};

use hopr_crypto_packet::prelude::HoprPixGroupElement;
use hopr_protocol_start::{
    ErrorIdentifier, ForwardReceiptsMessage, KeepAliveMessage, StartErrorReason, StartErrorType, StartEstablished,
    StartInitiation, StartResumed,
};
use hopr_transport_session::{HoprSessionCapabilities, HoprStartProtocol as P, SealedHost, SessionId, SessionTarget};

const VERSION: u8 = P::START_PROTOCOL_VERSION;
// Discriminants (wire values).
const D_SSA_COMMIT: u8 = 2;
const D_SSA_REQUEST: u8 = 3;

fn session_id() -> SessionId {
    SessionId::try_from([0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa].as_slice())
        .expect("fixed pseudonym bytes")
}

/// CBOR encoding of the fixed session ID, taken from the tail of an encoded keep-alive.
fn sid_cbor() -> Vec<u8> {
    let (_, b) = P::KeepAlive(KeepAliveMessage {
        session_id: session_id(),
        flags: None.into(),
        additional_data: 0,
    })
    .encode()
    .expect("encode keepalive");
    b[4 + 1 + 8..].to_vec()
}

fn frame(disc: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![VERSION, disc];
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    out
}

/// Re-frames an encoded message after `f` damaged its body, so the outer length stays consistent.
fn mutate_body(valid: &[u8], f: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut body = valid[4..].to_vec();
    f(&mut body);
    frame(valid[1], &body)
}

fn group(seed: u8) -> Vec<u8> {
    let mut v = vec![seed; size_of::<HoprPixGroupElement>()];
    v[0] = 0x02;
    v
}

fn proof() -> Vec<u8> {
    (0..hopr_crypto_packet::prelude::HOPR_PIX_COMMITMENT_PROOF_SIZE)
        .map(|i| i as u8)
        .collect()
}

fn ssa_commit_body(ssa: u32, coeff: u16, declared: u16, proof: Option<&[u8]>, entries: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&ssa.to_be_bytes());
    b.extend_from_slice(&coeff.to_be_bytes());
    b.extend_from_slice(&declared.to_be_bytes());
    if let Some(p) = proof {
        b.extend_from_slice(p);
    }
    for (i, g) in entries {
        b.extend_from_slice(&i.to_be_bytes());
        b.extend_from_slice(g);
    }
    b.extend(sid_cbor());
    b
}

fn ssa_request_body(
    deposit_cbor: &[u8],
    declared: u16,
    entries: &[(u32, Vec<u8>)],
    declared_runs: u16,
    runs: &[(u32, u16, u16)],
) -> Vec<u8> {
    let mut b = 0u32.to_be_bytes().to_vec();
    b.extend_from_slice(deposit_cbor);
    b.extend_from_slice(&declared.to_be_bytes());
    for (i, g) in entries {
        b.extend_from_slice(&i.to_be_bytes());
        b.extend_from_slice(g);
    }
    b.extend_from_slice(&declared_runs.to_be_bytes());
    for (s, a, z) in runs {
        b.extend_from_slice(&s.to_be_bytes());
        b.extend_from_slice(&a.to_be_bytes());
        b.extend_from_slice(&z.to_be_bytes());
    }
    b.extend(sid_cbor());
    b
}

/// CBOR map `{ssa_index: bytes}` with `n` entries of one-byte values; `definite = false` uses an indefinite map.
fn deposit_map(keys: &[u32], definite: bool) -> Vec<u8> {
    let mut b = if definite {
        vec![0xa0 | keys.len() as u8]
    } else {
        vec![0xbf]
    };
    for k in keys {
        b.push(0x1a);
        b.extend_from_slice(&k.to_be_bytes());
        b.extend_from_slice(&[0x41, 0xab]);
    }
    if !definite {
        b.push(0xff);
    }
    b
}

fn main() {
    let dir = PathBuf::from(std::env::args().nth(1).expect("usage: gen_seeds <output dir>"));
    let dir = dir.join(hopr_fuzz::CURVE);
    fs::create_dir_all(&dir).expect("create seed dir");
    hopr_fuzz::assert_curve_layout();

    let enc = |m: P| m.encode().expect("seed message must encode").1.into_vec();
    let sid = session_id();

    let start = enc(P::StartSession(StartInitiation {
        challenge: 0x0102_0304_0506_0708,
        target: SessionTarget::TcpStream(SealedHost::Plain("example.com:80".parse().expect("host"))),
        capabilities: HoprSessionCapabilities::try_from(0x08u8).expect("caps"),
        additional_data: 0xdead_beef,
    }));
    let est = enc(P::SessionEstablished(StartEstablished {
        orig_challenge: 7,
        session_id: sid,
    }));
    let resumed = enc(P::SessionResumed(StartResumed {
        orig_challenge: 7,
        session_id: sid,
        stream_base: 42,
    }));
    let err_ch = enc(P::SessionError(StartErrorType {
        identifier: ErrorIdentifier::Challenge(9),
        reason: StartErrorReason::Busy,
    }));
    let err_sid = enc(P::SessionError(StartErrorType {
        identifier: ErrorIdentifier::SessionId(sid),
        reason: StartErrorReason::NotResumable,
    }));
    let keepalive = enc(P::KeepAlive(KeepAliveMessage {
        session_id: sid,
        flags: None.into(),
        additional_data: 5,
    }));
    let receipts = enc(P::ForwardReceipts(ForwardReceiptsMessage {
        session_id: sid,
        seq: 10,
        first_seq: 4,
        tags: vec![1, 2, 3],
    }));

    let commit_small = frame(
        D_SSA_COMMIT,
        &ssa_commit_body(1, 0, 2, Some(&proof()), &[(0, group(1)), (1, group(2))]),
    );
    let commit_empty = frame(D_SSA_COMMIT, &ssa_commit_body(1, 0, 0, Some(&proof()), &[]));
    let commit_full = {
        let entries: Vec<_> = (0..40u16).map(|i| (i, group(i as u8))).collect();
        frame(D_SSA_COMMIT, &ssa_commit_body(2, 0, 40, Some(&proof()), &entries))
    };
    let commit_hicoeff = frame(D_SSA_COMMIT, &ssa_commit_body(1, 1, 1, None, &[(3, group(7))]));
    let request = frame(
        D_SSA_REQUEST,
        &ssa_request_body(&deposit_map(&[1, 2], true), 2, &[(1, group(1)), (2, group(2))], 0, &[]),
    );
    let request_runs = frame(
        D_SSA_REQUEST,
        &ssa_request_body(&deposit_map(&[], true), 0, &[], 2, &[(1, 0, 3), (2, 5, 9)]),
    );
    let request_both = frame(
        D_SSA_REQUEST,
        &ssa_request_body(&deposit_map(&[], true), 1, &[(1, group(1))], 1, &[(1, 0, 3)]),
    );
    let request_indef = frame(
        D_SSA_REQUEST,
        &ssa_request_body(&deposit_map(&[1], false), 1, &[(1, group(1))], 0, &[]),
    );

    let mut seeds: Vec<(&str, Vec<u8>)> = vec![
        ("ok_start_session", start.clone()),
        ("ok_session_established", est.clone()),
        ("ok_session_resumed", resumed),
        ("ok_session_error_challenge", err_ch.clone()),
        ("ok_session_error_session_id", err_sid.clone()),
        ("ok_keep_alive", keepalive.clone()),
        ("ok_forward_receipts", receipts.clone()),
        ("ok_ssa_commit_small", commit_small.clone()),
        ("bad_ssa_commit_zero_polys", commit_empty),
        ("ok_ssa_commit_full", commit_full),
        ("ok_ssa_commit_higher_coefficient", commit_hicoeff),
        ("ok_ssa_request", request.clone()),
        ("ok_ssa_request_missing_runs", request_runs),
        ("ok_ssa_request_indefinite_deposit_map", request_indef),
        ("bad_ssa_request_commitments_and_runs", request_both),
        // Malformed: framing.
        ("bad_empty", vec![]),
        ("bad_short_header", start[..3].to_vec()),
        ("bad_truncated_body", start[..start.len() - 3].to_vec()),
        ("bad_length_too_large", {
            let mut v = est.clone();
            v[3] = v[3].wrapping_add(4);
            v
        }),
        ("bad_length_too_small", {
            let mut v = est.clone();
            v[3] = v[3].wrapping_sub(2);
            v
        }),
        ("bad_trailing_byte", {
            let mut v = keepalive.clone();
            v.push(0);
            v
        }),
        ("bad_version", {
            let mut v = keepalive.clone();
            v[0] = 0x03;
            v
        }),
        ("bad_unknown_discriminant", frame(0x2a, &[0u8; 16])),
        ("bad_discriminant_gap", frame(4 + 1, &[0u8; 16])),
        // Malformed: inner fields with a consistent outer length.
        (
            "bad_unknown_error_reason",
            mutate_body(&err_ch, |b| *b.last_mut().expect("body") = 0xee),
        ),
        ("bad_error_identifier_kind", mutate_body(&err_sid, |b| b[0] = 9)),
        (
            "bad_session_id_cbor_truncated",
            mutate_body(&est, |b| {
                b.pop();
            }),
        ),
        (
            "bad_receipts_first_seq_above_seq",
            mutate_body(&receipts, |b| b[..4].copy_from_slice(&1u32.to_be_bytes())),
        ),
        (
            "bad_receipts_tag_count_overflow",
            mutate_body(&receipts, |b| b[8..10].copy_from_slice(&0xffffu16.to_be_bytes())),
        ),
        (
            "bad_ssa_commit_zero_ssa_index",
            mutate_body(&commit_small, |b| b[..4].copy_from_slice(&0u32.to_be_bytes())),
        ),
        (
            "bad_ssa_commit_count_too_large",
            mutate_body(&commit_small, |b| b[6..8].copy_from_slice(&0xffffu16.to_be_bytes())),
        ),
        (
            "bad_ssa_commit_count_too_small",
            mutate_body(&commit_small, |b| b[6..8].copy_from_slice(&1u16.to_be_bytes())),
        ),
        (
            "bad_ssa_commit_short_proof",
            mutate_body(&commit_small, |b| {
                b.drain(8..12);
            }),
        ),
        (
            "bad_ssa_commit_missing_proof_const_term",
            frame(D_SSA_COMMIT, &ssa_commit_body(1, 0, 1, None, &[(0, group(1))])),
        ),
        (
            "bad_ssa_commit_proof_on_higher_coeff",
            frame(
                D_SSA_COMMIT,
                &ssa_commit_body(1, 1, 1, Some(&proof()), &[(0, group(1))]),
            ),
        ),
        (
            "bad_ssa_commit_duplicate_poly",
            frame(
                D_SSA_COMMIT,
                &ssa_commit_body(1, 0, 2, Some(&proof()), &[(4, group(1)), (4, group(2))]),
            ),
        ),
        (
            "bad_ssa_commit_short_commitment",
            frame(
                D_SSA_COMMIT,
                &ssa_commit_body(1, 0, 1, Some(&proof()), &[(0, group(1)[1..].to_vec())]),
            ),
        ),
        (
            "bad_ssa_request_count_too_large",
            frame(
                D_SSA_REQUEST,
                &ssa_request_body(&deposit_map(&[], true), 0xffff, &[(1, group(1))], 0, &[]),
            ),
        ),
        (
            "bad_ssa_request_duplicate_deposit_key",
            frame(
                D_SSA_REQUEST,
                &ssa_request_body(&deposit_map(&[5, 5, 5], true), 0, &[], 0, &[]),
            ),
        ),
        ("bad_ssa_request_over_large_deposit_map", {
            // Declares a 65535-entry definite map but only one entry follows.
            let mut d = vec![0xb9, 0xff, 0xff];
            d.extend_from_slice(&[0x1a, 0, 0, 0, 1, 0x41, 0xab]);
            frame(D_SSA_REQUEST, &ssa_request_body(&d, 0, &[], 0, &[]))
        }),
        (
            "bad_ssa_request_deposit_nested_truncated",
            frame(
                D_SSA_REQUEST,
                &ssa_request_body(&[0xa1, 0x1a, 0, 0, 0, 1, 0x58, 0xff], 0, &[], 0, &[]),
            ),
        ),
        (
            "bad_ssa_request_runs_count_too_large",
            mutate_body(&request, |b| {
                let n = b.len();
                b[n - sid_cbor().len() - 2..n - sid_cbor().len()].copy_from_slice(&0xffffu16.to_be_bytes());
            }),
        ),
    ];

    // A non-Start application tag: selector 0xf0 plus the big-endian tag, then the message.
    seeds.push(("bad_foreign_tag", {
        let mut v = vec![0xf0, 0, 0, 0, 0, 0, 0, 1, 0];
        v.extend_from_slice(&keepalive[..]);
        v
    }));

    for (name, mut bytes) in seeds {
        if !name.starts_with("bad_foreign") {
            bytes.insert(0, 0x00);
        }
        if name.starts_with("ok_") {
            P::decode(P::START_PROTOCOL_MESSAGE_TAG, &bytes[1..])
                .unwrap_or_else(|e| panic!("seed {name} must decode: {e}"));
        }
        fs::write(dir.join(name), bytes).expect("write seed");
    }
}
