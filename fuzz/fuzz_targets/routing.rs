//! Any coordinates and radius: routing and the SQL pre-filter boxes answer
//! or refuse cleanly, and a routed alert always includes the center's shard.
#![no_main]

use arbitrary::Arbitrary;
use domain::geo::{bounding_boxes, encode_location, shard_prefix_of, shard_prefixes_for_radius};
use domain::Location;
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug)]
struct Input {
    lat: f64,
    lon: f64,
    radius_meters: f64,
}

fuzz_target!(|input: Input| {
    let Ok(center) = Location::new(input.lat, input.lon) else {
        return;
    };
    let _ = bounding_boxes(&center, input.radius_meters);
    if let Ok(targets) = shard_prefixes_for_radius(&center, input.radius_meters) {
        let own = shard_prefix_of(&encode_location(&center).unwrap());
        assert!(targets.contains(&own), "{own} missing from {targets:?}");
    }
});
