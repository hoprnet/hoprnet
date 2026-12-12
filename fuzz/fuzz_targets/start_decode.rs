//! Fuzzes the production `HoprStartProtocol` decoder and its `ApplicationData` boundary.
//!
//! Input layout: byte 0 selects the application tag. Values below `0xf0` use the Start protocol tag and
//! the message is `data[1..]`; otherwise the tag is the big-endian `u64` in `data[1..9]` and the message is
//! `data[9..]`. Raw input is capped at 65 540 bytes (largest `u16` body + 4-byte header + 1).
#![no_main]

use std::sync::Once;

use hopr_protocol_app::prelude::{ApplicationData, Tag};
use hopr_transport_session::HoprStartProtocol;
use libfuzzer_sys::fuzz_target;

const MAX_INPUT: usize = 65_540;
static LAYOUT_CHECK: Once = Once::new();

fn split_input(data: &[u8]) -> Option<(Tag, &[u8])> {
    let (&sel, rest) = data.split_first()?;
    if sel < 0xf0 {
        return Some((HoprStartProtocol::START_PROTOCOL_MESSAGE_TAG, rest));
    }
    let (tag, body) = rest.split_first_chunk::<8>()?;
    Some((Tag::from_be_bytes(*tag), body))
}

fuzz_target!(|data: &[u8]| {
    LAYOUT_CHECK.call_once(hopr_fuzz::assert_curve_layout);

    if data.len() > MAX_INPUT {
        return;
    }
    let Some((tag, body)) = split_input(data) else {
        return;
    };

    let decoded = HoprStartProtocol::decode(tag, body);

    // The received-path `ApplicationData` conversion (accepts up to MAX_RECEIVED_PAYLOAD_SIZE) must agree
    // with the direct decoder.
    let mut wire = tag.to_be_bytes().to_vec();
    wire.extend_from_slice(body);
    if let Ok(app) = ApplicationData::try_from(wire.as_slice()) {
        let via_app = HoprStartProtocol::try_from(app);
        assert_eq!(
            decoded.is_ok(),
            via_app.is_ok(),
            "decode and TryFrom<ApplicationData> disagree"
        );
        if let (Ok(a), Ok(b)) = (&decoded, &via_app) {
            assert_eq!(a, b);
        }
    }

    let Ok(msg) = decoded else {
        return;
    };
    // Maps compare by content, so hash-map iteration order does not matter for `==`.
    match msg.clone().encode() {
        Ok((re_tag, bytes)) => {
            assert_eq!(re_tag, HoprStartProtocol::START_PROTOCOL_MESSAGE_TAG);
            let again = HoprStartProtocol::decode(re_tag, &bytes).expect("re-encoded message must decode");
            assert_eq!(again, msg, "round trip changed the message");
        }
        // Receivers accept up to MAX_RECEIVED_PAYLOAD_SIZE, more than a sender may encode.
        Err(_) if body.len() > ApplicationData::PAYLOAD_SIZE => {}
        Err(error) => panic!("re-encoding a within-limit decoded message failed: {error}"),
    }
});
