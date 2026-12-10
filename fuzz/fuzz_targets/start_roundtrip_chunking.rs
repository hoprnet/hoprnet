//! Fuzzes a structured round trip of all eight `HoprStartProtocol` variants and the SSA commitment chunking.
//!
//! Input: byte 0 even selects a message round trip, odd selects chunking; the rest is read with `arbitrary`
//! (see `hopr_fuzz::start_roundtrip`). Raw input is capped at 1 KiB there, since bulk data is generated from patterns.
#![no_main]

use std::sync::Once;

use libfuzzer_sys::fuzz_target;

static LAYOUT_CHECK: Once = Once::new();

fuzz_target!(|data: &[u8]| {
    LAYOUT_CHECK.call_once(hopr_fuzz::assert_curve_layout);
    hopr_fuzz::start_roundtrip::run(data);
});
