//! Failover of the dependencies, one node of each killed under a running
//! system: the server leading the alert stream in a three-node NATS
//! cluster, the Redis master behind Sentinel, and the Postgres primary
//! behind a failover endpoint. Each time the services carry on without a
//! restart, with nothing lost that the failed node had acknowledged.

mod common;

use std::time::{Duration, Instant};

use common::ha::{Endpoint, NatsCluster, PostgresPair, SentinelRedis};
use common::{Dependencies, Device, Socket, Stack, OPERATOR_KEY};
use serde_json::{json, Value};

const CENTER: (f64, f64) = (24.8607, 67.0011);
/// How long a failover may take, end to end, on a loaded CI machine.
const FAILOVER: Duration = Duration::from_secs(90);

async fn post_alert(stack: &Stack) -> (u16, Value) {
    let response = stack
        .http
        .post(stack.url("/alerts"))
        .header("X-API-Key", OPERATOR_KEY)
        .timeout(Duration::from_secs(30))
        .json(&json!({
            "lat": CENTER.0, "lon": CENTER.1, "radius_meters": 3000,
            "severity": "critical", "title": "failover", "message": "sent by the failover tests",
        }))
        .send()
        .await
        .expect("POST /alerts answered");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Sends alerts until one is accepted in full and arrives on `socket`.
async fn alert_arrives(stack: &Stack, socket: &mut Socket) -> String {
    let deadline = Instant::now() + FAILOVER;
    loop {
        let (status, body) = post_alert(stack).await;
        if status == 200 {
            let id = body["alert_id"].as_str().unwrap().to_owned();
            let until = Instant::now() + Duration::from_secs(10);
            while let Some(alert) = socket
                .next_alert(until.saturating_duration_since(Instant::now()))
                .await
            {
                if alert["id"] == id.as_str() {
                    return id;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "no alert got through within {FAILOVER:?} (last {status}: {body})"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn ticket_status(stack: &Stack, device: &Device) -> u16 {
    stack
        .http
        .post(stack.url("/devices/ws-ticket"))
        .bearer_auth(&device.token)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .expect("ws-ticket answered")
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_nats_server_leading_the_alert_stream_dies() {
    let nats = NatsCluster::start(3).await;
    let stack = Stack::start_on(Dependencies {
        nats_url: Some(nats.url.clone()),
        shared_settings: vec![("NATS_STREAM_REPLICAS", "3".into())],
        ..Default::default()
    })
    .await;
    let (leader, copies) = nats.alert_stream_placement().await;
    assert_eq!(copies, 3, "the alert stream is kept on every server");

    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;
    let before = alert_arrives(&stack, &mut socket).await;

    nats.stop_node(leader).await;

    // The other two elect a new leader; the services' clients move to a
    // live server; alerts flow again.
    let after = alert_arrives(&stack, &mut socket).await;

    // Both alerts are in the stream: a device that registers now is sent
    // them, though one was stored by the server that died.
    let newcomer = stack.register(CENTER.0, CENTER.1).await;
    let mut fresh = stack.connect(&newcomer).await;
    // Reading the stream can fail at first too; the worker tries again.
    let replay = fresh.finish_replay_within(FAILOVER).await;
    for id in [&before, &after] {
        assert!(
            replay.alert_ids.contains(id),
            "{id} missing from {:?}",
            replay.alert_ids
        );
    }
    let (new_leader, _) = nats.alert_stream_placement().await;
    assert_ne!(new_leader, leader);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_redis_master_dies_and_sentinel_promotes_the_replica() {
    let redis = SentinelRedis::start().await;
    let stack = Stack::start_on(Dependencies {
        redis_url: Some(redis.url.clone()),
        ..Default::default()
    })
    .await;

    let device = stack.register(CENTER.0, CENTER.1).await;
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;
    assert_eq!(ticket_status(&stack, &device).await, 200);

    redis.kill_master().await;

    // While Sentinel decides, Redis requests fail fast and as retryable.
    let status = ticket_status(&stack, &device).await;
    assert!(matches!(status, 200 | 503), "during the failover: {status}");

    // After it: the replica is the master, and the services use it without
    // a restart. The device registered before the failover is still known
    // (its record was replicated).
    let deadline = Instant::now() + FAILOVER;
    while ticket_status(&stack, &device).await != 200 {
        assert!(
            Instant::now() < deadline,
            "tickets did not work again within {FAILOVER:?}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(redis.replica_role().await, "master");
    let mut again = stack.connect(&device).await;
    again.finish_replay().await;
    alert_arrives(&stack, &mut again).await;
    stack.wait_ready_status(200, FAILOVER).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_postgres_primary_dies_and_the_replica_takes_over() {
    let pair = PostgresPair::start().await;
    let endpoint = Endpoint::start(pair.primary_port).await;
    let stack = Stack::start_on(Dependencies {
        database_url: Some(endpoint.url()),
        ..Default::default()
    })
    .await;

    let device = stack.register(CENTER.0, CENTER.1).await;
    let deadline = Instant::now() + FAILOVER;
    while !pair.replica_has_device(device.id).await {
        assert!(
            Instant::now() < deadline,
            "the replica never received the device"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // The primary dies, and the endpoint moves to the replica before it is
    // promoted (as a careless failover could): writes are refused with a
    // retryable 503, not a 500, and nothing is written to a replica.
    pair.stop_primary().await;
    endpoint.move_to(pair.replica_port);
    let register = |stack: &Stack| {
        stack
            .http
            .post(stack.url("/devices/register"))
            .timeout(Duration::from_secs(30))
            .json(&json!({ "lat": CENTER.0, "lon": CENTER.1 }))
            .send()
    };
    let refused = register(&stack).await.expect("register answered");
    assert_eq!(
        refused.status().as_u16(),
        503,
        "a write while only a replica is reachable"
    );

    // Promotion: the pool drops what it had and works again, no restart.
    pair.promote_replica().await;
    let deadline = Instant::now() + FAILOVER;
    loop {
        let status = register(&stack)
            .await
            .expect("register answered")
            .status()
            .as_u16();
        if status == 200 || status == 201 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "registration did not work again within {FAILOVER:?} ({status})"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    // What the old primary had acknowledged is there.
    let pool = sqlx::PgPool::connect(&endpoint.url()).await.unwrap();
    let known: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1)")
        .bind(device.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(known);
    stack.wait_ready_status(200, FAILOVER).await;
}
