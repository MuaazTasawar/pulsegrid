//! Alerts whose area is a polygon: routing, delivery, replay, storage and
//! the dashboard's device list, against the real services.

mod common;

use std::time::Duration;

use common::{spawn_pool_worker, Stack};
use reqwest::Method;
use serde_json::{json, Value};

/// A right triangle inside shard tkrt, about 25 km by 17 km. The circle
/// around it reaches the neighbouring shards; the triangle does not.
fn triangle() -> Value {
    json!([[24.80, 66.85], [24.80, 67.10], [24.95, 66.85]])
}
/// Near the triangle's right angle.
const INSIDE: (f64, f64) = (24.82, 66.90);
/// Beyond the long edge: inside the circle around the triangle, and in the
/// same shard, but not in the triangle.
const OUTSIDE: (f64, f64) = (24.93, 67.08);

async fn send_polygon(stack: &Stack, polygon: Value) -> (u16, Value) {
    stack
        .operator_send(
            Method::POST,
            "/alerts",
            Some(json!({
                "polygon": polygon,
                "severity": "warning",
                "title": "polygon test",
                "message": "sent by the test suite",
            })),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_polygon_alert_reaches_the_devices_inside_it_and_only_those() {
    let stack = Stack::start().await;
    let inside = stack.register(INSIDE.0, INSIDE.1).await;
    let outside = stack.register(OUTSIDE.0, OUTSIDE.1).await;
    let mut inside_socket = stack.connect(&inside).await;
    let mut outside_socket = stack.connect(&outside).await;
    inside_socket.finish_replay().await;
    outside_socket.finish_replay().await;

    let (status, sent) = send_polygon(&stack, triangle()).await;
    assert_eq!(status, 200, "{sent}");
    let alert_id = sent["alert_id"].as_str().expect("alert_id").to_owned();
    assert_eq!(sent["shards_targeted"], 1, "{sent}");
    assert_eq!(sent["per_shard"][0]["shard_prefix"], "tkrt");
    // Postgres counts the same devices the workers deliver to.
    assert_eq!(sent["devices_in_radius"], 1, "{sent}");
    assert_eq!(sent["devices_in_targeted_shards"], 2, "{sent}");

    let received = inside_socket
        .next_alert(Duration::from_secs(10))
        .await
        .expect("the device inside the polygon must receive the alert");
    assert_eq!(received["id"], alert_id.as_str());
    assert_eq!(received["polygon"], triangle());
    match outside_socket.next_frame(Duration::from_secs(2)).await {
        None => {}
        other => panic!("the device outside the polygon received {other:?}"),
    }

    // Stored with its polygon.
    let (status, stored) = stack
        .operator_send(Method::GET, &format!("/alerts/{alert_id}"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(stored["alert"]["polygon"], triangle());

    // Devices that connect later get it by replay, again only inside.
    let late_inside = stack.register(INSIDE.0 + 0.01, INSIDE.1).await;
    let late_outside = stack.register(OUTSIDE.0, OUTSIDE.1 - 0.01).await;
    let mut socket = stack.connect(&late_inside).await;
    let replay = socket.finish_replay().await;
    assert!(
        replay.alerts.iter().any(|a| a["id"] == alert_id.as_str()),
        "{:?}",
        replay.alerts
    );
    let mut socket = stack.connect(&late_outside).await;
    let replay = socket.finish_replay().await;
    assert!(
        replay.alerts.iter().all(|a| a["id"] != alert_id.as_str()),
        "{:?}",
        replay.alerts
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_alert_covers_several_islands_across_longitude_180() {
    let stack = Stack::start().await;
    // Fiji: a box around Taveuni, which longitude 180 runs through, and one
    // west of it, with open sea between them.
    let area = json!([
        [
            [-17.1, 179.8],
            [-17.1, -179.7],
            [-16.6, -179.7],
            [-16.6, 179.8]
        ],
        [
            [-17.0, 178.8],
            [-17.0, 179.2],
            [-16.6, 179.2],
            [-16.6, 178.8]
        ],
    ]);
    let spots = [
        ((-16.9, 179.9), true),
        ((-16.9, -179.9), true),
        ((-16.8, 179.0), true),
        ((-16.8, 179.5), false),
        ((-16.8, -179.6), false),
    ];
    let mut shards: Vec<String> = spots
        .iter()
        .map(|((lat, lon), _)| {
            let location = domain::Location::new(*lat, *lon).unwrap();
            domain::geo::shard_prefix_of(&domain::geo::encode_location(&location).unwrap())
        })
        .collect();
    shards.sort();
    shards.dedup();
    let _worker = spawn_pool_worker(&stack, "fiji", &shards.join(",")).await;

    let mut sockets = Vec::new();
    for ((lat, lon), inside) in spots {
        let device = stack.register(lat, lon).await;
        let mut socket = stack.connect(&device).await;
        socket.finish_replay().await;
        sockets.push((socket, lon, inside));
    }

    let (status, sent) = stack
        .operator_send(
            Method::POST,
            "/alerts",
            Some(json!({
                "polygons": area, "severity": "critical",
                "title": "Tsunami", "message": "Go to high ground",
            })),
        )
        .await;
    assert_eq!(status, 200, "{sent}");
    assert_eq!(sent["devices_in_radius"], 3, "{sent}");
    let path = format!("/alerts/{}", sent["alert_id"].as_str().expect("alert_id"));

    // An update is made from what Postgres holds, so it shows that the whole
    // area was stored.
    let change = json!({ "severity": "info" });
    let (status, body) = stack
        .operator_send(Method::PATCH, &path, Some(change))
        .await;
    assert_eq!(status, 200, "{body}");
    for (socket, lon, inside) in &mut sockets {
        if *inside {
            for severity in ["critical", "info"] {
                let alert = socket.next_alert(Duration::from_secs(10)).await;
                let alert = alert.unwrap_or_else(|| panic!("nothing at longitude {lon}"));
                assert_eq!(alert["severity"], severity);
                assert_eq!(alert["polygons"], area);
                assert!(alert.get("polygon").is_none());
            }
        } else if let Some(other) = socket.next_frame(Duration::from_secs(1)).await {
            panic!("the device at longitude {lon} received {other:?}");
        }
    }

    let text = "-17.1,179.8;-17.1,-179.7;-16.6,-179.7;-16.6,179.8|-17,178.8;-17,179.2;-16.6,179.2;-16.6,178.8";
    let listed: Value = stack
        .operator_get(&format!("/dashboard/devices?polygon={text}"))
        .send()
        .await
        .expect("devices request")
        .json()
        .await
        .expect("devices json");
    assert_eq!(
        listed["devices"].as_array().map(Vec::len),
        Some(3),
        "{listed}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dashboard_lists_the_devices_inside_a_polygon() {
    let stack = Stack::start().await;
    let inside = stack.register(INSIDE.0, INSIDE.1).await;
    let outside = stack.register(OUTSIDE.0, OUTSIDE.1).await;

    let corners = "24.80,66.85;24.80,67.10;24.95,66.85";
    let body: Value = stack
        .operator_get(&format!("/dashboard/devices?polygon={corners}"))
        .send()
        .await
        .expect("devices request")
        .error_for_status()
        .expect("devices status")
        .json()
        .await
        .expect("devices json");
    let ids: Vec<&str> = body["devices"]
        .as_array()
        .expect("a devices array")
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert_eq!(ids, vec![inside.id.to_string().as_str()], "{body}");
    assert!(!ids.contains(&outside.id.to_string().as_str()));

    for bad in [
        "/dashboard/devices?polygon=0,0;1,1",
        "/dashboard/devices?polygon=0,0;2,2;2,0;0,1",
        "/dashboard/devices?polygon=24.80,66.85;24.80,67.10;24.95,66.85&lat=1&lon=1&radius_meters=10",
    ] {
        let status = stack.operator_get(bad).send().await.expect("request").status();
        assert_eq!(status, 400, "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_polygons_are_refused_and_nothing_is_stored() {
    let stack = Stack::start().await;
    for bad in [
        json!([[0, 0], [1, 1]]),
        json!([[0, 0], [2, 2], [2, 0], [0, 1]]),
        json!([[80, 0], [80, 120], [80, -120]]),
        json!([[0, 0], [0, 10], [10, 10]]),
        json!("24.8,66.8;24.8,67;24.9,66.8"),
    ] {
        let (status, body) = send_polygon(&stack, bad.clone()).await;
        assert!(status == 400 || status == 422, "{bad}: {status} {body}");
    }
    let (status, body) = stack
        .operator_send(
            Method::POST,
            "/alerts",
            Some(json!({
                "polygon": triangle(), "lat": 24.8, "lon": 66.9, "radius_meters": 1000,
                "severity": "info", "title": "t", "message": "m",
            })),
        )
        .await;
    assert_eq!(status, 400, "{body}");

    let (_, list) = stack.operator_send(Method::GET, "/alerts", None).await;
    assert_eq!(list.as_array().map(Vec::len), Some(0), "{list}");
}
