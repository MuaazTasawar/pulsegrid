//! Controlled device registration: with DEVICE_ENROLMENT=key a device needs
//! an enrolment key that an admin made, and the key's limits hold.

mod common;

use std::time::Duration;

use common::{Frame, Stack};
use reqwest::Method;
use serde_json::{json, Value};
use uuid::Uuid;

/// Karachi, inside shard tkrt.
const CENTER: (f64, f64) = (24.8607, 67.0011);

async fn controlled() -> Stack {
    Stack::start_with(&[("DEVICE_ENROLMENT", "key".to_owned())]).await
}

async fn keys(stack: &Stack) -> Vec<Value> {
    let (status, body) = stack
        .operator_send(Method::GET, "/admin/enrolment-keys", None)
        .await;
    assert_eq!(status, 200, "{body}");
    body.as_array().expect("a list").clone()
}

async fn key_named(stack: &Stack, name: &str) -> Value {
    keys(stack)
        .await
        .into_iter()
        .find(|k| k["name"] == name)
        .unwrap_or_else(|| panic!("no key named {name}"))
}

async fn create(stack: &Stack, body: Value) -> (u16, Value) {
    stack
        .operator_send(Method::POST, "/admin/enrolment-keys", Some(body))
        .await
}

async fn revoke(stack: &Stack, id: &str, body: Option<Value>) -> (u16, Value) {
    stack
        .operator_send(
            Method::POST,
            &format!("/admin/enrolment-keys/{id}/revoke"),
            body,
        )
        .await
}

async fn refused_metric(stack: &Stack, reason: &str) -> u64 {
    let text = stack
        .http
        .get(stack.url("/metrics"))
        .send()
        .await
        .expect("metrics")
        .text()
        .await
        .expect("metrics text");
    let line = format!("pulsegrid_device_registrations_refused_total{{reason=\"{reason}\"}}");
    text.lines()
        .find_map(|l| l.strip_prefix(&line))
        .map(|v| v.trim().parse().expect("a number"))
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registration_needs_a_valid_key_when_it_is_controlled() {
    let stack = controlled().await;

    let (status, body) = stack.try_register(CENTER.0, CENTER.1, None).await;
    assert_eq!(status, 401, "no key: {body}");
    assert!(body["error"].as_str().unwrap().contains("X-Enrolment-Key"));
    let well_formed_but_unknown = format!("pgek_{}", "A".repeat(43));
    for bad in ["nonsense", well_formed_but_unknown.as_str()] {
        let (status, _) = stack.try_register(CENTER.0, CENTER.1, Some(bad)).await;
        assert_eq!(status, 401, "key {bad:?}");
    }
    assert_eq!(refused_metric(&stack, "missing").await, 1);
    assert_eq!(refused_metric(&stack, "invalid").await, 2);

    // An admin makes a key. It is in this answer and nowhere else.
    let (status, created) = create(&stack, json!({ "name": "field team" })).await;
    assert_eq!(status, 201, "{created}");
    let key = created["key"].as_str().expect("key").to_owned();
    assert!(key.starts_with("pgek_"));
    assert_eq!(created["status"], "active");
    assert_eq!(created["devices_enrolled"], 0);
    assert_eq!(created["created_by"], "alice");
    assert!(key.starts_with(created["key_prefix"].as_str().unwrap()));

    // A device registers with it and works like any other.
    let (status, registered) = stack.try_register(CENTER.0, CENTER.1, Some(&key)).await;
    assert_eq!(status, 200, "{registered}");
    let device = common::Device {
        id: registered["device_id"].as_str().unwrap().parse().unwrap(),
        token: registered["token"].as_str().unwrap().to_owned(),
    };
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;
    let alert = stack.send_alert(CENTER.0, CENTER.1, 3_000.0).await;
    let got = socket
        .next_alert(Duration::from_secs(10))
        .await
        .expect("the enrolled device gets the alert");
    assert_eq!(got["id"], alert["alert_id"]);

    // The list counts it and never shows the key.
    let listed = key_named(&stack, "field team").await;
    assert_eq!(listed["devices_enrolled"], 1);
    assert_eq!(listed["id"], created["id"]);
    assert!(listed.get("key").is_none(), "{listed}");
    let all = serde_json::to_string(&keys(&stack).await).unwrap();
    assert!(!all.contains(&key), "a listing gave the key away");

    // The audit trail has it.
    let (_, audit) = stack
        .operator_send(
            Method::GET,
            "/admin/audit?action=enrolment_key.create",
            None,
        )
        .await;
    assert_eq!(audit[0]["target"], created["id"]);
    assert_eq!(audit[0]["operator"], "alice");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_runs_out_expires_and_can_be_revoked() {
    let stack = controlled().await;

    // Five places, twenty devices trying at once: exactly five get in.
    let (_, limited) = create(&stack, json!({ "name": "batch", "max_devices": 5 })).await;
    let key = limited["key"].as_str().unwrap().to_owned();
    let attempts = (0..20).map(|_| stack.try_register(CENTER.0, CENTER.1, Some(&key)));
    let statuses: Vec<u16> = futures_util::future::join_all(attempts)
        .await
        .into_iter()
        .map(|(status, _)| status)
        .collect();
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        5,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 401).count(),
        15,
        "{statuses:?}"
    );
    let batch = key_named(&stack, "batch").await;
    assert_eq!(batch["devices_enrolled"], 5);
    assert_eq!(batch["status"], "used_up");

    // A key that has expired is refused.
    let (_, short) = create(&stack, json!({ "name": "short", "expires_in_seconds": 1 })).await;
    let short_key = short["key"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let (status, _) = stack
        .try_register(CENTER.0, CENTER.1, Some(&short_key))
        .await;
    assert_eq!(status, 401);
    assert_eq!(key_named(&stack, "short").await["status"], "expired");

    // A revoked key is refused; revoking again is harmless.
    let (_, open) = create(&stack, json!({ "name": "to revoke" })).await;
    let open_key = open["key"].as_str().unwrap().to_owned();
    let id = open["id"].as_str().unwrap().to_owned();
    let (status, _) = stack
        .try_register(CENTER.0, CENTER.1, Some(&open_key))
        .await;
    assert_eq!(status, 200);
    let (status, first) = revoke(&stack, &id, None).await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["status"], "revoked");
    assert_eq!(first["devices_revoked"], 0);
    let (status, _) = stack
        .try_register(CENTER.0, CENTER.1, Some(&open_key))
        .await;
    assert_eq!(status, 401);
    let (status, second) = revoke(&stack, &id, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        second["revoked_at"], first["revoked_at"],
        "the first time is kept"
    );

    let (status, _) = revoke(&stack, &Uuid::new_v4().to_string(), None).await;
    assert_eq!(status, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoking_a_key_with_its_devices_cuts_them_off() {
    let stack = controlled().await;
    let (_, leaked) = create(&stack, json!({ "name": "leaked" })).await;
    let (_, other) = create(&stack, json!({ "name": "other" })).await;
    let leaked_key = leaked["key"].as_str().unwrap().to_owned();
    let other_key = other["key"].as_str().unwrap().to_owned();

    let mut enrolled = Vec::new();
    for _ in 0..2 {
        let (status, body) = stack
            .try_register(CENTER.0, CENTER.1, Some(&leaked_key))
            .await;
        assert_eq!(status, 200);
        enrolled.push(common::Device {
            id: body["device_id"].as_str().unwrap().parse().unwrap(),
            token: body["token"].as_str().unwrap().to_owned(),
        });
    }
    let (_, bystander) = stack
        .try_register(CENTER.0, CENTER.1, Some(&other_key))
        .await;
    let bystander = common::Device {
        id: bystander["device_id"].as_str().unwrap().parse().unwrap(),
        token: bystander["token"].as_str().unwrap().to_owned(),
    };
    let mut socket = stack.connect(&enrolled[0]).await;
    socket.finish_replay().await;

    let (status, revoked) = revoke(
        &stack,
        leaked["id"].as_str().unwrap(),
        Some(json!({ "revoke_devices": true })),
    )
    .await;
    assert_eq!(status, 200, "{revoked}");
    assert_eq!(revoked["devices_revoked"], 2);

    // The connected one is told and closed.
    let mut told = false;
    loop {
        match socket.next_frame(Duration::from_secs(10)).await {
            Some(Frame::Control(c)) if c["type"] == "revoked" => told = true,
            Some(Frame::Control(_)) | Some(Frame::Alert(_)) => {}
            Some(Frame::Closed) => break,
            None => panic!("the socket stayed open after its key was revoked"),
        }
    }
    assert!(told, "closed without being told");

    // Neither can get a ticket; the device from the other key can.
    for device in &enrolled {
        let status = stack
            .http
            .post(stack.url("/devices/ws-ticket"))
            .bearer_auth(&device.token)
            .send()
            .await
            .expect("ticket request")
            .status()
            .as_u16();
        assert_eq!(status, 401, "device {}", device.id);
    }
    stack.ticket(&bystander).await;

    let (_, audit) = stack
        .operator_send(
            Method::GET,
            "/admin/audit?action=enrolment_key.revoke",
            None,
        )
        .await;
    assert_eq!(audit[0]["target"], leaked["id"]);
    assert_eq!(audit[0]["outcome"], "ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_registration_still_checks_a_key_that_is_sent() {
    let stack = Stack::start().await;
    let (status, _) = stack.try_register(CENTER.0, CENTER.1, None).await;
    assert_eq!(
        status, 200,
        "registration is open by default outside production"
    );

    let (status, _) = stack
        .try_register(CENTER.0, CENTER.1, Some("not-a-key"))
        .await;
    assert_eq!(status, 401, "a key that is sent must be good");

    let key = stack.create_enrolment_key("optional", Some(10)).await;
    let (status, _) = stack.try_register(CENTER.0, CENTER.1, Some(&key)).await;
    assert_eq!(status, 200);
    assert_eq!(key_named(&stack, "optional").await["devices_enrolled"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn key_requests_that_make_no_sense_are_refused() {
    let stack = controlled().await;
    for body in [
        json!({ "name": "" }),
        json!({ "name": "   " }),
        json!({ "name": "x".repeat(65) }),
        json!({ "name": "bad\nname" }),
        json!({ "name": "n", "expires_in_seconds": 0 }),
        json!({ "name": "n", "expires_in_seconds": 400 * 86_400 }),
        json!({ "name": "n", "max_devices": 0 }),
    ] {
        let (status, answer) = create(&stack, body.clone()).await;
        assert_eq!(status, 400, "{body}: {answer}");
    }
    for body in [json!({}), json!({ "name": "n", "colour": "red" })] {
        let (status, _) = create(&stack, body.clone()).await;
        assert_eq!(status, 422, "{body}");
    }
    assert!(keys(&stack).await.is_empty(), "nothing was made");
}
