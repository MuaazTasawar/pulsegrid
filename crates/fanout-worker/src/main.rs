use std::future::IntoFuture;
use std::net::SocketAddr;
use std::time::Duration;

use fanout_worker::{
    build_router, build_state, init_tracing, install_crypto_provider, shutdown_signal,
    start_background_tasks, Config,
};

/// After a shutdown signal, open WebSockets are closed and we wait this long
/// for the server to finish before giving up.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    init_tracing(config.log_json);
    install_crypto_provider();

    tracing::info!(
        instance_id = %config.instance_id,
        shards = ?config.shards,
        "starting fanout-worker"
    );
    infra::operator_keys::log_operator_keys(&config.operator_keys, "the /admin endpoints");
    if config.rate_limit_disabled {
        tracing::warn!("rate limiting is DISABLED (RATE_LIMIT_DISABLED=true)");
    }

    // Listen before claiming the shards, so a client that learns about this
    // worker the moment the lease appears can already connect.
    let addr = format!("0.0.0.0:{}", config.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    // Listening starts before the dependencies are waited for, so a stop
    // request in that time is honoured too (as process 1 of a container an
    // unhandled SIGTERM would be ignored). Leases claimed just before the
    // stop run out on their own.
    let mut shutdown = Box::pin(shutdown_signal());
    let state = tokio::select! {
        state = build_state(config) => state?,
        _ = &mut shutdown => return Ok(()),
    };
    let tasks = start_background_tasks(&state);
    tracing::info!(%addr, "fanout-worker listening");

    let app = build_router(state.clone());
    let closing = state.clone();
    let (signalled_tx, signalled_rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.await;
        // A pool member leaves the pool first, so its devices are told their
        // shard moved before the sockets close.
        closing.ownership.leave_pool(&closing).await;
        // Open WebSockets would keep a graceful shutdown waiting forever.
        closing.registry.close_all();
        let _ = signalled_tx.send(());
    })
    .into_future();
    tokio::pin!(server);

    // The grace period starts when the shutdown signal arrives, not before.
    let grace = async move {
        let _ = signalled_rx.await;
        tokio::time::sleep(SHUTDOWN_GRACE).await;
    };
    tokio::select! {
        result = &mut server => result?,
        _ = grace => tracing::warn!("shutdown grace period elapsed; exiting anyway"),
    }

    for task in tasks {
        task.abort();
    }
    state.subscriptions.stop_all();
    state.ownership.release_all(&state).await;
    tracing::info!("shard leases released; bye");
    Ok(())
}
