//! Shared helpers for the HOPR fuzz targets.

use hopr_crypto_packet::prelude::{HOPR_PIX_COMMITMENT_PROOF_SIZE, HoprPixGroupElement};

pub mod start_roundtrip;

#[cfg(all(feature = "pix-bjj", feature = "pix-secp256k1"))]
compile_error!("select exactly one PIX curve layout: `pix-bjj` or `pix-secp256k1`, never both");
#[cfg(not(any(feature = "pix-bjj", feature = "pix-secp256k1")))]
compile_error!("select a PIX curve layout with `--features pix-bjj` or `--features pix-secp256k1`");

/// Name of the PIX curve layout this binary was built for.
pub const CURVE: &str = if cfg!(feature = "pix-secp256k1") {
    "secp256k1"
} else {
    "bjj"
};

/// Commitment (group element) width expected for the selected curve.
pub const EXPECTED_GROUP_SIZE: usize = if cfg!(feature = "pix-secp256k1") { 33 } else { 32 };

/// Commitment proof width expected for the selected curve.
pub const EXPECTED_PROOF_SIZE: usize = if cfg!(feature = "pix-secp256k1") { 65 } else { 64 };

/// Aborts unless the packet crate really uses the layout selected by this crate's features.
///
/// Cargo features are additive, so another dependency could silently flip the layout.
pub fn assert_curve_layout() {
    assert_eq!(
        size_of::<HoprPixGroupElement>(),
        EXPECTED_GROUP_SIZE,
        "built with the wrong PIX layout: group element size does not match {CURVE}"
    );
    assert_eq!(
        HOPR_PIX_COMMITMENT_PROOF_SIZE, EXPECTED_PROOF_SIZE,
        "built with the wrong PIX layout: proof size does not match {CURVE}"
    );
}
