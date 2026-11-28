// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Fuzz target: arbitrary bytes as a stream of broker frames, read in both
//! directions. Properties: no panic on any input, and a frame that decodes
//! writes back to bytes that decode to the same frame.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rsbinder_broker::wire::{FromBroker, Header, ToBroker, HEADER_LEN};

fuzz_target!(|data: &[u8]| {
    let mut rest = data;
    while rest.len() >= HEADER_LEN {
        let mut bytes = [0u8; HEADER_LEN];
        bytes.copy_from_slice(&rest[..HEADER_LEN]);
        rest = &rest[HEADER_LEN..];
        let Ok(header) = Header::decode(bytes) else { return };
        let Some(body) = rest.get(..header.body_len as usize) else { return };
        rest = &rest[body.len()..];

        if let Ok(frame) = ToBroker::decode(header, body) {
            let mut written = Vec::new();
            frame.encode(&mut written).expect("a decoded frame is within the limits");
            let (again, body) = split(&written);
            assert_eq!(ToBroker::decode(again, body), Ok(frame));
        }
        if let Ok(frame) = FromBroker::decode(header, body) {
            let mut written = Vec::new();
            frame.encode(&mut written).expect("a decoded frame is within the limits");
            let (again, body) = split(&written);
            assert_eq!(FromBroker::decode(again, body), Ok(frame));
        }
    }
});

fn split(frame: &[u8]) -> (Header, &[u8]) {
    let mut bytes = [0u8; HEADER_LEN];
    bytes.copy_from_slice(&frame[..HEADER_LEN]);
    (Header::decode(bytes).expect("a written header"), &frame[HEADER_LEN..])
}
