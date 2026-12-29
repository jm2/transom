// SPDX-License-Identifier: Apache-2.0
//! Any bytes, as a frame from either side: decoding must not panic, what decodes must
//! encode again to a frame that decodes to the same message, and a helper's message
//! never asks for more file descriptors than a message may bring.
#![no_main]

use libfuzzer_sys::fuzz_target;
use transom_view_ipc::wire::{MAX_FDS, decode_from_helper, decode_to_helper};

fuzz_target!(|data: &[u8]| {
    if let Ok(msg) = decode_from_helper(data) {
        assert!(msg.fds() <= MAX_FDS);
        let mut once = Vec::new();
        msg.encode(&mut once).expect("a decoded message encodes");
        let again = decode_from_helper(&once).expect("an encoded message decodes");
        let mut twice = Vec::new();
        again.encode(&mut twice).expect("a decoded message encodes");
        assert_eq!(once, twice);
    }
    if let Ok(msg) = decode_to_helper(data) {
        let mut once = Vec::new();
        msg.encode(&mut once).expect("a decoded message encodes");
        let again = decode_to_helper(&once).expect("an encoded message decodes");
        let mut twice = Vec::new();
        again.encode(&mut twice).expect("a decoded message encodes");
        assert_eq!(once, twice);
    }
});
