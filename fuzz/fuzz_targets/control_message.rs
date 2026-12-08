//! A control message (subject and payload), as every worker receives it.
//! Whatever arrives must be applied or ignored without a panic.
#![no_main]

use arbitrary::Arbitrary;
use domain::Location;
use fanout_worker::connection_registry::ConnectionRegistry;
use fanout_worker::control::handle_control;
use libfuzzer_sys::fuzz_target;
use uuid::Uuid;

#[derive(Arbitrary, Debug)]
struct Input<'a> {
    /// Use the subject of the connected device instead of the fuzzed one.
    known_device: bool,
    subject: &'a str,
    payload: &'a [u8],
}

fuzz_target!(|input: Input<'_>| {
    let registry = ConnectionRegistry::new();
    let id = Uuid::from_u128(7);
    let _connection = registry.register(id, "tkrt", Location::new(24.86, 67.0).unwrap());
    let subject = if input.known_device {
        domain::protocol::control_subject(id)
    } else {
        input.subject.to_owned()
    };
    let _ = handle_control(&registry, &subject, input.payload);
});
