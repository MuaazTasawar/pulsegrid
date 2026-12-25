#![allow(dead_code)]
//! Shared harness for the end-to-end tests.
//!
//! `Stack::start()` gives a test its own world: throwaway Postgres, Redis and
//! NATS (JetStream) containers, the real coordinator and a real fanout-worker
//! running inside the test process on random ports, and helpers that talk to
//! them over real HTTP, WebSocket and Server-Sent Events connections.
//!
//! Needs Docker, like the other integration tests. At most two stacks run at
//! the same time so a laptop is not asked to start fifteen containers at once.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use testcontainers::core::{ExecCommand, IntoContainerPort};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::nats::{Nats, NatsServerCmd};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::redis::{Redis, REDIS_PORT};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

/// The key of the operator `alice`, used by every helper here.
pub const OPERATOR_KEY: &str = "e2e-operator-key";
/// A second operator, `bob`, for tests about who did what.
pub const SECOND_OPERATOR_KEY: &str = "e2e-operator-key-bob";
/// `vera`, who may only read.
pub const VIEWER_KEY: &str = "e2e-viewer-key";
/// `dan`, who may also send alerts.
pub const DISPATCHER_KEY: &str = "e2e-dispatcher-key";
/// `olga`, an admin whose key expired long ago.
pub const EXPIRED_KEY: &str = "e2e-expired-key";
/// `OPERATOR_API_KEYS` for both services: alice and bob have no role, so
/// they are admins, as every key was before roles existed.
pub fn operator_keys() -> String {
    format!(
        "alice:{OPERATOR_KEY},bob:{SECOND_OPERATOR_KEY},\
         vera;role=viewer:{VIEWER_KEY},\
         dan;role=dispatcher;expires=2999-12-31:{DISPATCHER_KEY},\
         olga;role=admin;expires=2020-01-31:{EXPIRED_KEY}"
    )
}
pub mod ha;
pub mod oidc;

pub const SHARD_PREFIXES: &str = "tkrt,tkrw,tkrs,tkrv";

static STACK_SLOTS: Semaphore = Semaphore::const_new(2);

// ------------------------------------------------------------------ stack

pub struct Stack {
    // Dropped first to last: the services stop before their containers do,
    // and the slot is handed back last.
    pub coordinator: Coordinator,
    pub worker: Option<Worker>,
    pub http: reqwest::Client,
    pub database_url: String,
    pub redis_url: String,
    pub nats_url: String,
    /// Settings both services were given on top of the usual ones.
    shared_settings: Vec<(&'static str, String)>,
    // Each container is published on a fixed host port, so stopping and
    // starting it (the outage tests) brings it back at the same address.
    // None when the test brought its own (see `Dependencies`).
    postgres: Option<ContainerAsync<Postgres>>,
    redis: Option<ContainerAsync<Redis>>,
    nats: Option<ContainerAsync<Nats>>,
    _slot: SemaphorePermit<'static>,
}

/// What a stack runs against. A URL left out gets a fresh container of its
/// own; a URL given is used as it is (a test's own cluster, say), and the
/// test keeps whatever runs behind it alive.
#[derive(Default)]
pub struct Dependencies {
    pub database_url: Option<String>,
    pub redis_url: Option<String>,
    pub nats_url: Option<String>,
    /// Settings both services get (for example `NATS_STREAM_REPLICAS`).
    pub shared_settings: Vec<(&'static str, String)>,
    /// Settings only the coordinator gets (for example the `OIDC_*` ones).
    pub coordinator_settings: Vec<(&'static str, String)>,
}

impl Stack {
    pub async fn start() -> Stack {
        Self::start_with(&[]).await
    }

    /// A stack whose coordinator gets these settings on top of the usual
    /// ones (for example the `OIDC_*` settings).
    pub async fn start_with(coordinator_settings: &[(&'static str, String)]) -> Stack {
        Self::start_on(Dependencies {
            coordinator_settings: coordinator_settings.to_vec(),
            ..Default::default()
        })
        .await
    }

    /// A stack on the given dependencies (see [`Dependencies`]).
    pub async fn start_on(deps: Dependencies) -> Stack {
        if std::env::var("PULSEGRID_TEST_LOG").is_ok() {
            api_coordinator::init_tracing(false);
        }
        let slot = STACK_SLOTS.acquire().await.expect("stack semaphore");

        let (database_url, postgres) = match deps.database_url {
            Some(url) => (url, None),
            None => {
                let (url, c) = start_postgres().await;
                (url, Some(c))
            }
        };
        let (redis_url, redis) = match deps.redis_url {
            Some(url) => (url, None),
            None => {
                let (url, c) = start_redis().await;
                (url, Some(c))
            }
        };
        let (nats_url, nats) = match deps.nats_url {
            Some(url) => (url, None),
            None => {
                let (url, c) = start_nats().await;
                (url, Some(c))
            }
        };

        let mut coordinator_settings = deps.shared_settings.clone();
        coordinator_settings.extend(deps.coordinator_settings);
        let coordinator =
            spawn_coordinator(&database_url, &redis_url, &nats_url, &coordinator_settings).await;
        let worker = spawn_worker(&redis_url, &nats_url, &deps.shared_settings).await;

        Stack {
            coordinator,
            worker: Some(worker),
            http: reqwest::Client::new(),
            database_url,
            redis_url,
            nats_url,
            shared_settings: deps.shared_settings,
            postgres,
            redis,
            nats,
            _slot: slot,
        }
    }

    /// Another coordinator on the same dependencies, as a second replica
    /// would be. It stops when the returned value is dropped.
    pub async fn add_coordinator(&self) -> Coordinator {
        spawn_coordinator(
            &self.database_url,
            &self.redis_url,
            &self.nats_url,
            &self.shared_settings,
        )
        .await
    }

    fn own<'a, T>(container: &'a Option<T>, what: &str) -> &'a T {
        container
            .as_ref()
            .unwrap_or_else(|| panic!("this stack runs on the test's own {what}"))
    }

    // ---- outages: stop a dependency and bring it back at the same address

    pub async fn stop_postgres(&self) {
        Self::own(&self.postgres, "Postgres")
            .stop()
            .await
            .expect("stop postgres");
    }

    pub async fn start_postgres(&self) {
        Self::own(&self.postgres, "Postgres")
            .start()
            .await
            .expect("start postgres");
    }

    pub async fn stop_redis(&self) {
        Self::own(&self.redis, "Redis")
            .stop()
            .await
            .expect("stop redis");
    }

    pub async fn start_redis(&self) {
        Self::own(&self.redis, "Redis")
            .start()
            .await
            .expect("start redis");
    }

    pub async fn stop_nats(&self) {
        Self::own(&self.nats, "NATS")
            .stop()
            .await
            .expect("stop nats");
    }

    pub async fn start_nats(&self) {
        Self::own(&self.nats, "NATS")
            .start()
            .await
            .expect("start nats");
    }

    /// Freezes NATS (`docker pause`) or lets it run on. Frozen, it keeps its
    /// connections and answers nothing.
    pub fn freeze_nats(&self, frozen: bool) {
        let status = std::process::Command::new("docker")
            .arg(if frozen { "pause" } else { "unpause" })
            .arg(Self::own(&self.nats, "NATS").id())
            .stdout(std::process::Stdio::null())
            .status()
            .expect("run the docker command");
        assert!(status.success(), "docker pause/unpause: {status}");
    }

    /// Empties Redis completely, as a restart without persistence or a
    /// failover to an empty replica would.
    pub async fn flush_redis(&self) {
        let mut result = Self::own(&self.redis, "Redis")
            .exec(ExecCommand::new(["redis-cli", "FLUSHALL"]))
            .await
            .expect("redis-cli FLUSHALL");
        let output = result.stdout_to_vec().await.expect("redis-cli output");
        assert_eq!(
            String::from_utf8_lossy(&output).trim(),
            "OK",
            "FLUSHALL did not answer OK"
        );
    }

    /// Polls the coordinator's `/ready` until it answers `want_status`, and
    /// returns the last body. Panics after `within`.
    pub async fn wait_ready_status(&self, want_status: u16, within: Duration) -> Value {
        let deadline = Instant::now() + within;
        loop {
            let response = self
                .http
                .get(self.url("/ready"))
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            if let Ok(response) = response {
                let status = response.status().as_u16();
                let body: Value = response.json().await.unwrap_or(Value::Null);
                if status == want_status {
                    return body;
                }
                assert!(
                    Instant::now() < deadline,
                    "/ready still answers {status} ({body}) after {within:?}, wanted {want_status}"
                );
            } else {
                assert!(
                    Instant::now() < deadline,
                    "/ready did not answer within {within:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Stops the worker the way a deploy would: sockets are closed and the
    /// shard leases are released.
    pub async fn stop_worker(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.shutdown().await;
        }
    }

    /// Starts a fresh worker (new port) that claims the same shards.
    pub async fn start_worker(&mut self) {
        assert!(self.worker.is_none(), "a worker is already running");
        self.worker =
            Some(spawn_worker(&self.redis_url, &self.nats_url, &self.shared_settings).await);
    }

    /// Replaces the worker by one that reaches NATS at `nats_url`, while the
    /// coordinator keeps its own address for it.
    pub async fn restart_worker_with_nats(&mut self, nats_url: &str) {
        self.stop_worker().await;
        self.worker = Some(spawn_worker(&self.redis_url, nats_url, &self.shared_settings).await);
    }

    /// Replaces both services by new ones that are started while Postgres,
    /// Redis and NATS are all stopped; the three come back after `down_for`.
    pub async fn restart_services_before_dependencies(&mut self, down_for: Duration) {
        self.stop_worker().await;
        for task in self.coordinator.tasks.drain(..) {
            task.abort();
        }
        self.stop_postgres().await;
        self.stop_redis().await;
        self.stop_nats().await;
        let (coordinator, worker, ()) = tokio::join!(
            spawn_coordinator(
                &self.database_url,
                &self.redis_url,
                &self.nats_url,
                &self.shared_settings
            ),
            spawn_worker(&self.redis_url, &self.nats_url, &self.shared_settings),
            async {
                tokio::time::sleep(down_for).await;
                self.start_redis().await;
                self.start_nats().await;
                self.start_postgres().await;
            }
        );
        self.coordinator = coordinator;
        self.worker = Some(worker);
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.coordinator.base, path)
    }

    pub fn operator_get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(self.url(path))
            .header("X-API-Key", OPERATOR_KEY)
    }

    pub async fn register(&self, lat: f64, lon: f64) -> Device {
        let body: Value = self
            .http
            .post(self.url("/devices/register"))
            .json(&json!({ "lat": lat, "lon": lon }))
            .send()
            .await
            .expect("register request")
            .error_for_status()
            .expect("register status")
            .json()
            .await
            .expect("register json");
        Device {
            id: body["device_id"]
                .as_str()
                .expect("device_id")
                .parse()
                .expect("device_id is a uuid"),
            token: body["token"].as_str().expect("token").to_owned(),
        }
    }

    /// Makes an enrolment key as alice (an admin) and returns the key.
    pub async fn create_enrolment_key(&self, name: &str, max_devices: Option<i32>) -> String {
        let (status, body) = self
            .operator_send(
                reqwest::Method::POST,
                "/admin/enrolment-keys",
                Some(json!({ "name": name, "max_devices": max_devices })),
            )
            .await;
        assert_eq!(status, 201, "create enrolment key: {body}");
        body["key"].as_str().expect("key in the answer").to_owned()
    }

    /// `POST /devices/register` with an optional enrolment key; returns the
    /// status and the answer's body.
    pub async fn try_register(&self, lat: f64, lon: f64, key: Option<&str>) -> (u16, Value) {
        let mut request = self
            .http
            .post(self.url("/devices/register"))
            .json(&json!({ "lat": lat, "lon": lon }));
        if let Some(key) = key {
            request = request.header("X-Enrolment-Key", key);
        }
        let response = request.send().await.expect("register request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// The full `POST /devices/ws-ticket` answer: `ws_url`, `ticket`, `shard_prefix`.
    pub async fn ticket(&self, device: &Device) -> Value {
        self.http
            .post(self.url("/devices/ws-ticket"))
            .bearer_auth(&device.token)
            .send()
            .await
            .expect("ticket request")
            .error_for_status()
            .expect("ticket status")
            .json()
            .await
            .expect("ticket json")
    }

    /// Asks for a ticket and opens the WebSocket on the worker it names.
    pub async fn connect(&self, device: &Device) -> Socket {
        self.connect_in(device, None).await
    }

    /// `connect`, asking for alerts in `language`.
    pub async fn connect_in(&self, device: &Device, language: Option<&str>) -> Socket {
        let ticket = self.ticket(device).await;
        let ws_url = ticket["ws_url"]
            .as_str()
            .expect("a worker owns this device's shard");
        let mut value = ticket["ticket"].as_str().expect("ticket value").to_owned();
        if let Some(language) = language {
            value = format!("{value}&lang={language}");
        }
        match connect_with_ticket(ws_url, device.id, &value).await {
            Ok(socket) => socket,
            Err(e) => panic!("websocket connect failed: {e}"),
        }
    }

    /// Dispatches an alert as an operator and returns the coordinator's answer.
    pub async fn send_alert(&self, lat: f64, lon: f64, radius_meters: f64) -> Value {
        let response = self
            .http
            .post(self.url("/alerts"))
            .header("X-API-Key", OPERATOR_KEY)
            .json(&json!({
                "lat": lat,
                "lon": lon,
                "radius_meters": radius_meters,
                "severity": "warning",
                "title": "end-to-end test",
                "message": "sent by the test suite",
            }))
            .send()
            .await
            .expect("alert request");
        assert!(
            response.status().is_success(),
            "alert dispatch answered {}",
            response.status()
        );
        response.json().await.expect("alert json")
    }

    /// A JSON request as alice; returns the status and the answer's body.
    pub async fn operator_send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self
            .http
            .request(method, self.url(path))
            .header("X-API-Key", OPERATOR_KEY);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("operator request");
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// Opens a Server-Sent Events stream as an operator.
    pub async fn open_stream(&self, path: &str) -> SseStream {
        self.open_stream_as(OPERATOR_KEY, path).await
    }

    pub async fn open_stream_as(&self, key: &str, path: &str) -> SseStream {
        let response = self
            .http
            .get(self.url(path))
            .header("X-API-Key", key)
            .send()
            .await
            .expect("stream request");
        assert_eq!(response.status().as_u16(), 200, "stream status");
        SseStream {
            response,
            buffer: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct Device {
    pub id: Uuid,
    pub token: String,
}

// -------------------------------------------------------------- services

pub struct Coordinator {
    pub base: String,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

pub struct Worker {
    pub ws_url: String,
    pub state: fanout_worker::WorkerState,
    tasks: Vec<JoinHandle<()>>,
}

impl Worker {
    /// Stops the worker the way a deploy would: sockets closed, leases
    /// released, and (in a pool) the pool left.
    pub async fn shutdown(&mut self) {
        // The same order as the binary.
        self.state.ownership.leave_pool(&self.state).await;
        self.state.registry.close_all();
        for task in &self.tasks {
            task.abort();
        }
        self.state.subscriptions.stop_all();
        self.state.ownership.release_all(&self.state).await;
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.state.subscriptions.stop_all();
        for task in &self.tasks {
            task.abort();
        }
    }
}

fn lookup(pairs: &[(&str, String)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

async fn spawn_coordinator(
    database_url: &str,
    redis_url: &str,
    nats_url: &str,
    extra: &[(&str, String)],
) -> Coordinator {
    api_coordinator::install_crypto_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");

    let mut pairs = vec![
        ("DATABASE_URL", database_url.to_owned()),
        ("REDIS_URL", redis_url.to_owned()),
        ("NATS_URL", nats_url.to_owned()),
        ("JWT_SECRET", "e2e-jwt-secret-only-for-tests".to_owned()),
        ("OPERATOR_API_KEYS", operator_keys()),
        ("RATE_LIMIT_DISABLED", "true".to_owned()),
        ("COORDINATOR_PORT", addr.port().to_string()),
    ];
    // `{coordinator}` in a value is this coordinator's own address, which
    // is only known now (e.g. for OIDC_REDIRECT_URL).
    let base = format!("http://127.0.0.1:{}", addr.port());
    pairs.extend(
        extra
            .iter()
            .map(|(k, v)| (*k, v.replace("{coordinator}", &base))),
    );
    let vars = lookup(&pairs);
    let config = api_coordinator::Config::from_lookup(&|k| vars.get(k).cloned())
        .expect("coordinator config");
    let state = api_coordinator::build_state(&config)
        .await
        .expect("coordinator state");
    let mut tasks = api_coordinator::start_background_tasks(&state, &config);
    let app = api_coordinator::build_router(state, &config.rate_limits);
    tasks.push(tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    }));

    Coordinator {
        base: format!("http://127.0.0.1:{}", addr.port()),
        tasks,
    }
}

async fn spawn_worker(redis_url: &str, nats_url: &str, extra: &[(&'static str, String)]) -> Worker {
    spawn_worker_with(
        redis_url,
        nats_url,
        ("FANOUT_WORKER_SHARD_PREFIXES", SHARD_PREFIXES),
        None,
        extra,
    )
    .await
}

/// Starts a worker of the pool `pool` that shares `shards` (a
/// FANOUT_WORKER_SHARD_POOL value) with the pool's other members. Returns
/// once it holds every shard assigned to it (the others have handed theirs
/// over) and is subscribed to each.
pub async fn spawn_pool_worker(stack: &Stack, pool: &str, shards: &str) -> Worker {
    spawn_worker_with(
        &stack.redis_url,
        &stack.nats_url,
        ("FANOUT_WORKER_SHARD_POOL", shards),
        Some(pool),
        &stack.shared_settings,
    )
    .await
}

async fn spawn_worker_with(
    redis_url: &str,
    nats_url: &str,
    shards: (&str, &str),
    pool: Option<&str>,
    extra: &[(&'static str, String)],
) -> Worker {
    fanout_worker::install_crypto_provider();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let ws_url = format!("ws://127.0.0.1:{}", addr.port());

    let mut pairs = vec![
        ("REDIS_URL", redis_url.to_owned()),
        ("NATS_URL", nats_url.to_owned()),
        (shards.0, shards.1.to_owned()),
        (
            "FANOUT_WORKER_POOL_NAME",
            pool.unwrap_or_default().to_owned(),
        ),
        ("FANOUT_WORKER_PORT", addr.port().to_string()),
        ("WORKER_PUBLIC_URL", ws_url.clone()),
        ("OPERATOR_API_KEYS", operator_keys()),
        ("RATE_LIMIT_DISABLED", "true".to_owned()),
    ];
    pairs.extend(extra.iter().cloned());
    let vars = lookup(&pairs);
    let config =
        fanout_worker::Config::from_lookup(&|k| vars.get(k).cloned()).expect("worker config");
    let state = fanout_worker::build_state(config)
        .await
        .expect("worker state (is another worker still holding the shards?)");
    let mut tasks = fanout_worker::start_background_tasks(&state);
    let app = fanout_worker::build_router(state.clone());
    tasks.push(tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    }));

    // Wait until every shard subscription is live, or alerts could be missed.
    // A pool member waits until a round has ended with every shard assigned
    // to it held (the same condition as its readiness).
    let deadline = Instant::now() + Duration::from_secs(15);
    let settled = |state: &fanout_worker::WorkerState| match &state.ownership {
        fanout_worker::ownership::Ownership::Pool(_) => {
            state.ownership.is_healthy()
                && state.health.subscriptions_up.load(Ordering::Relaxed) >= state.held.len()
        }
        fanout_worker::ownership::Ownership::Fixed(_) => {
            !state.held.is_empty()
                && state.health.subscriptions_up.load(Ordering::Relaxed) >= state.held.len()
        }
    };
    while !settled(&state) {
        assert!(
            Instant::now() < deadline,
            "the worker's shard subscriptions never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    Worker {
        ws_url,
        state,
        tasks,
    }
}

// ------------------------------------------------------------ containers

/// A host port that is free right now. Docker binds it a moment later; the
/// gap is too short to matter for a test.
pub(crate) fn free_host_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind a free port")
        .local_addr()
        .expect("local addr")
        .port()
}

async fn start_postgres() -> (String, ContainerAsync<Postgres>) {
    let container = Postgres::default()
        .with_mapped_port(free_host_port(), 5432.tcp())
        .start()
        .await
        .expect("start postgres testcontainer (is Docker running?)");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped postgres port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");

    // The port accepts connections a little before Postgres accepts logins.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match infra::db::connect(&url).await {
            Ok(pool) => {
                drop(pool);
                break;
            }
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "postgres never became ready: {e:?}"
                );
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
    (url, container)
}

async fn start_redis() -> (String, ContainerAsync<Redis>) {
    let container = Redis::default()
        .with_tag("7-alpine")
        .with_mapped_port(free_host_port(), REDIS_PORT.tcp())
        .start()
        .await
        .expect("start redis testcontainer (is Docker running?)");
    let port = container
        .get_host_port_ipv4(REDIS_PORT)
        .await
        .expect("mapped redis port");
    (format!("redis://127.0.0.1:{port}"), container)
}

async fn start_nats() -> (String, ContainerAsync<Nats>) {
    let container = Nats::default()
        .with_cmd(&NatsServerCmd::default().with_jetstream())
        .with_mapped_port(free_host_port(), 4222.tcp())
        .start()
        .await
        .expect("start nats testcontainer (is Docker running?)");
    let port = container
        .get_host_port_ipv4(4222)
        .await
        .expect("mapped nats port");
    (format!("nats://127.0.0.1:{port}"), container)
}

// ------------------------------------------------------------- websocket

type WsStreamInner = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// What arrived on a device's socket.
#[derive(Debug)]
pub enum Frame {
    /// A binary frame: an alert.
    Alert(Value),
    /// A text frame: a control message such as `replay_complete`.
    Control(Value),
    /// The server closed the connection (or it broke).
    Closed,
}

pub struct Replay {
    pub alert_ids: Vec<String>,
    /// The alerts themselves, as received.
    pub alerts: Vec<Value>,
    /// The `alert_cancelled` messages that came with them.
    pub cancellations: Vec<Value>,
    pub reported: u64,
}

pub struct Socket {
    inner: WsStreamInner,
}

pub async fn connect_with_ticket(
    ws_url: &str,
    device_id: Uuid,
    ticket: &str,
) -> Result<Socket, WsError> {
    let url = format!("{ws_url}/connect/{device_id}?ticket={ticket}");
    let (inner, _) = tokio_tungstenite::connect_async(url.as_str()).await?;
    Ok(Socket { inner })
}

/// The HTTP status the server refused the WebSocket upgrade with, if it did.
pub fn http_status(error: &WsError) -> Option<u16> {
    if let WsError::Http(response) = error {
        Some(response.status().as_u16())
    } else {
        None
    }
}

impl Socket {
    /// The next frame, or `None` if nothing arrives within `within`.
    pub async fn next_frame(&mut self, within: Duration) -> Option<Frame> {
        let deadline = Instant::now() + within;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let next = tokio::time::timeout(remaining, self.inner.next())
                .await
                .ok()?;
            match next {
                Some(Ok(Message::Binary(bytes))) => {
                    return Some(Frame::Alert(
                        serde_json::from_slice(&bytes).expect("alert frames are JSON"),
                    ));
                }
                Some(Ok(Message::Text(text))) => {
                    return Some(Frame::Control(
                        serde_json::from_str(text.as_str()).expect("control frames are JSON"),
                    ));
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Some(Frame::Closed),
                Some(Ok(_)) => {} // ping, pong
            }
        }
    }

    /// The next alert, skipping control messages; `None` on timeout or close.
    pub async fn next_alert(&mut self, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.next_frame(remaining).await {
                Some(Frame::Alert(alert)) => return Some(alert),
                Some(Frame::Control(_)) => {}
                Some(Frame::Closed) | None => return None,
            }
        }
    }

    /// Reads until the server announces the connect-time replay is done.
    pub async fn finish_replay(&mut self) -> Replay {
        self.finish_replay_within(Duration::from_secs(15)).await
    }

    /// The same, for tests that break something the replay needs: no more
    /// than `patience` between two messages.
    pub async fn finish_replay_within(&mut self, patience: Duration) -> Replay {
        let mut alert_ids = Vec::new();
        let mut alerts = Vec::new();
        let mut cancellations = Vec::new();
        loop {
            match self.next_frame(patience).await {
                Some(Frame::Alert(alert)) => {
                    alert_ids.push(alert["id"].as_str().expect("alert id").to_owned());
                    alerts.push(alert);
                }
                Some(Frame::Control(control)) if control["type"] == "replay_complete" => {
                    return Replay {
                        alert_ids,
                        alerts,
                        cancellations,
                        reported: control["replayed"].as_u64().expect("replayed count"),
                    };
                }
                Some(Frame::Control(control)) if control["type"] == "alert_cancelled" => {
                    cancellations.push(control);
                }
                Some(Frame::Control(_)) => {}
                Some(Frame::Closed) => panic!("the server closed the socket during the replay"),
                None => panic!("the replay did not finish within {patience:?}"),
            }
        }
    }

    /// The next `alert_cancelled` message, skipping everything else.
    pub async fn next_cancellation(&mut self, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.next_frame(remaining).await {
                Some(Frame::Control(control)) if control["type"] == "alert_cancelled" => {
                    return Some(control)
                }
                Some(Frame::Closed) | None => return None,
                Some(_) => {}
            }
        }
    }

    /// Acknowledges an alert the way a device does.
    pub async fn ack(&mut self, alert: &Value) {
        let revised_at = match &alert["updated_at"] {
            Value::Null => &alert["created_at"],
            updated_at => updated_at,
        };
        let message = json!({
            "type": "ack",
            "alert_id": alert["id"],
            "created_at": revised_at,
        });
        self.inner
            .send(Message::Text(message.to_string().into()))
            .await
            .expect("send ack");
    }

    /// Starts the close handshake and checks the server answers it properly
    /// (a reset without a close reply is an error).
    /// Sends any text frame; returns false if the socket is already gone.
    pub async fn send_text(&mut self, text: String) -> bool {
        self.inner.send(Message::Text(text.into())).await.is_ok()
    }

    pub async fn close_cleanly(&mut self) -> Result<(), String> {
        self.inner
            .send(Message::Close(None))
            .await
            .map_err(|e| format!("sending the close frame: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.inner.next()).await {
                Err(_) => return Err("the server never answered the close".to_owned()),
                Ok(None) | Ok(Some(Ok(Message::Close(_)))) => return Ok(()),
                Ok(Some(Err(e))) => return Err(format!("the close handshake failed: {e}")),
                Ok(Some(Ok(_))) => {}
            }
        }
    }
}

// ------------------------------------------------------------------- sse

pub struct SseStream {
    response: reqwest::Response,
    buffer: String,
}

impl SseStream {
    /// The data of the next event with this name, or `None` on timeout.
    pub async fn next_event(&mut self, name: &str, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        loop {
            while let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                if let Some(data) = event_data(&block, name) {
                    return Some(data);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.response.chunk()).await {
                Ok(Ok(Some(chunk))) => self.buffer.push_str(&String::from_utf8_lossy(&chunk)),
                _ => return None,
            }
        }
    }
}

fn event_data(block: &str, name: &str) -> Option<Value> {
    let mut event = "";
    let mut data = String::new();
    for line in block.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            event = value.trim();
        } else if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.trim_start());
        }
    }
    if event == name && !data.is_empty() {
        serde_json::from_str(&data).ok()
    } else {
        None
    }
}
