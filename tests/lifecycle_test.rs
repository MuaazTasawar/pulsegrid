//! The life of an alert after it was sent: it can be updated, cancelled or
//! expire, and the devices hear of it whether or not they were connected.

mod common;

use std::time::Duration;

use common::{Frame, Stack};
use reqwest::Method;
use serde_json::{json, Value};
use uuid::Uuid;

/// Karachi, inside shard tkrt.
const CENTER: (f64, f64) = (24.8607, 67.0011);
/// About 6.7 km south of CENTER: the same shard, but outside a 3 km circle.
const OUTSIDE: (f64, f64) = (24.8000, 67.0011);
const SOON: Duration = Duration::from_secs(10);

async fn send(stack: &Stack, expires_in_seconds: Option<i64>) -> String {
    let mut body = json!({
        "lat": CENTER.0, "lon": CENTER.1, "radius_meters": 3000,
        "severity": "critical", "title": "flood", "message": "leave the area",
    });
    if let Some(seconds) = expires_in_seconds {
        body["expires_in_seconds"] = json!(seconds);
    }
    let (status, sent) = stack
        .operator_send(Method::POST, "/alerts", Some(body))
        .await;
    assert_eq!(status, 200, "{sent}");
    sent["alert_id"].as_str().expect("alert_id").to_owned()
}

async fn update(stack: &Stack, id: &str, body: Value) -> (u16, Value) {
    stack
        .operator_send(Method::PATCH, &format!("/alerts/{id}"), Some(body))
        .await
}

async fn cancel(stack: &Stack, id: &str, body: Option<Value>) -> (u16, Value) {
    stack
        .operator_send(Method::POST, &format!("/alerts/{id}/cancel"), body)
        .await
}

async fn details(stack: &Stack, id: &str) -> Value {
    let (status, body) = stack
        .operator_send(Method::GET, &format!("/alerts/{id}"), None)
        .await;
    assert_eq!(status, 200, "{body}");
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connected_devices_hear_of_updates_and_cancellations() {
    let stack = Stack::start().await;
    let inside = stack.register(CENTER.0, CENTER.1).await;
    let outside = stack.register(OUTSIDE.0, OUTSIDE.1).await;
    let mut near = stack.connect(&inside).await;
    let mut far = stack.connect(&outside).await;
    near.finish_replay().await;
    far.finish_replay().await;

    let id = send(&stack, None).await;
    let first = near.next_alert(SOON).await.expect("the alert");
    assert_eq!(first["id"], id.as_str());
    assert!(first.get("revision").is_none(), "{first}");

    // An update: the same alert, changed only where asked.
    let (status, updated) = update(
        &stack,
        &id,
        json!({"severity": "warning", "expires_in_seconds": 600}),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["revision"], 2);
    assert_eq!(updated["status"], "active");
    let second = near.next_alert(SOON).await.expect("the update");
    assert_eq!(second["id"], id.as_str());
    assert_eq!(second["revision"], 2);
    assert_eq!(second["severity"], "warning");
    assert_eq!(second["title"], "flood");
    assert_eq!(second["created_at"], first["created_at"]);
    assert!(second["updated_at"].is_string() && second["expires_at"].is_string());

    // The cancellation also reaches the rest of the shard: a device there
    // may have received the alert and moved since. The update did not.
    let (status, cancelled) = cancel(&stack, &id, Some(json!({"reason": "false alarm"}))).await;
    assert_eq!(status, 200, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    let notice = near.next_cancellation(SOON).await.expect("cancellation");
    assert_eq!(notice["alert_id"], id.as_str());
    assert_eq!(notice["reason"], "false alarm");
    match far.next_frame(SOON).await {
        Some(Frame::Control(control)) => assert_eq!(control, notice),
        other => panic!("expected only the cancellation, got {other:?}"),
    }

    // A cancelled alert stays as it is; cancelling again repeats the news.
    let (status, refused) = update(&stack, &id, json!({"title": "flood again"})).await;
    assert_eq!(status, 409, "{refused}");
    let (status, _) = cancel(&stack, &id, Some(json!({"reason": "another reason"}))).await;
    assert_eq!(status, 200);
    assert_eq!(near.next_cancellation(SOON).await, Some(notice.clone()));

    let stored = details(&stack, &id).await;
    assert_eq!(stored["alert"]["status"], "cancelled");
    assert_eq!(stored["alert"]["cancel_reason"], "false alarm");
    assert_eq!(stored["alert"]["revision"], 2);
    // One device got the alert; its update is not counted as another.
    assert_eq!(stored["live_stats"]["delivered"], 1, "{stored}");

    // Who did it.
    let (_, trail) = stack
        .operator_send(Method::GET, &format!("/admin/audit?target={id}"), None)
        .await;
    let actions: Vec<&str> = trail
        .as_array()
        .expect("audit entries")
        .iter()
        .map(|e| e["action"].as_str().expect("action"))
        .collect();
    assert_eq!(
        actions,
        [
            "alert.cancel",
            "alert.cancel",
            "alert.update",
            "alert.dispatch"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_that_was_away_is_told_what_became_of_its_alerts() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    // It receives and acknowledges two alerts, then goes offline.
    let kept = send(&stack, None).await;
    let dropped = send(&stack, None).await;
    for _ in 0..2 {
        let alert = socket.next_alert(SOON).await.expect("the alert");
        socket.ack(&alert).await;
    }
    socket.close_cleanly().await.expect("close");

    // Meanwhile one is updated twice, one is cancelled, and a third comes
    // and goes without the device ever knowing.
    for title in ["flood, rising", "flood, falling"] {
        let (status, _) = update(&stack, &kept, json!({ "title": title })).await;
        assert_eq!(status, 200);
    }
    assert_eq!(cancel(&stack, &dropped, None).await.0, 200);
    let unseen = send(&stack, None).await;
    assert_eq!(cancel(&stack, &unseen, None).await.0, 200);

    let mut socket = stack.connect(&device).await;
    let replay = socket.finish_replay().await;
    assert_eq!(replay.alert_ids, std::slice::from_ref(&kept));
    assert_eq!(replay.alerts[0]["title"], "flood, falling");
    assert_eq!(replay.alerts[0]["revision"], 3);
    assert_eq!(replay.reported, 1);
    let cancelled: Vec<&str> = replay
        .cancellations
        .iter()
        .map(|c| c["alert_id"].as_str().expect("alert_id"))
        .collect();
    assert_eq!(cancelled, [dropped.as_str(), unseen.as_str()]);

    // Having acknowledged the newest news, it is not told again.
    let last = replay.cancellations.last().expect("a cancellation");
    socket
        .ack(&json!({"id": last["alert_id"], "created_at": last["cancelled_at"]}))
        .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    socket.close_cleanly().await.expect("close");
    let mut socket = stack.connect(&device).await;
    let replay = socket.finish_replay().await;
    assert!(replay.alerts.is_empty(), "{:?}", replay.alerts);
    assert!(replay.cancellations.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_alert_is_not_replayed_and_cannot_be_updated() {
    let stack = Stack::start().await;
    let short = send(&stack, Some(1)).await;
    let extended = send(&stack, Some(60)).await;
    let (status, _) = update(&stack, &extended, json!({"expires_in_seconds": 600})).await;
    assert_eq!(status, 200);
    tokio::time::sleep(Duration::from_millis(1500)).await;

    assert_eq!(details(&stack, &short).await["alert"]["status"], "expired");
    let (status, body) = update(&stack, &short, json!({"expires_in_seconds": 600})).await;
    assert_eq!(status, 409, "{body}");

    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    let replay = socket.finish_replay().await;
    assert_eq!(replay.alert_ids, [extended]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_that_make_no_sense_are_refused() {
    let stack = Stack::start().await;
    let id = send(&stack, None).await;
    let nobody = Uuid::new_v4().to_string();

    assert_eq!(update(&stack, &nobody, json!({"title": "t"})).await.0, 404);
    assert_eq!(cancel(&stack, &nobody, None).await.0, 404);
    assert_eq!(update(&stack, &id, json!({})).await.0, 400);
    // The area is fixed: an attempt to change it is refused, not ignored.
    let moved = json!({"title": "t", "radius_meters": 10});
    assert_eq!(update(&stack, &id, moved).await.0, 422);
    assert_eq!(
        cancel(&stack, &id, Some(json!({"reason": ""}))).await.0,
        400
    );
    let forever = json!({"expires_in_seconds": i64::MAX});
    assert_eq!(update(&stack, &id, forever).await.0, 400);

    let after = details(&stack, &id).await;
    assert_eq!(after["alert"]["status"], "active");
    assert!(after["alert"].get("revision").is_none(), "{after}");
}
