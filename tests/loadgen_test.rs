//! The load generator across "machines": two agents in this process, each
//! with its own devices, driven by a conductor against a real stack.

mod common;

use std::net::SocketAddr;
use std::time::Duration;

use common::{Stack, OPERATOR_KEY};
use loadgen::agent::{Agent, TOKEN_HEADER};
use loadgen::conductor::Conductor;
use loadgen::report::Combined;
use loadgen::run::{prepare, Spec, Target};
use tokio::net::TcpListener;

const TOKEN: &str = "loadgen-test-token-0123456789";

async fn start_agent(stack: &Stack, name: &str, enrolment_key: Option<String>) -> String {
    let target = Target {
        coordinator: stack.url(""),
        operator_key: OPERATOR_KEY.to_owned(),
        enrolment_key,
    };
    let agent = Agent::new(target, TOKEN.to_owned(), name.to_owned()).expect("agent");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, agent.router()).await;
    });
    format!("http://{addr}")
}

fn spec(devices: usize) -> Spec {
    Spec {
        devices,
        alerts: 4,
        warmup_alerts: 1,
        interval_ms: 200,
        lat: 24.8607,
        lon: 67.0011,
        spread_meters: 1500.0,
        radius_meters: 3000.0,
        setup_concurrency: 8,
        drain_secs: 2,
        replay_wait_secs: 20,
        keep_devices: false,
        reconnect: false,
        drop_per_sec: 0.0,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_agents_run_together_and_their_results_add_up() {
    // Registration is controlled here, so the agents' devices register with
    // an enrolment key, as they would against a production coordinator.
    let stack = Stack::start_with(&[("DEVICE_ENROLMENT", "key".to_owned())]).await;
    let key = stack.create_enrolment_key("load test", None).await;
    let a = start_agent(&stack, "a", Some(key.clone())).await;
    let b = start_agent(&stack, "b", Some(key)).await;

    let mut conductor = Conductor::new(vec![a, b], TOKEN.to_owned()).expect("conductor");
    conductor.poll = Duration::from_millis(100);
    let combined = conductor
        .run(&spec(12), Duration::from_secs(60))
        .await
        .expect("the run");

    assert_eq!(combined.machines.len(), 2);
    assert_eq!(combined.devices_connected, 24);
    // Each agent sent 4 measured alerts; every one reached all 24 devices,
    // on both machines.
    assert_eq!(combined.alerts_measured, 8);
    assert_eq!(combined.expected_deliveries, 8 * 24);
    assert_eq!(combined.unique_deliveries, 8 * 24);
    // Latency: each machine timed its own 4 alerts on its own 12 devices,
    // and the merged histogram holds exactly those samples.
    for m in &combined.machines {
        assert_eq!(m.delivery_latency.0.len(), 4 * 12, "{}", m.name);
    }
    assert_eq!(combined.delivery_latency.len(), 2 * 4 * 12);
    assert_eq!(combined.post_latency.len(), 8);

    let json = combined.to_json(1, 200);
    assert_eq!(json["delivery_ratio"], 1.0);
    assert_eq!(json["machines"].as_array().map(Vec::len), Some(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_refuses_a_wrong_token_and_runs_one_thing_at_a_time() {
    let stack = Stack::start().await;
    let a = start_agent(&stack, "a", None).await;
    let http = reqwest::Client::new();

    let status = http
        .get(format!("{a}/status"))
        .header(TOKEN_HEADER, "wrong-token-wrong-token")
        .send()
        .await
        .expect("request")
        .status();
    assert_eq!(status, 401);
    let status = http
        .get(format!("{a}/status"))
        .send()
        .await
        .expect("request")
        .status();
    assert_eq!(status, 401);

    // Nothing prepared: start and report are refused.
    for (method, path) in [("POST", "/start"), ("GET", "/report")] {
        let status = http
            .request(method.parse().expect("method"), format!("{a}{path}"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .expect("request")
            .status();
        assert_eq!(status, 409, "{path}");
    }

    // A meaningless spec is refused up front.
    let mut bad = spec(5);
    bad.spread_meters = bad.radius_meters;
    let status = http
        .post(format!("{a}/runs"))
        .header(TOKEN_HEADER, TOKEN)
        .json(&bad)
        .send()
        .await
        .expect("request")
        .status();
    assert_eq!(status, 400);

    // A second run while one is being prepared is refused; reset drops a
    // prepared run and deletes its devices.
    let post = |body: Spec| {
        http.post(format!("{a}/runs"))
            .header(TOKEN_HEADER, TOKEN)
            .json(&body)
            .send()
    };
    assert_eq!(post(spec(5)).await.expect("request").status(), 202);
    assert_eq!(post(spec(5)).await.expect("request").status(), 409);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let s: serde_json::Value = http
            .get(format!("{a}/status"))
            .header(TOKEN_HEADER, TOKEN)
            .send()
            .await
            .expect("request")
            .json()
            .await
            .expect("json");
        if s["state"] == "ready" {
            assert_eq!(s["devices_connected"], 5);
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "never ready: {s}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let reset = http
        .post(format!("{a}/reset"))
        .header(TOKEN_HEADER, TOKEN)
        .send()
        .await
        .expect("request");
    assert_eq!(reset.status(), 200);
}

/// A failure run in small: the worker goes away while alerts are being sent,
/// another takes its place, and some devices lose their connection anyway.
/// Every device comes back and no alert is missing on any of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_reconnect_and_miss_nothing_when_the_worker_is_replaced() {
    let mut stack = Stack::start().await;
    let target = Target {
        coordinator: stack.url(""),
        operator_key: OPERATOR_KEY.to_owned(),
        enrolment_key: None,
    };
    let spec = Spec {
        alerts: 24,
        interval_ms: 250,
        drain_secs: 12,
        reconnect: true,
        drop_per_sec: 2.0,
        ..spec(20)
    };
    let prepared = prepare(spec, target, "local".to_owned())
        .await
        .expect("prepare");
    let run = tokio::spawn(prepared.fire());
    tokio::time::sleep(Duration::from_secs(2)).await;
    stack.stop_worker().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    stack.start_worker().await;
    let combined = Combined::merge(vec![run.await.expect("task").expect("the run")]);

    assert_eq!(combined.alerts_failed, 0);
    assert_eq!(combined.unique_deliveries, 24 * 20);
    assert_eq!(combined.alerts_incomplete, 0);
    let recovery = combined.recovery.expect("a recovery report");
    assert!(recovery.connections_lost >= 15, "{recovery:?}");
    assert!(recovery.dropped_on_purpose >= 3, "{recovery:?}");
    assert!(recovery.caught_up_deliveries > 0, "{recovery:?}");
    assert_eq!(recovery.devices_down_at_end, 0);
    // The worker was away for a second, so nobody was back sooner.
    let slowest = Duration::from_micros(recovery.recovery_time.0.max());
    assert!(slowest >= Duration::from_secs(1), "{slowest:?}");
}
