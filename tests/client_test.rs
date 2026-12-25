//! The JavaScript client library (`clients/js`) against the real services,
//! and the two endpoints that exist for its sake: token renewal and `ping`.
//! Needs Node 22 or later on the PATH.

mod common;

use std::process::Stdio;
use std::time::Duration;

use common::Stack;
use reqwest::Method;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Karachi, inside shard tkrt.
const CENTER: (f64, f64) = (24.8607, 67.0011);
const SOON: Duration = Duration::from_secs(20);

/// `clients/js/test/device.mjs`, running.
struct NodeDevice {
    child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl NodeDevice {
    fn start(stack: &Stack, state: &std::path::Path, (lat, lon): (f64, f64)) -> Self {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../clients/js/test/device.mjs");
        let mut child = Command::new("node")
            .arg(script)
            .arg(stack.url(""))
            .arg(state)
            .args([lat.to_string(), lon.to_string(), "ur".to_owned()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start node (Node 22 or later must be on the PATH)");
        Self {
            input: child.stdin.take().expect("stdin"),
            lines: BufReader::new(child.stdout.take().expect("stdout")).lines(),
            child,
        }
    }

    /// The next event of this kind, skipping only status and error lines:
    /// an alert that should not have come fails the test.
    async fn next(&mut self, kind: &str) -> Value {
        let find = async {
            loop {
                let line = self.lines.next_line().await.expect("readable output");
                let line = line.expect("the device program ended early");
                let event: Value = serde_json::from_str(&line).expect("a JSON line");
                if event[0] == kind {
                    return event;
                }
                assert!(
                    event[0] == "status" || event[0] == "error",
                    "waited for {kind}, got {event}"
                );
            }
        };
        tokio::time::timeout(SOON, find)
            .await
            .unwrap_or_else(|_| panic!("no {kind} within {SOON:?}"))
    }

    /// Waits for a status; the answer is the event's third item.
    async fn status(&mut self, wanted: &str) -> Value {
        loop {
            let event = self.next("status").await;
            if event[1] == wanted {
                return event[2].clone();
            }
        }
    }

    async fn tell(&mut self, command: &str) {
        let line = format!("{command}\n");
        self.input.write_all(line.as_bytes()).await.expect("tell");
    }

    async fn stop(mut self) {
        self.tell("stop").await;
        let ended = tokio::time::timeout(SOON, self.child.wait()).await;
        assert!(ended
            .expect("stops in time")
            .expect("exit status")
            .success());
    }
}

async fn send(stack: &Stack, (lat, lon): (f64, f64), title: &str) -> String {
    let (status, sent) = stack
        .operator_send(
            Method::POST,
            "/alerts",
            Some(json!({
                "lat": lat, "lon": lon, "radius_meters": 3000,
                "severity": "warning", "title": title, "message": "m",
                "translations": { "ur": { "title": format!("ur {title}"), "message": "m" } },
            })),
        )
        .await;
    assert!(status == 200, "{status} {sent}");
    sent["alert_id"].as_str().expect("alert_id").to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_client_library_misses_nothing_and_repeats_nothing() {
    let mut stack = Stack::start().await;
    let state = std::env::temp_dir().join(format!("pulsegrid-{}.json", uuid::Uuid::new_v4()));
    let mut device = NodeDevice::start(&stack, &state, CENTER);
    let id = device.status("up-to-date").await;

    let first = send(&stack, CENTER, "one").await;
    assert_eq!(
        device.next("alert").await,
        json!(["alert", first, "ur one", 1])
    );

    // The worker goes away; what is sent meanwhile comes by replay, once.
    stack.stop_worker().await;
    device.status("waiting").await;
    let second = send(&stack, CENTER, "two").await;
    stack.start_worker().await;
    assert_eq!(device.next("alert").await[1], second.as_str());

    // So does what is sent while the app is not running, and only that.
    device.status("up-to-date").await;
    device.stop().await;
    let third = send(&stack, CENTER, "three").await;
    let cancel = format!("/alerts/{first}/cancel");
    let (status, body) = stack
        .operator_send(Method::POST, &cancel, Some(json!({ "reason": "over" })))
        .await;
    assert_eq!(status, 200, "{body}");
    let mut device = NodeDevice::start(&stack, &state, CENTER);
    assert_eq!(device.next("alert").await[1], third.as_str());
    assert_eq!(
        device.next("cancelled").await,
        json!(["cancelled", first, "over"])
    );
    assert_eq!(device.status("up-to-date").await, id, "the same device");

    // It follows itself into another shard (tkrw, north of the first).
    let north = (25.05, 67.0011);
    device.tell(&format!("move {} {}", north.0, north.1)).await;
    assert_eq!(device.next("moved").await[1], true);
    device.status("up-to-date").await;
    let fourth = send(&stack, north, "four").await;
    assert_eq!(device.next("alert").await[1], fourth.as_str());

    // Revoked: it says so and does not try again.
    let path = format!("/admin/devices/{}/revoke", id.as_str().expect("device id"));
    let (status, body) = stack.operator_send(Method::POST, &path, None).await;
    assert!(status < 300, "{status} {body}");
    assert_eq!(device.status("stopped").await, "revoked");
    device.stop().await;
    let _ = std::fs::remove_file(state);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_can_be_renewed_until_the_device_is_revoked() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let renew = |token: String| {
        let request = stack.http.post(stack.url("/devices/token"));
        async move { request.bearer_auth(token).send().await.expect("renew") }
    };

    let answer = renew(device.token.clone()).await;
    assert_eq!(answer.status(), 200);
    let answer: Value = answer.json().await.expect("json");
    assert!(answer["token_expires_in_secs"].as_i64().expect("lifetime") >= 3600);
    // The new token is this device's, and good for everything.
    let token = answer["token"].as_str().expect("token").to_owned();
    let renewed = common::Device {
        id: device.id,
        token: token.clone(),
    };
    let mut socket = stack.connect(&renewed).await;
    socket.finish_replay().await;

    // A ping over the socket is answered, after which alerts still arrive.
    assert!(socket.send_text(r#"{"type":"ping"}"#.into()).await);
    let frame = socket.next_frame(Duration::from_secs(5)).await;
    assert!(format!("{frame:?}").contains("pong"), "{frame:?}");
    stack.send_alert(CENTER.0, CENTER.1, 1000.0).await;
    assert!(socket.next_alert(Duration::from_secs(10)).await.is_some());

    assert_eq!(renew("not a token".into()).await.status(), 401);
    let path = format!("/admin/devices/{}/revoke", device.id);
    stack.operator_send(Method::POST, &path, None).await;
    for token in [device.token.clone(), token] {
        assert_eq!(renew(token).await.status(), 401);
    }
}
