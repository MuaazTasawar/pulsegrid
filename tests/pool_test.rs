//! A pool of workers sharing shards: they split them, and when one leaves
//! the others take its shards and its devices are sent over.

mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use common::{spawn_pool_worker, Frame, Socket, Stack, Worker};

/// The 32 shards tkq0..tkqz; the stack's own worker holds tkr* shards.
const POOL_SHARDS: &str = "tkq";
const POOL: &str = "e2e";
/// Inside shard tkq5.
const SPOT: (f64, f64) = (24.5215, 64.8633);

fn held(worker: &Worker) -> BTreeSet<String> {
    worker.state.held.snapshot().into_iter().collect()
}

/// Waits until `workers` hold all 32 shards between them, each exactly once,
/// and each worker holds at least one.
async fn wait_for_split(workers: &[&Worker]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let sets: Vec<_> = workers.iter().map(|w| held(w)).collect();
        let total: usize = sets.iter().map(BTreeSet::len).sum();
        let union: BTreeSet<_> = sets.iter().flatten().collect();
        if total == 32 && union.len() == 32 && sets.iter().all(|s| !s.is_empty()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the pool never settled: {:?}",
            sets.iter().map(BTreeSet::len).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Reads frames until the worker says the shard moved, then until it closes.
async fn expect_moved(socket: &mut Socket, shard: &str) {
    let mut told = false;
    loop {
        match socket.next_frame(Duration::from_secs(15)).await {
            Some(Frame::Control(msg)) if msg["type"] == "shard_moved" => {
                assert_eq!(msg["shard_prefix"], shard);
                told = true;
            }
            Some(Frame::Closed) => break,
            Some(_) => {}
            None => panic!("the socket stayed open after its shard moved"),
        }
    }
    assert!(told, "the socket was closed without a shard_moved message");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pool_splits_its_shards_and_a_leaving_member_hands_them_over() {
    let stack = Stack::start().await;
    let mut first = spawn_pool_worker(&stack, POOL, POOL_SHARDS).await;
    assert_eq!(held(&first).len(), 32, "a lone member holds every shard");

    let device = stack.register(SPOT.0, SPOT.1).await;
    let ticket = stack.ticket(&device).await;
    assert_eq!(ticket["ws_url"], first.ws_url.as_str());
    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;

    // A second member joins: the shards are split, nobody holds one twice.
    let mut second = spawn_pool_worker(&stack, POOL, POOL_SHARDS).await;
    wait_for_split(&[&first, &second]).await;

    // If the device's shard went to the newcomer, its socket was told so
    // and closed, and its next ticket names the newcomer.
    let moved = !first.state.held.contains("tkq5");
    if moved {
        expect_moved(&mut socket, "tkq5").await;
        assert_eq!(
            stack.ticket(&device).await["ws_url"],
            second.ws_url.as_str()
        );
        socket = stack.connect(&device).await;
        socket.finish_replay().await;
    }
    let (holder, other) = if moved {
        (&mut second, &mut first)
    } else {
        (&mut first, &mut second)
    };

    // The holder of the device's shard leaves (a scale-down). The other
    // member takes every shard at once, without waiting for a lease to run
    // out, and the device follows.
    holder.shutdown().await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while held(other).len() < 32 {
        assert!(
            Instant::now() < deadline,
            "the remaining member took only {} shards",
            held(other).len()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    expect_moved(&mut socket, "tkq5").await;
    assert_eq!(stack.ticket(&device).await["ws_url"], other.ws_url.as_str());

    let mut socket = stack.connect(&device).await;
    socket.finish_replay().await;
    let sent = stack.send_alert(SPOT.0, SPOT.1, 2000.0).await;
    let alert = socket
        .next_alert(Duration::from_secs(10))
        .await
        .expect("the alert reached the device on its new worker");
    assert_eq!(alert["id"], sent["alert_id"]);

    other.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pool_member_refuses_devices_of_shards_it_does_not_hold() {
    let stack = Stack::start().await;
    let mut first = spawn_pool_worker(&stack, POOL, POOL_SHARDS).await;
    let mut second = spawn_pool_worker(&stack, POOL, POOL_SHARDS).await;
    wait_for_split(&[&first, &second]).await;

    let device = stack.register(SPOT.0, SPOT.1).await;
    let ticket = stack.ticket(&device).await;
    let (holder, other) = if first.state.held.contains("tkq5") {
        (&first, &second)
    } else {
        (&second, &first)
    };
    assert_eq!(ticket["ws_url"], holder.ws_url.as_str());

    // The wrong member answers 421 Misdirected Request.
    let wrong = common::connect_with_ticket(
        &other.ws_url,
        device.id,
        ticket["ticket"].as_str().expect("ticket"),
    )
    .await
    .err()
    .expect("the member without the shard refused the device");
    assert_eq!(common::http_status(&wrong), Some(421), "{wrong}");

    first.shutdown().await;
    second.shutdown().await;
}
