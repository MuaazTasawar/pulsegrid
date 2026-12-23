//! Alerts in several languages: a device that names its language gets the
//! text that suits it, live and by replay, and changes keep up with it.

mod common;

use std::time::Duration;

use common::Stack;
use reqwest::Method;
use serde_json::{json, Value};

/// Karachi, inside shard tkrt.
const CENTER: (f64, f64) = (24.8607, 67.0011);
const SOON: Duration = Duration::from_secs(10);

fn flood() -> Value {
    json!({
        "lat": CENTER.0, "lon": CENTER.1, "radius_meters": 3000,
        "severity": "critical", "title": "Flood", "message": "Leave the area",
        "language": "en",
        "translations": {
            "ur": { "title": "سیلاب", "message": "علاقہ خالی کریں" },
            "pt-BR": { "title": "Enchente", "message": "Saia da área" },
        },
    })
}

async fn post(stack: &Stack, path: &str, method: Method, body: Value) -> (u16, Value) {
    stack.operator_send(method, path, Some(body)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_device_gets_the_alert_in_its_language() {
    let stack = Stack::start().await;
    // What each device asks for, and the title and language it must get. A
    // tag that makes no sense must not cost a device its warning.
    let cases = [
        (Some("ur-PK"), "سیلاب", "ur"),
        (Some("pt_PT"), "Enchente", "pt-br"),
        (Some("fr"), "Flood", "en"),
        (Some("%21%21"), "Flood", "en"),
        (None, "Flood", "en"),
    ];
    let mut devices = Vec::new();
    for (language, title, got) in cases {
        let device = stack.register(CENTER.0, CENTER.1).await;
        let mut socket = stack.connect_in(&device, language).await;
        socket.finish_replay().await;
        devices.push((device, socket, language, title, got));
    }

    let (status, sent) = post(&stack, "/alerts", Method::POST, flood()).await;
    assert_eq!(status, 200, "{sent}");
    let id = sent["alert_id"].as_str().expect("alert_id").to_owned();

    for (_, socket, language, title, got) in &mut devices {
        let alert = socket.next_alert(SOON).await.expect("the alert, live");
        assert_eq!(alert["id"], id.as_str());
        assert_eq!(alert["title"], *title, "{language:?}");
        assert_eq!(alert["language"], *got, "{language:?}");
        // Only a device that said nothing usable gets them all.
        let all = matches!(language, None | Some("%21%21"));
        assert_eq!(alert.get("translations").is_some(), all, "{language:?}");
    }

    // The same by replay: the devices acknowledged nothing.
    for (device, socket, language, title, _) in devices {
        drop(socket);
        let replay = stack
            .connect_in(&device, language)
            .await
            .finish_replay()
            .await;
        let alert = replay.alerts.iter().find(|a| a["id"] == id.as_str());
        assert_eq!(alert.expect("replayed")["title"], title, "{language:?}");
    }

    let (_, stored) = stack
        .operator_send(Method::GET, &format!("/alerts/{id}"), None)
        .await;
    assert_eq!(stored["alert"]["language"], "en", "{stored}");
    assert_eq!(
        stored["alert"]["translations"]["pt-br"]["title"], "Enchente",
        "{stored}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_text_needs_new_translations() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect_in(&device, Some("ur")).await;
    socket.finish_replay().await;

    let mut later = flood();
    later["send_at"] = json!((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339());
    let (_, scheduled) = post(&stack, "/alerts", Method::POST, later).await;
    let (_, sent) = post(&stack, "/alerts", Method::POST, flood()).await;
    let path = |answer: &Value| format!("/alerts/{}", answer["alert_id"].as_str().unwrap());
    let first = socket.next_alert(SOON).await.expect("the alert");
    assert_eq!(first["title"], "سیلاب");

    // Devices in other languages would keep the old wording.
    for alert in [&scheduled, &sent] {
        let change = json!({ "message": "Go north" });
        let (status, body) = post(&stack, &path(alert), Method::PATCH, change).await;
        assert_eq!(status, 400, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("translations"),
            "{body}"
        );
    }

    // Anything else can change alone, and the translations stay.
    let (status, body) = post(
        &stack,
        &path(&sent),
        Method::PATCH,
        json!({"severity": "info"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let update = socket.next_alert(SOON).await.expect("revision 2");
    assert_eq!(
        (&update["severity"], &update["title"]),
        (&json!("info"), &first["title"])
    );

    let change = json!({
        "message": "Go north",
        "translations": { "ur": { "title": "سیلاب", "message": "شمال کی طرف جائیں" } },
    });
    for (alert, revision) in [(&scheduled, 1), (&sent, 3)] {
        let (status, body) = post(&stack, &path(alert), Method::PATCH, change.clone()).await;
        assert_eq!(
            (status, &body["revision"]),
            (200, &json!(revision)),
            "{body}"
        );
    }
    let update = socket.next_alert(SOON).await.expect("revision 3");
    assert_eq!(update["message"], "شمال کی طرف جائیں");

    // Removing them leaves the main text for everyone.
    let (status, body) = post(
        &stack,
        &path(&sent),
        Method::PATCH,
        json!({"title": "Over", "translations": {}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let update = socket.next_alert(SOON).await.expect("revision 4");
    assert_eq!(
        (&update["title"], &update["language"]),
        (&json!("Over"), &json!("en"))
    );

    let mut bad = flood();
    bad["language"] = json!("ur");
    let (status, body) = post(&stack, "/alerts", Method::POST, bad).await;
    assert_eq!(status, 400, "{body}");
}
