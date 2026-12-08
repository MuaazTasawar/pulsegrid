//! A text frame from a device, as the worker handles it: parse it as a
//! client message and, if it is an acknowledgement, offer it to the batcher.
//! Must never panic, whatever the device sends.
#![no_main]

use std::time::{Duration, Instant};

use chrono::Utc;
use domain::ClientMessage;
use fanout_worker::replay::{AckBatcher, AckOutcome};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(ClientMessage::Ack { created_at, .. }) = serde_json::from_str::<ClientMessage>(text)
    else {
        return;
    };
    let mut batcher = AckBatcher::new(Duration::from_millis(500));
    let wall = Utc::now();
    match batcher.offer(created_at, wall, Instant::now()) {
        AckOutcome::Write(value) => assert!(value >= created_at),
        AckOutcome::Buffered => assert!(batcher.take_pending().is_some()),
        AckOutcome::Ignored => assert!(created_at > wall),
    }
});
