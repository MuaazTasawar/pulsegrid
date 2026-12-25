//! An alert or cancellation payload from NATS, as the worker fans it out to
//! the sockets of a shard. Bad payloads must be rejected, never panic, and a delivered alert
//! must only reach sockets inside its circle and of its organisation.
#![no_main]

use bytes::Bytes;
use domain::{AlertEvent, Location};
use fanout_worker::connection_registry::ConnectionRegistry;
use fanout_worker::subscriber::fanout;
use libfuzzer_sys::fuzz_target;
use uuid::Uuid;

fuzz_target!(|data: &[u8]| {
    let registry = ConnectionRegistry::new();
    let device = Location::new(24.8607, 67.0011).unwrap();
    let _connection = registry.register(Uuid::from_u128(1), "tkrt", device);

    if let Ok(result) = fanout(&registry, "tkrt", Bytes::copy_from_slice(data)) {
        let delivered = result.result.delivered;
        assert!(delivered <= 1);
        match result.event {
            AlertEvent::Alert(alert) => {
                // The device belongs to no organisation.
                assert_eq!(delivered == 1, alert.org.is_none() && alert.contains(&device))
            }
            AlertEvent::Cancelled { org, .. } => assert_eq!(delivered == 1, org.is_none()),
        }
    }
});
