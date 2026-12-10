# Fuzzing

[cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) / libFuzzer targets for the HOPR protocol codecs.
This package has its own `[workspace]`, so it never builds as part of the release workspace. It needs the pinned
nightly (`rust-toolchain-nightly.toml`, `nightly-2026-07-15`) and `cargo-fuzz`; both come with `nix develop .#nightly`.

## Targets

| Target                     | Checks                                                                                                                                                                                                                                                                                                                                                                                                                        |
| -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `start_decode`             | `HoprStartProtocol::decode` never panics, and agrees with `TryFrom<ApplicationData>`. A decoded message re-encodes, decodes again and compares equal (maps compare by content). A re-encode failure is accepted only when the input exceeds the send limit `ApplicationData::PAYLOAD_SIZE` (receivers accept more).                                                                                                           |
| `start_roundtrip_chunking` | Structured round trip of all eight `HoprStartProtocol` variants (`encode` then `decode` compares equal; messages over the payload limit must be rejected by `encode`), and `SsaClientCommitmentMessage::new_multiple` chunking: every polynomial entry appears exactly once, proofs sit on exactly the constant-term chunks, and each chunk fits the payload. Both chunking phases and the chunk-boundary counts are reached. |

Input of `start_decode`: byte 0 below `0xf0` means the Start tag and the message is the rest; otherwise bytes 1..9 are
the big-endian tag and the message follows. Raw input is capped at 65 540 bytes (largest `u16` body, 4-byte header, one extra byte).

## Curve layouts

Exactly one PIX curve layout must be selected with a feature; building with none or both fails to compile.
Run every target on both. The harness asserts at startup that the commitment and proof sizes match the selected curve.

- `--features pix-secp256k1`: secp256k1 (33-byte commitments), what the root workspace builds.
- `--features pix-bjj`: BabyJubJub.

Seeds are width-specific, so they live in `fuzz/seeds/<target>/<curve>/` (`bjj` or `secp256k1`).

## Commands

Run from the repository root inside `nix develop .#nightly`, after `cd fuzz`:

```bash
CURVE=pix-secp256k1   # or pix-bjj; seed dir below is secp256k1 or bjj
cargo fuzz build --features $CURVE start_decode
# Replay the checked-in seeds only (also what CI does first). The corpus dir must come first:
# libFuzzer writes new inputs into the first directory, which must never be the seed directory.
mkdir -p corpus/start_decode/secp256k1
cargo fuzz run start_decode --features $CURVE corpus/start_decode/secp256k1 seeds/start_decode/secp256k1 -- -runs=0
# Campaign (corpus is generated into fuzz/corpus/, which is git-ignored):
cargo fuzz run start_decode --features $CURVE corpus/start_decode/secp256k1 seeds/start_decode/secp256k1 \
  -- -max_total_time=900 -timeout=10 -rss_limit_mb=2048 -max_len=65540
# Replay a crash from fuzz/artifacts/:
cargo fuzz run start_decode --features $CURVE artifacts/start_decode/crash-<hash>
# Minimise it:
cargo fuzz tmin start_decode --features $CURVE artifacts/start_decode/crash-<hash>
# Coverage of the corpus (needs llvm-tools):
cargo fuzz coverage start_decode --features $CURVE corpus/start_decode/secp256k1 seeds/start_decode/secp256k1
```

A reproduced crash should become an ordinary regression test in the affected crate.

## Seeds

`gen_seeds` writes one valid seed per Start message variant plus malformed cases (truncations, wrong lengths, unknown
discriminants, zero SSA index, oversized deposit map, ...), deterministically. Regenerate per curve when the wire format changes:

```bash
cargo run --features pix-secp256k1 --bin gen_seeds -- seeds/start_decode
cargo run --features pix-bjj --bin gen_seeds -- seeds/start_decode
```

## Note on `RUSTFLAGS`

cargo-fuzz sets `RUSTFLAGS`, which replaces `build.rustflags` of `.cargo/config.toml`; add `--cfg tokio_unstable` to your own `RUSTFLAGS` if a build ever needs it (not needed by the current targets).
