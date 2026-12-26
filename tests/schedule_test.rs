//! Alerts scheduled for later: they reach no device before their time, go
//! out once when it comes, and can be changed or called off until then.

mod common;

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use common::{Frame, Socket, Stack};
use reqwest::Method;
use serde_json::{json, Value};

/// Karachi, inside shard tkrt.
const CENTER: (f64, f64) = (24.8607, 67.0011);

fn in_seconds(seconds: i64) -> DateTime<Utc> {
    Utc::now() + chrono::Duration::seconds(seconds)
}

async fn schedule(stack: &Stack, title: &str, send_at: DateTime<Utc>) -> String {
    let (status, body) = stack
        .operator_send(
            Method::POST,
            "/alerts",
            Some(json!({
                "lat": CENTER.0, "lon": CENTER.1, "radius_meters": 3000,
                "severity": "warning", "title": title, "message": "scheduled by the test suite",
                "expires_in_seconds": 600,
                "send_at": send_at.to_rfc3339(),
            })),
        )
        .await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["status"], "scheduled", "{body}");
    assert_eq!(body["shards_targeted"], 1, "{body}");
    body["alert_id"].as_str().expect("alert_id").to_owned()
}

async fn details(stack: &Stack, id: &str) -> Value {
    let (status, body) = stack
        .operator_send(Method::GET, &format!("/alerts/{id}"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    body
}

fn time(value: &Value) -> DateTime<Utc> {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not a time: {value}"))
        .parse()
        .expect("RFC 3339 time")
}

/// Every alert and cancellation the socket receives within `window`.
async fn collect(socket: &mut Socket, window: Duration) -> (Vec<Value>, Vec<Value>) {
    let until = tokio::time::Instant::now() + window;
    let mut alerts = Vec::new();
    let mut cancellations = Vec::new();
    loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match socket.next_frame(left).await {
            Some(Frame::Alert(alert)) => alerts.push(alert),
            Some(Frame::Control(control)) if control["type"] == "alert_cancelled" => {
                cancellations.push(control)
            }
            Some(Frame::Control(_)) => {}
            Some(Frame::Closed) | None => break,
        }
    }
    (alerts, cancellations)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_alert_goes_out_at_its_time_and_not_before() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    let send_at = in_seconds(4);
    let id = schedule(&stack, "later", send_at).await;

    let waiting = details(&stack, &id).await;
    assert_eq!(waiting["alert"]["status"], "scheduled", "{waiting}");
    assert!(waiting["alert"]["sent_at"].is_null(), "{waiting}");
    assert_eq!(waiting["deliveries"], json!([]), "{waiting}");
    let created = time(&waiting["alert"]["created_at"]);
    assert_eq!(time(&waiting["alert"]["send_at"]), created);
    assert!(
        (created - send_at).num_milliseconds().abs() < 1,
        "{waiting}"
    );
    // The expiry counts from the send time, not from the request.
    assert_eq!(
        time(&waiting["alert"]["expires_at"]) - created,
        chrono::Duration::seconds(600)
    );

    assert!(
        socket.next_alert(Duration::from_secs(2)).await.is_none(),
        "a scheduled alert arrived before its time"
    );
    let alert = socket
        .next_alert(Duration::from_secs(10))
        .await
        .expect("the alert went out when it was due");
    let arrived = Utc::now();
    assert_eq!(alert["id"], id.as_str());
    assert_eq!(alert["title"], "later");
    assert!(alert.get("revision").is_none(), "{alert}");
    assert!(arrived >= send_at, "it arrived {arrived}, before {send_at}");
    assert_eq!(
        time(&alert["created_at"]),
        created,
        "devices see the send time"
    );

    // The device can have the alert before the coordinator has stored what it
    // sent, so give the record a moment.
    let mut sent = details(&stack, &id).await;
    for _ in 0..50 {
        if sent["deliveries"] != json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        sent = details(&stack, &id).await;
    }
    assert_eq!(sent["alert"]["status"], "active", "{sent}");
    assert!(time(&sent["alert"]["sent_at"]) >= created, "{sent}");
    assert_eq!(sent["deliveries"][0]["shard_prefix"], "tkrt", "{sent}");
    assert_eq!(sent["deliveries"][0]["devices_in_radius"], 1, "{sent}");

    // It is stored like any other: a device that was not there is sent it.
    let late = stack.register(CENTER.0, CENTER.1).await;
    let replay = stack.connect(&late).await.finish_replay().await;
    assert!(
        replay.alert_ids.contains(&id),
        "not replayed: {:?}",
        replay.alert_ids
    );

    // A time that has passed, or is too far ahead, is refused.
    for (when, why) in [
        (in_seconds(-60), "in the past"),
        (in_seconds(31 * 24 * 3600), "too far ahead"),
    ] {
        let (status, body) = stack
            .operator_send(
                Method::POST,
                "/alerts",
                Some(json!({
                    "lat": CENTER.0, "lon": CENTER.1, "radius_meters": 3000,
                    "severity": "info", "title": "t", "message": "m",
                    "send_at": when.to_rfc3339(),
                })),
            )
            .await;
        assert_eq!(status, 400, "{why}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_alert_can_be_changed_or_called_off_before_it_is_due() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    let changed = schedule(&stack, "first draft", in_seconds(4)).await;
    let called_off = schedule(&stack, "called off", in_seconds(4)).await;

    // Changed in place: still scheduled, still revision 1, moved by 2 s,
    // and its expiry moves with it.
    let new_time = in_seconds(6);
    let (status, body) = stack
        .operator_send(
            Method::PATCH,
            &format!("/alerts/{changed}"),
            Some(json!({ "title": "final", "send_at": new_time.to_rfc3339() })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "scheduled", "{body}");
    assert_eq!(body["revision"], 1, "{body}");
    assert_eq!(body["shards_published"], 0, "{body}");
    let moved = details(&stack, &changed).await;
    let created = time(&moved["alert"]["created_at"]);
    assert!((created - new_time).num_milliseconds().abs() < 1, "{moved}");
    assert_eq!(
        time(&moved["alert"]["expires_at"]) - created,
        chrono::Duration::seconds(600)
    );

    // Called off: no device is told, because none has it.
    let (status, body) = stack
        .operator_send(Method::POST, &format!("/alerts/{called_off}/cancel"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "cancelled", "{body}");
    assert_eq!(body["shards_published"], 0, "{body}");

    let (alerts, cancellations) = collect(&mut socket, Duration::from_secs(12)).await;
    let ids: Vec<&str> = alerts.iter().filter_map(|a| a["id"].as_str()).collect();
    assert_eq!(ids, [changed.as_str()], "{alerts:?}");
    assert_eq!(alerts[0]["title"], "final");
    assert!(alerts[0].get("revision").is_none(), "{}", alerts[0]);
    assert!(cancellations.is_empty(), "{cancellations:?}");

    let off = details(&stack, &called_off).await;
    assert_eq!(off["alert"]["status"], "cancelled", "{off}");
    assert!(off["alert"]["sent_at"].is_null(), "{off}");
    assert_eq!(off["deliveries"], json!([]), "{off}");

    // Once it is out, it changes like any other alert, but its send time
    // cannot change any more.
    let (status, body) = stack
        .operator_send(
            Method::PATCH,
            &format!("/alerts/{changed}"),
            Some(json!({ "send_at": in_seconds(60).to_rfc3339() })),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = stack
        .operator_send(
            Method::PATCH,
            &format!("/alerts/{changed}"),
            Some(json!({ "severity": "critical" })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["revision"], 2, "{body}");
    let update = socket
        .next_alert(Duration::from_secs(10))
        .await
        .expect("the update reached the device");
    assert_eq!(update["revision"], 2, "{update}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_coordinators_send_each_scheduled_alert_once() {
    let stack = Stack::start().await;
    let _second = stack.add_coordinator().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    let send_at = in_seconds(3);
    let mut ids = Vec::new();
    for n in 0..6 {
        ids.push(schedule(&stack, &format!("once {n}"), send_at).await);
    }

    let (alerts, _) = collect(&mut socket, Duration::from_secs(10)).await;
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for alert in &alerts {
        *seen.entry(alert["id"].as_str().expect("id")).or_default() += 1;
    }
    for id in &ids {
        assert_eq!(seen.get(id.as_str()), Some(&1), "{id}: {seen:?}");
    }
    assert_eq!(seen.len(), ids.len(), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduled_alert_due_while_nats_is_down_goes_out_when_it_is_back() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    // Far enough ahead that NATS is surely down when it is due.
    let send_at = in_seconds(8);
    let id = schedule(&stack, "during an outage", send_at).await;
    stack.stop_nats().await;
    assert!(
        Utc::now() < send_at,
        "stopping NATS took too long for this test"
    );
    tokio::time::sleep((send_at - Utc::now()).to_std().unwrap() + Duration::from_secs(4)).await;

    // Due, taken, and not yet published anywhere.
    let stuck = details(&stack, &id).await;
    assert_eq!(stuck["alert"]["status"], "active", "{stuck}");
    assert_eq!(stuck["deliveries"], json!([]), "{stuck}");

    stack.start_nats().await;
    stack.wait_ready_status(200, Duration::from_secs(60)).await;
    let alert = socket
        .next_alert(Duration::from_secs(45))
        .await
        .expect("the alert went out once NATS was back");
    assert_eq!(alert["id"], id.as_str());

    // The device may have it from the worker catching up on the stream
    // before the scheduler's next try records the shard.
    let until = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let sent = details(&stack, &id).await;
        if sent["deliveries"][0]["shard_prefix"] == "tkrt" {
            break;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "never recorded as sent: {sent}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
