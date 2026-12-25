//! Property tests: each test states a rule that must hold for every input,
//! and proptest checks it against a few hundred random inputs (shrinking any
//! failure to a small example). The unit tests next to the code check chosen
//! examples; these check the rules themselves.
//!
//! Run more cases with `PROPTEST_CASES=10000 cargo test -p domain --test properties`.

use std::collections::BTreeSet;

use domain::auth::{
    parse_key_head, split_key_entry, ApiKeys, OperatorRole, TokenSigner, TokenVerifier,
};
use domain::geo::{
    bounding_boxes, cell_bounds, distance_meters, encode_location, haversine_distance_meters,
    shard_prefix_of, shard_prefixes_for_radius, SHARD_PREFIX_LENGTH,
};
use domain::polygon;
use domain::protocol::{control_subject, device_id_from_control_subject};
use domain::{Alert, AlertSeverity, AppError, ClientMessage, Location, Polygon, ServerMessage};
use proptest::prelude::*;
use uuid::Uuid;

const EARTH_RADIUS_M: f64 = 6_371_000.0;
/// The largest radius the API accepts.
const MAX_RADIUS_M: f64 = 500_000.0;

/// The point `distance_m` metres from `from` in direction `bearing_deg`
/// (great-circle "destination point" formula), longitude wrapped into
/// [-180, 180].
fn destination(from: &Location, bearing_deg: f64, distance_m: f64) -> Location {
    let (lat1, lon1) = (from.lat.to_radians(), from.lon.to_radians());
    let (theta, delta) = (bearing_deg.to_radians(), distance_m / EARTH_RADIUS_M);
    let lat2 = (lat1.sin() * delta.cos() + lat1.cos() * delta.sin() * theta.cos()).asin();
    let lon2 = lon1
        + (theta.sin() * delta.sin() * lat1.cos()).atan2(delta.cos() - lat1.sin() * lat2.sin());
    let lon_deg = (lon2.to_degrees() + 180.0).rem_euclid(360.0) - 180.0;
    Location::new(lat2.to_degrees().clamp(-90.0, 90.0), lon_deg).expect("a valid point")
}

/// Any valid location.
fn any_location() -> impl Strategy<Value = Location> {
    (-90.0f64..=90.0, -180.0f64..=180.0).prop_map(|(lat, lon)| Location::new(lat, lon).unwrap())
}

/// A location away from the poles, where every radius the API accepts can
/// be routed (near a pole the ring expansion is capped on purpose).
fn routable_location() -> impl Strategy<Value = Location> {
    (-80.0f64..=80.0, -180.0f64..=180.0).prop_map(|(lat, lon)| Location::new(lat, lon).unwrap())
}

/// A radius from 1 m to 200 km.
fn radius() -> impl Strategy<Value = f64> {
    prop_oneof![
        1.0f64..1_000.0,
        1_000.0f64..20_000.0,
        20_000.0f64..200_000.0
    ]
}

/// Corner directions and distances of a star-shaped polygon: 3 to 12 corners
/// in order around its middle, so its edges never cross.
fn star() -> impl Strategy<Value = Vec<f64>> {
    prop::collection::vec(0.05f64..1.5, 3..12)
}

/// That star around a point, in degrees; longitudes wrap at 180.
fn star_at(lat: f64, lon: f64, reaches: &[f64]) -> Polygon {
    let corners = reaches.iter().enumerate().map(|(i, reach)| {
        let turn = i as f64 / reaches.len() as f64 * std::f64::consts::TAU;
        moved(lat + reach * turn.sin(), lon + reach * turn.cos(), 0.0)
    });
    Polygon::new(corners.collect()).expect("a star is a valid polygon")
}

/// A point moved east, its longitude wrapped into [-180, 180).
fn moved(lat: f64, lon: f64, east: f64) -> Location {
    Location::new(lat, (lon + east + 180.0).rem_euclid(360.0) - 180.0).unwrap()
}

fn prefix_of(point: &Location) -> String {
    shard_prefix_of(&encode_location(point).expect("encodable"))
}

proptest! {
    // ------------------------------------------------------------ routing

    /// The routing promise: a device inside an alert's circle is always in
    /// one of the shards the alert is published to. A break here means
    /// devices silently miss alerts.
    #[test]
    fn every_point_inside_the_circle_is_in_a_target_shard(
        center in routable_location(),
        radius_m in radius(),
        bearing in 0.0f64..360.0,
        fraction in 0.0f64..=1.0,
    ) {
        let targets = shard_prefixes_for_radius(&center, radius_m).expect("routable");
        let point = destination(&center, bearing, radius_m * fraction);
        prop_assume!(distance_meters(&center, &point) <= radius_m);
        let prefix = prefix_of(&point);
        prop_assert!(
            targets.contains(&prefix),
            "point {point:?} ({:.1} m from the center) is in shard {prefix}, not in {targets:?}",
            distance_meters(&center, &point)
        );
    }

    /// Every target shard is a real 4-character geohash, the list is sorted
    /// with no repeats, and it always contains the center's own shard.
    #[test]
    fn target_shards_are_well_formed(center in routable_location(), radius_m in radius()) {
        let targets = shard_prefixes_for_radius(&center, radius_m).expect("routable");
        prop_assert!(targets.contains(&prefix_of(&center)));
        prop_assert!(targets.windows(2).all(|w| w[0] < w[1]), "not sorted and unique: {targets:?}");
        for prefix in &targets {
            prop_assert_eq!(prefix.len(), SHARD_PREFIX_LENGTH);
            prop_assert!(cell_bounds(prefix).is_ok(), "{prefix} is not a geohash");
        }
    }

    /// A bigger circle never targets fewer shards: every shard of the
    /// smaller circle is a shard of the bigger one.
    #[test]
    fn a_bigger_radius_targets_a_superset(
        center in routable_location(),
        small in radius(),
        extra in 0.0f64..50_000.0,
    ) {
        let inner: BTreeSet<_> = shard_prefixes_for_radius(&center, small)
            .expect("routable").into_iter().collect();
        let outer: BTreeSet<_> = shard_prefixes_for_radius(&center, small + extra)
            .expect("routable").into_iter().collect();
        prop_assert!(inner.is_subset(&outer), "{inner:?} is not inside {outer:?}");
    }

    /// Anywhere on Earth, any radius: routing answers or refuses with a
    /// clear error. It never panics and never returns an empty list.
    #[test]
    fn routing_never_panics_anywhere(center in any_location(), radius_m in -10.0f64..600_000.0) {
        match shard_prefixes_for_radius(&center, radius_m) {
            Ok(targets) => {
                prop_assert!(radius_m > 0.0 && radius_m <= MAX_RADIUS_M);
                prop_assert!(!targets.is_empty());
            }
            Err(AppError::InvalidRadius(_)) => {
                prop_assert!(radius_m <= 0.0 || radius_m > MAX_RADIUS_M);
            }
            Err(AppError::Validation(msg)) => prop_assert!(msg.contains("rings"), "{msg}"),
            Err(other) => prop_assert!(false, "unexpected error {other:?}"),
        }
    }

    // ----------------------------------------------- geometry and SQL boxes

    /// The boxes the SQL circle queries use as a pre-filter cover the whole
    /// circle, so the exact distance check after it sees every candidate,
    /// across the antimeridian and near the poles too.
    #[test]
    fn the_sql_prefilter_boxes_cover_the_circle(
        center in any_location(),
        radius_m in 1.0f64..=MAX_RADIUS_M,
        bearing in 0.0f64..360.0,
        fraction in 0.0f64..=1.0,
    ) {
        let boxes = bounding_boxes(&center, radius_m).expect("valid radius");
        let point = destination(&center, bearing, radius_m * fraction);
        prop_assume!(distance_meters(&center, &point) <= radius_m);
        prop_assert!(
            boxes.iter().any(|b| b.contains(point.lat, point.lon)),
            "{point:?} is in the circle but in none of {boxes:?}"
        );
    }

    /// Great-circle distance is a distance: zero to itself, symmetric, never
    /// negative, never more than half the Earth's circumference.
    #[test]
    fn haversine_behaves_like_a_distance(a in any_location(), b in any_location()) {
        let ab = haversine_distance_meters(a.lat, a.lon, b.lat, b.lon);
        let ba = haversine_distance_meters(b.lat, b.lon, a.lat, a.lon);
        prop_assert!(ab >= 0.0);
        prop_assert!((ab - ba).abs() < 1e-6);
        prop_assert!(ab <= std::f64::consts::PI * EARTH_RADIUS_M + 1e-6);
        prop_assert!(haversine_distance_meters(a.lat, a.lon, a.lat, a.lon) < 1e-6);
    }

    /// The triangle inequality, with a millimetre of float tolerance.
    #[test]
    fn haversine_obeys_the_triangle_inequality(
        a in any_location(), b in any_location(), c in any_location(),
    ) {
        let d = |p: &Location, q: &Location| distance_meters(p, q);
        prop_assert!(d(&a, &c) <= d(&a, &b) + d(&b, &c) + 1e-3);
    }

    /// A point's geohash cell contains the point, and its shard is the
    /// first four characters of that geohash.
    #[test]
    fn a_point_lies_in_its_own_cell(point in any_location()) {
        let hash = encode_location(&point).expect("encodable");
        let cell = cell_bounds(&hash).expect("decodable");
        let eps = 1e-9;
        prop_assert!(point.lat >= cell.min_lat - eps && point.lat <= cell.max_lat + eps);
        prop_assert!(point.lon >= cell.min_lon - eps && point.lon <= cell.max_lon + eps);
        prop_assert_eq!(shard_prefix_of(&hash), &hash[..SHARD_PREFIX_LENGTH]);
    }

    /// Only real coordinates make a location (NaN and infinities included).
    #[test]
    fn location_accepts_exactly_the_valid_range(lat in any::<f64>(), lon in any::<f64>()) {
        let valid = (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon);
        prop_assert_eq!(Location::new(lat, lon).is_ok(), valid);
    }

    /// The worker's circle check agrees with the distance.
    #[test]
    fn alert_contains_means_within_the_radius(
        center in any_location(), point in any_location(), radius_m in 1.0f64..=MAX_RADIUS_M,
    ) {
        let alert = Alert::new(center, radius_m, AlertSeverity::Info, "t".into(), "m".into())
            .expect("valid alert");
        prop_assert_eq!(alert.contains(&point), distance_meters(&center, &point) <= radius_m);
    }

    // ---------------------------------------------------- wire formats

    /// Control frames survive a JSON round trip unchanged.
    #[test]
    fn server_messages_round_trip(
        prefix in "[0-9a-z]{4}",
        url in proptest::option::of("wss?://[a-z0-9.]{1,20}:[0-9]{2,5}"),
        lat in -90.0f64..=90.0,
        lon in -180.0f64..=180.0,
        replayed in any::<usize>(),
    ) {
        for message in [
            ServerMessage::ShardChanged { shard_prefix: prefix.clone(), ws_url: url.clone() },
            ServerMessage::Revoked,
            ServerMessage::LocationUpdated { lat, lon },
            ServerMessage::ReplayComplete { replayed },
            ServerMessage::ShardMoved { shard_prefix: prefix.clone() },
            ServerMessage::AlertCancelled {
                alert_id: Uuid::from_u128(replayed as u128),
                cancelled_at: chrono::Utc::now(),
                reason: url.clone(),
                org: Some(prefix.clone()),
            },
        ] {
            let back: ServerMessage = serde_json::from_str(&message.to_json()).expect("parses");
            prop_assert_eq!(back, message);
        }
    }

    /// An acknowledgement survives a JSON round trip unchanged.
    #[test]
    fn acks_round_trip(id in any::<u128>(), secs in 0i64..4_000_000_000, nanos in 0u32..1_000_000_000) {
        let created_at = chrono::DateTime::from_timestamp(secs, nanos).expect("in range");
        let ack = ClientMessage::Ack { alert_id: Uuid::from_u128(id), created_at };
        let json = serde_json::to_string(&ack).expect("serializes");
        prop_assert_eq!(serde_json::from_str::<ClientMessage>(&json).expect("parses"), ack);
    }

    /// Whatever a device sends, parsing it never panics.
    #[test]
    fn arbitrary_client_text_never_panics(text in ".{0,200}") {
        let _ = serde_json::from_str::<ClientMessage>(&text);
    }

    /// Control subjects round trip, and nothing else is mistaken for one.
    #[test]
    fn control_subjects_round_trip(id in any::<u128>(), junk in ".{0,80}") {
        let id = Uuid::from_u128(id);
        prop_assert_eq!(device_id_from_control_subject(&control_subject(id)), Some(id));
        // Uuid accepts several spellings (hyphenated, simple, braced), so
        // only the prefix is certain.
        if device_id_from_control_subject(&junk).is_some() {
            prop_assert!(junk.starts_with("control.device."));
        }
    }

    // ---------------------------------------------------- operator keys

    /// Each configured key identifies its own operator and nothing else
    /// identifies anyone.
    #[test]
    fn each_key_identifies_its_operator(
        entries in proptest::collection::btree_map("[a-z][a-z0-9_-]{0,10}", "[A-Za-z0-9]{8,40}", 1..6),
        stranger in "[A-Za-z0-9]{1,40}",
    ) {
        let unique_keys: BTreeSet<_> = entries.values().collect();
        prop_assume!(unique_keys.len() == entries.len());
        let csv = entries.iter().map(|(n, k)| format!("{n}:{k}")).collect::<Vec<_>>().join(",");
        let keys = ApiKeys::from_csv(&csv, false).expect("valid list");
        for (name, key) in &entries {
            prop_assert_eq!(keys.identify(key).map(|m| m.name), Some(name.as_str()));
        }
        if !unique_keys.contains(&stranger) {
            prop_assert_eq!(keys.identify(&stranger).map(|m| m.name), None);
        }
    }

    /// Parsing any `OPERATOR_API_KEYS` value never panics, and a parsed list
    /// only ever matches keys that were in it.
    #[test]
    fn any_key_list_parses_or_fails_cleanly(csv in ".{0,200}", probe in ".{0,40}") {
        if let Ok(keys) = ApiKeys::from_csv(&csv, false) {
            if keys.identify(&probe).is_some() {
                prop_assert!(!probe.is_empty());
                let listed = csv.split(',').any(|entry| split_key_entry(entry).1 == probe);
                prop_assert!(listed, "{probe:?} matched but is not in {csv:?}");
            }
        }
    }

    /// A role and an expiry written into an entry come back out of
    /// `identify` unchanged, and the key works through the last second of
    /// its expiry day and not after.
    #[test]
    fn roles_and_expiries_survive_parsing(
        name in "[a-z][a-z0-9_-]{0,10}",
        key in "[A-Za-z0-9]{8,40}",
        role in proptest::sample::select(OperatorRole::ALL.to_vec()),
        days in 0i64..40_000,
        with_expiry in any::<bool>(),
    ) {
        let date = chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap() + chrono::Days::new(days as u64);
        let head = if with_expiry {
            format!("{name};role={role};expires={date}")
        } else {
            format!("{name};role={role}")
        };
        let keys = ApiKeys::from_csv(&format!("{head}:{key}"), false).expect("valid entry");
        let found = keys.identify(&key).expect("matches");
        prop_assert_eq!(found.name, name.as_str());
        prop_assert_eq!(found.role, role);
        prop_assert_eq!(parse_key_head(&head).expect("parses").role, role);
        if with_expiry {
            let last = date.and_hms_opt(23, 59, 59).unwrap().and_utc();
            prop_assert!(!found.is_expired(last));
            prop_assert!(found.is_expired(last + chrono::Duration::seconds(1)));
        } else {
            prop_assert_eq!(found.expires_at, None);
        }
    }

    // ---------------------------------------------------- tokens

    /// A token verifies to the device it was issued for, and with any other
    /// secret it is refused.
    #[test]
    fn tokens_verify_only_with_their_secret(
        id in any::<u128>(),
        secret in "[ -~]{1,40}",
        other in "[ -~]{1,40}",
    ) {
        let id = Uuid::from_u128(id);
        let token = TokenSigner::hs256(&secret, 1).issue(id).expect("issues");
        prop_assert_eq!(TokenVerifier::hs256(&secret).verify(&token).expect("verifies"), id);
        if other != secret {
            prop_assert!(TokenVerifier::hs256(&other).verify(&token).is_err());
        }
    }

    /// Garbage is refused as unauthorized, never with a panic.
    #[test]
    fn arbitrary_tokens_are_refused(token in ".{0,300}") {
        prop_assert!(matches!(
            TokenVerifier::hs256("a-secret").verify(&token),
            Err(AppError::Unauthorized)
        ));
    }
}

// ------------------------------------------------------- shard assignment

fn pool_and_members() -> impl Strategy<Value = (Vec<String>, Vec<String>)> {
    (
        proptest::sample::subsequence(
            domain::assignment::expand_pool("tkr").expect("pool"),
            1..=32,
        ),
        proptest::collection::btree_set("ws://w[a-z0-9]{1,8}:[0-9]{2,5}", 1..8),
    )
        .prop_map(|(pool, members)| (pool, members.into_iter().collect()))
}

proptest! {
    /// Every shard of a pool is assigned to exactly one live member.
    #[test]
    fn every_shard_goes_to_exactly_one_member((pool, members) in pool_and_members()) {
        let mut seen = BTreeSet::new();
        for m in &members {
            for shard in domain::assignment::shards_for(m, &pool, &members) {
                prop_assert!(seen.insert(shard), "{} assigned twice", shard);
            }
        }
        prop_assert_eq!(seen.len(), pool.len());
    }

    /// The order of the member list does not matter, so workers that read it
    /// in different orders still agree.
    #[test]
    fn the_member_order_does_not_matter((pool, members) in pool_and_members()) {
        let mut reversed = members.clone();
        reversed.reverse();
        for shard in &pool {
            prop_assert_eq!(
                domain::assignment::owner_of(shard, &members),
                domain::assignment::owner_of(shard, &reversed)
            );
        }
    }

    /// When a member leaves, only its own shards move.
    #[test]
    fn a_leaving_member_only_moves_its_own_shards(
        (pool, members) in pool_and_members(),
        leaver in any::<proptest::sample::Index>(),
    ) {
        prop_assume!(members.len() > 1);
        let gone = members[leaver.index(members.len())].clone();
        let rest: Vec<String> = members.iter().filter(|m| **m != gone).cloned().collect();
        for shard in &pool {
            let before = domain::assignment::owner_of(shard, &members).expect("owner");
            let after = domain::assignment::owner_of(shard, &rest).expect("owner");
            if before != gone {
                prop_assert_eq!(before, after, "{} moved without need", shard);
            }
        }
    }
}

proptest! {
    /// Longitude 180 is not special: an area across it holds the same
    /// points as the same area moved to longitude 0.
    #[test]
    fn a_polygon_across_the_antimeridian_is_like_any_other(
        lat in -70.0f64..70.0,
        lon in -2.0f64..2.0,
        reaches in star(),
        (up, right) in (-2.0f64..2.0, -2.0f64..2.0),
    ) {
        let there = star_at(lat, lon + 180.0, &reaches);
        let here = star_at(lat, lon, &reaches);
        let point = moved(lat + up, lon + right, 0.0);
        prop_assert_eq!(
            there.contains(&moved(lat + up, lon + right, 180.0)),
            here.contains(&point)
        );
    }

    /// Whichever part of an area a device is in, and on whichever side of
    /// the antimeridian, its shard gets the alert and the circle around the
    /// area holds it, which is what workers of earlier versions go by.
    #[test]
    fn a_device_in_any_part_of_an_area_is_reached(
        lat in -60.0f64..60.0,
        lon in 178.0f64..182.0,
        (first, second) in (star(), star()),
        (up, right) in (-1.5f64..1.5, -1.5f64..1.5),
        (dy, dx) in (-1.0f64..1.0, -1.0f64..1.0),
    ) {
        let parts = [star_at(lat, lon, &first), star_at(lat + dy, lon + dx, &second)];
        let device = moved(lat + up, lon + right, 0.0);
        if polygon::contains(&parts, &device) {
            let (center, radius) = polygon::enclosing_circle(&parts);
            prop_assert!(distance_meters(&center, &device) <= radius);
            prop_assert!(polygon::shard_prefixes(&parts).unwrap().contains(&prefix_of(&device)));
        }
    }
}
