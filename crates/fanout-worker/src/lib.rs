pub mod catch_up;
pub mod config;
pub mod connection_registry;
pub mod control;
pub mod lease;
pub mod metrics;
pub mod ops;
pub mod ownership;
pub mod rate_limit;
pub mod replay;
pub mod subscriber;
pub mod ws;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use domain::AppError;
use tokio::signal;
use tokio::task::JoinHandle;

pub use config::Config;
use config::ShardMode;
use connection_registry::ConnectionRegistry;
use metrics::WorkerMetrics;
use ownership::{HeldShards, Ownership, Subscriptions};
use replay::ReplayMetrics;

/// Tracks how many shard subscriptions are live (for `/ready`).
#[derive(Default)]
pub struct Health {
    pub subscriptions_up: AtomicUsize,
}

impl Health {
    /// Counts one live subscription until the guard is dropped.
    pub fn subscription_guard(self: &Arc<Self>) -> SubscriptionGuard {
        self.subscriptions_up.fetch_add(1, Ordering::Relaxed);
        SubscriptionGuard(self.clone())
    }
}

/// See [`Health::subscription_guard`].
pub struct SubscriptionGuard(Arc<Health>);

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        self.0.subscriptions_up.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct WorkerState {
    pub config: Arc<Config>,
    pub registry: ConnectionRegistry,
    pub tickets: infra::WsTicketStore,
    pub locations: infra::DeviceLocationStore,
    pub revocations: infra::RevocationStore,
    pub presence: infra::PresenceRegistry,
    pub stats: infra::AlertStatsStore,
    pub ack_cursors: infra::AckCursorStore,
    pub shards: infra::ShardRegistry,
    pub redis: infra::redis::Pool,
    pub nats: infra::nats::Client,
    /// How this worker holds its shards: fixed leases, or a pool.
    pub ownership: Ownership,
    /// The shards held right now.
    pub held: HeldShards,
    pub subscriptions: Subscriptions,
    pub health: Arc<Health>,
    pub metrics: Arc<WorkerMetrics>,
    pub replay_metrics: Arc<ReplayMetrics>,
}

/// Installs the TLS crypto provider the NATS client needs. Safe to call more
/// than once.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Sets up logging: `RUST_LOG` decides what is shown (default `info`), and
/// `json` switches to one JSON object per line. Safe to call more than once.
pub fn init_tracing(json: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    let result = if json {
        builder.json().try_init()
    } else {
        builder.try_init()
    };
    let _ = result; // already initialised (for example in tests)
}

/// Connects to Redis and NATS, waiting up to `STARTUP_WAIT_SECS` for them to
/// be reachable, and builds the shared state. With fixed
/// shards it claims their leases now, failing if another worker owns one of
/// them; a pool member claims its shards in its first rebalancing round,
/// started by `start_background_tasks`.
pub async fn build_state(config: Config) -> Result<WorkerState, AppError> {
    let wait = infra::startup::StartupWait::new(Duration::from_secs(config.startup_wait_secs));
    let redis = wait.redis(&config.redis_url).await?;
    tracing::info!(redis = %infra::redis::describe(&config.redis_url), "redis connected");

    let nats = wait
        .nats(
            &config.nats_url,
            Duration::from_secs(config.alert_stream_max_age_secs),
            config.nats_stream_replicas,
        )
        .await?;
    tracing::info!("nats connected, alert stream ready");

    let shards = infra::ShardRegistry::new(redis.clone());
    let ownership = Ownership::new(
        &config.shards,
        shards.clone(),
        infra::WorkerPoolRegistry::new(redis.clone()),
        &config.public_url,
        config.lease_ttl_secs,
    );
    let held = match (&ownership, &config.shards) {
        (Ownership::Fixed(lease), ShardMode::Fixed(prefixes)) => {
            lease.acquire_all().await?;
            tracing::info!(
                shards = ?prefixes,
                url = %config.public_url,
                ttl_secs = config.lease_ttl_secs,
                "shard leases acquired"
            );
            HeldShards::new(prefixes.iter().cloned())
        }
        _ => HeldShards::default(),
    };

    let metrics = WorkerMetrics::new();
    let replay_metrics = ReplayMetrics::new(&metrics.registry);

    Ok(WorkerState {
        registry: ConnectionRegistry::new(),
        tickets: infra::WsTicketStore::new(redis.clone()),
        locations: infra::DeviceLocationStore::new(redis.clone()),
        revocations: infra::RevocationStore::new(redis.clone()),
        presence: infra::PresenceRegistry::new(redis.clone()),
        stats: infra::AlertStatsStore::new(redis.clone()),
        ack_cursors: infra::AckCursorStore::new(redis.clone()),
        shards,
        redis,
        nats,
        ownership,
        held,
        subscriptions: Subscriptions::default(),
        health: Arc::new(Health::default()),
        metrics,
        replay_metrics,
        config: Arc::new(config),
    })
}

/// Starts the lease renewal (fixed shards) or the pool's rebalancing loop,
/// the per-shard alert subscribers, the control message subscriber and the
/// alert stream's keeper.
/// Abort the handles to stop them; per-shard subscriptions are stopped with
/// `state.subscriptions.stop_all()`.
pub fn start_background_tasks(state: &WorkerState) -> Vec<JoinHandle<()>> {
    let mut tasks = Vec::new();
    match &state.ownership {
        Ownership::Fixed(lease) => {
            tasks.push(lease.spawn_refresher());
            let state = state.clone();
            tasks.push(tokio::spawn(async move {
                for shard in state.held.snapshot() {
                    state.subscriptions.start(&state, &shard).await;
                }
            }));
        }
        Ownership::Pool(pool) => tasks.push(pool.spawn(state)),
    }
    tasks.push(control::spawn_control_subscriber(state));
    tasks.push(infra::nats::spawn_stream_keeper(
        state.nats.clone(),
        Duration::from_secs(state.config.alert_stream_max_age_secs),
        state.config.nats_stream_replicas,
    ));
    tasks
}

/// The worker's HTTP application. Serve it with
/// `into_make_service_with_connect_info::<SocketAddr>()` so the connection
/// rate limiter can see client addresses.
pub fn build_router(state: WorkerState) -> Router {
    let connect = rate_limit::with_connect_limit(
        Router::new().route("/connect/{device_id}", get(ws::ws_upgrade_handler)),
        &state.config,
    );
    let admin = Router::new()
        .route("/admin/presence/{device_id}", get(ops::presence))
        .layer(axum::middleware::from_fn_with_state(
            state.config.operator_keys.clone(),
            ops::require_operator,
        ));

    Router::new()
        .merge(connect)
        .merge(admin)
        .route("/health", get(ops::health))
        .route("/ready", get(ops::ready))
        .route("/metrics", get(ops::metrics))
        .with_state(state)
}

pub async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("shutdown signal received");
}
