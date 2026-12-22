//! What happens when Postgres, Redis or NATS goes away and comes back.
//!
//! Each test stops one container of its own stack, checks how the system
//! behaves while it is gone (fails fast, says so on `/ready`, keeps doing
//! what does not need it) and then starts it again at the same address and
//! checks that the system recovers without restarting any process.

mod common;

use std::time::{Duration, Instant};

use common::ha::Endpoint;
use common::{Device, Frame, Stack, OPERATOR_KEY};
use domain::protocol::ALERT_STREAM_NAME;
use fanout_worker::connection_registry::CONNECTION_CHANNEL_CAPACITY;
use serde_json::{json, Value};

const CENTER: (f64, f64) = (24.8607, 67.0011);
/// A 3 km circle at CENTER lies inside the single shard `tkrt`.
const RADIUS_M: f64 = 3000.0;

/// A failed request must answer well within this, never hang.
const FAIL_FAST: Duration = Duration::from_secs(15);
/// How long a dependency may take to come back and be noticed.
const RECOVERY: Duration = Duration::from_secs(90);

/// `POST /alerts` that reports the status instead of asserting success.
async fn post_alert(stack: &Stack) -> (u16, Value, Duration) {
    let started = Instant::now();
    let response = stack
        .http
        .post(stack.url("/alerts"))
        .header("X-API-Key", OPERATOR_KEY)
        .timeout(Duration::from_secs(30))
        .json(&json!({
            "lat": CENTER.0,
            "lon": CENTER.1,
            "radius_meters": RADIUS_M,
            "severity": "critical",
            "title": "outage test",
            "message": "sent by the outage tests",
        }))
        .send()
        .await
        .expect("POST /alerts did not answer within 30 s");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body, started.elapsed())
}

/// `POST /devices/ws-ticket` that reports the status instead of asserting success.
async fn post_ticket(stack: &Stack, device: &Device) -> (u16, Value, Duration) {
    let started = Instant::now();
    let response = stack
        .http
        .post(stack.url("/devices/ws-ticket"))
        .bearer_auth(&device.token)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .expect("POST /devices/ws-ticket did not answer within 30 s");
    let status = response.status().as_u16();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body, started.elapsed())
}

/// Sends alerts until one is accepted in full (200) and arrives on `socket`.
/// Returns the delivered alert's id.
async fn alerts_flow_again(stack: &Stack, socket: &mut common::Socket) -> String {
    let deadline = Instant::now() + RECOVERY;
    loop {
        let (status, body, _) = post_alert(stack).await;
        if status == 200 {
            let sent_id = body["alert_id"].as_str().expect("alert_id").to_owned();
            // Earlier attempts may still arrive; wait for this one.
            let wait_until = Instant::now() + Duration::from_secs(10);
            while Instant::now() < wait_until {
                let remaining = wait_until.saturating_duration_since(Instant::now());
                match socket.next_alert(remaining).await {
                    Some(alert) if alert["id"] == sent_id.as_str() => return sent_id,
                    Some(_) => {}
                    None => break,
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "alerts did not reach the device again within {RECOVERY:?} (last answer {status}: {body})"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The socket stays open: nothing at all, or only control messages, arrive.
async fn assert_socket_open(socket: &mut common::Socket, for_how_long: Duration) {
    let deadline = Instant::now() + for_how_long;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match socket.next_frame(remaining).await {
            Some(Frame::Closed) => panic!("the device's socket was closed"),
            Some(Frame::Alert(alert)) => panic!("unexpected alert on the socket: {alert}"),
            Some(Frame::Control(_)) | None => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_outage_fails_fast_and_recovers() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    stack.stop_postgres().await;
    let ready = stack.wait_ready_status(503, Duration::from_secs(30)).await;
    assert_eq!(ready["checks"]["postgres"], "unavailable", "{ready}");

    // An alert is saved before it is published, so with no database the
    // dispatch fails as a whole: a server error, quickly, and nothing sent.
    let (status, body, took) = post_alert(&stack).await;
    assert!(
        (500..600).contains(&status),
        "dispatch without Postgres answered {status}: {body}"
    );
    assert!(took < FAIL_FAST, "dispatch without Postgres took {took:?}");

    // Registration needs the database too.
    let started = Instant::now();
    let register = stack
        .http
        .post(stack.url("/devices/register"))
        .timeout(Duration::from_secs(30))
        .json(&json!({ "lat": CENTER.0, "lon": CENTER.1 }))
        .send()
        .await
        .expect("register request");
    assert!(
        register.status().is_server_error(),
        "registration without Postgres answered {}",
        register.status()
    );
    assert!(started.elapsed() < FAIL_FAST);

    // Live connections do not depend on Postgres: the socket stays open and
    // the failed dispatch above sent it nothing.
    assert_socket_open(&mut socket, Duration::from_secs(2)).await;

    // Postgres comes back at the same address. The pool reconnects by
    // itself, without restarting the coordinator.
    stack.start_postgres().await;
    stack.wait_ready_status(200, RECOVERY).await;
    alerts_flow_again(&stack, &mut socket).await;
    stack.register(CENTER.0, CENTER.1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redis_outage_keeps_live_delivery_and_recovers() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    stack.stop_redis().await;
    let ready = stack.wait_ready_status(503, Duration::from_secs(30)).await;
    assert_eq!(ready["checks"]["redis"], "unavailable", "{ready}");

    // Dispatch and live delivery do not need Redis: the alert is saved,
    // published, and reaches the device that is already connected.
    let (status, body, took) = post_alert(&stack).await;
    assert_eq!(status, 200, "dispatch without Redis: {body}");
    assert!(took < FAIL_FAST, "dispatch without Redis took {took:?}");
    let sent_id = body["alert_id"].as_str().expect("alert_id").to_owned();
    let delivered = socket
        .next_alert(Duration::from_secs(10))
        .await
        .expect("the connected device got no alert while Redis was down");
    assert_eq!(delivered["id"], sent_id.as_str());

    // Device requests check the revocation list in Redis. When it cannot be
    // read they are refused (fail closed), quickly, with 503.
    let (status, body, took) = post_ticket(&stack, &device).await;
    assert_eq!(status, 503, "ticket without Redis: {body}");
    assert!(took < FAIL_FAST, "ticket without Redis took {took:?}");

    // Redis comes back at the same address. Tickets work again and a new
    // connection succeeds, without restarting the coordinator or the worker.
    stack.start_redis().await;
    stack.wait_ready_status(200, RECOVERY).await;
    let deadline = Instant::now() + RECOVERY;
    loop {
        let (status, body, _) = post_ticket(&stack, &device).await;
        if status == 200 && body["ws_url"].is_string() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no usable ticket within {RECOVERY:?} after Redis came back: {status} {body}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let other = stack.register(CENTER.0, CENTER.1).await;
    let mut other_socket = stack.connect(&other).await;
    other_socket.finish_replay().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nats_outage_reports_failed_shards_then_delivery_resumes() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    stack.stop_nats().await;
    let ready = stack.wait_ready_status(503, Duration::from_secs(30)).await;
    assert_eq!(ready["checks"]["nats"], "unavailable", "{ready}");

    // The alert is saved, but it cannot be published. The coordinator does
    // not hang: it answers 207 within the publish timeout and names the
    // shard the alert did not reach.
    let (status, body, took) = post_alert(&stack).await;
    assert_eq!(status, 207, "dispatch without NATS: {body}");
    assert!(took < FAIL_FAST, "dispatch without NATS took {took:?}");
    assert_eq!(body["failed_shards"], json!(["tkrt"]), "{body}");
    assert_eq!(body["shards_published"], 0, "{body}");

    // The device's WebSocket does not go through NATS and stays open.
    assert_socket_open(&mut socket, Duration::from_secs(2)).await;

    // NATS comes back at the same address. Both processes reconnect by
    // themselves, the worker's shard subscription comes back, and alerts
    // reach the same, still connected device again.
    stack.start_nats().await;
    stack.wait_ready_status(200, RECOVERY).await;
    alerts_flow_again(&stack, &mut socket).await;
}

/// NATS comes back without its data, as a server whose disk was lost would.
/// The services make the alert stream again instead of answering `207` until
/// someone restarts them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_alert_stream_is_made_again_after_nats_loses_its_data() {
    let stack = Stack::start().await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    let client = infra::nats::connect(&stack.nats_url)
        .await
        .expect("connect to nats");
    infra::nats::jetstream::new(client)
        .delete_stream(ALERT_STREAM_NAME)
        .await
        .expect("delete the stream");
    stack.stop_nats().await;
    stack.start_nats().await;

    stack.wait_ready_status(200, RECOVERY).await;
    let delivered = alerts_flow_again(&stack, &mut socket).await;
    // It is stored again too: a device that was not there is sent it.
    let late = stack.register(CENTER.0, CENTER.1).await;
    let replay = stack.connect(&late).await.finish_replay().await;
    assert!(
        replay.alerts.iter().any(|a| a["id"] == delivered.as_str()),
        "the alert was not stored"
    );
}

/// Only the worker loses NATS; the coordinator keeps sending alerts. The
/// devices notice nothing (their sockets stay open), so they would never ask
/// for a replay: the worker has to fetch what it missed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_lost_nats_catches_up_for_its_connected_devices() {
    let mut stack = Stack::start().await;
    let nats_port: u16 = stack
        .nats_url
        .rsplit(':')
        .next()
        .and_then(|p| p.trim_end_matches('/').parse().ok())
        .expect("port of NATS");
    let link = Endpoint::start(nats_port).await;
    stack
        .restart_worker_with_nats(&format!("nats://127.0.0.1:{}", link.port))
        .await;
    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;
    let (status, before, _) = post_alert(&stack).await;
    assert_eq!(status, 200, "{before}");
    let first = socket.next_alert(Duration::from_secs(10)).await;
    assert_eq!(first.expect("live alert")["id"], before["alert_id"]);

    // Nothing listens on port 1.
    link.move_to(1);
    let worker_nats = stack.worker.as_ref().expect("worker").state.nats.clone();
    let deadline = Instant::now() + Duration::from_secs(10);
    while infra::nats::is_connected(&worker_nats) {
        assert!(Instant::now() < deadline, "the worker still has NATS");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut missed = Vec::new();
    // More than a device's queue holds.
    for _ in 0..CONNECTION_CHANNEL_CAPACITY + 6 {
        let (status, body, _) = post_alert(&stack).await;
        assert_eq!(status, 200, "{body}");
        missed.push(body["alert_id"].clone());
    }
    assert!(
        socket.next_alert(Duration::from_secs(2)).await.is_none(),
        "an alert arrived without NATS"
    );

    link.move_to(nats_port);
    let mut received = Vec::new();
    while let Some(alert) = socket.next_alert(Duration::from_secs(10)).await {
        received.push(alert["id"].clone());
    }
    assert_eq!(received, missed, "each missed alert once, in order");

    let (status, after, _) = post_alert(&stack).await;
    assert_eq!(status, 200, "{after}");
    let live = socket.next_alert(Duration::from_secs(10)).await;
    assert_eq!(live.expect("live alert")["id"], after["alert_id"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoked_device_stays_revoked_after_redis_loses_its_data() {
    let stack = Stack::start().await;
    let revoked = stack.register(CENTER.0, CENTER.1).await;
    let healthy = stack.register(CENTER.0, CENTER.1).await;

    let response = stack
        .http
        .post(stack.url(&format!("/admin/devices/{}/revoke", revoked.id)))
        .header("X-API-Key", OPERATOR_KEY)
        .send()
        .await
        .expect("revoke request");
    assert_eq!(response.status().as_u16(), 204);
    let (status, _, _) = post_ticket(&stack, &revoked).await;
    assert_eq!(status, 401, "a revoked device got a ticket");

    // Redis forgets everything, including the revocation list, as a restart
    // without persistence or a failover to an empty replica would.
    stack.flush_redis().await;

    // The revocation is also stored in Postgres, so the device stays locked
    // out of every endpoint its token reaches.
    let (status, body, _) = post_ticket(&stack, &revoked).await;
    assert_eq!(
        status, 401,
        "after a Redis flush a revoked device got: {body}"
    );

    let location = stack
        .http
        .put(stack.url("/devices/location"))
        .bearer_auth(&revoked.token)
        .json(&json!({ "lat": CENTER.0, "lon": CENTER.1 }))
        .send()
        .await
        .expect("location request");
    assert_eq!(location.status().as_u16(), 401);

    let heartbeat = stack
        .http
        .post(stack.url("/devices/heartbeat"))
        .bearer_auth(&revoked.token)
        .send()
        .await
        .expect("heartbeat request");
    assert_eq!(heartbeat.status().as_u16(), 401);

    // A device that was never revoked is not affected by the flush.
    let (status, body, _) = post_ticket(&stack, &healthy).await;
    assert_eq!(status, 200, "{body}");
}

/// Services and dependencies are often started together. The services must
/// wait for the dependencies instead of exiting (and being restarted with a
/// growing back-off, as in the first nightly load run).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn services_started_before_their_dependencies_wait_for_them() {
    let mut stack = Stack::start().await;
    stack
        .restart_services_before_dependencies(Duration::from_secs(5))
        .await;

    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;
    let (status, body, _) = post_alert(&stack).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        socket.next_alert(Duration::from_secs(10)).await.is_some(),
        "the alert did not arrive"
    );
}

/// Waiting is only for what time can fix: a refused login fails at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_login_at_startup_fails_at_once() {
    let stack = Stack::start().await;
    let wait = infra::startup::StartupWait::new(Duration::from_secs(60));

    let started = Instant::now();
    let redis_url = stack.redis_url.replace("redis://", "redis://:wrong@");
    let error = wait.redis(&redis_url).await.err().expect("redis login");
    assert!(error.to_string().contains("REDIS_URL"), "{error}");

    let at = stack
        .database_url
        .find('@')
        .expect("credentials in the URL");
    let database_url = format!("postgres://postgres:wrong{}", &stack.database_url[at..]);
    let error = wait.postgres(&database_url).await.expect_err("db login");
    assert!(error.to_string().contains("password"), "{error}");
    assert!(
        started.elapsed() < FAIL_FAST,
        "took {:?}",
        started.elapsed()
    );
}
