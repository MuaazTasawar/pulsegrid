use api_coordinator::{
    build_router, build_state, init_tracing, install_crypto_provider, shutdown_signal,
    start_background_tasks, Config,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    init_tracing(config.log_json);
    install_crypto_provider();

    tracing::info!(environment = ?config.environment, "starting api-coordinator");
    infra::operator_keys::log_operator_keys(&config.operator_keys, "the operator endpoints");
    if config.rate_limits.disabled {
        tracing::warn!("rate limiting is DISABLED (RATE_LIMIT_DISABLED=true)");
    }

    // Listening starts before the dependencies are waited for, so a stop
    // request in that time is honoured too (as process 1 of a container an
    // unhandled SIGTERM would be ignored).
    let mut shutdown = Box::pin(shutdown_signal());
    let state = tokio::select! {
        state = build_state(&config) => state?,
        _ = &mut shutdown => return Ok(()),
    };
    let _background_tasks = start_background_tasks(&state, &config);
    let app = build_router(state, &config.rate_limits);

    let addr = format!("0.0.0.0:{}", config.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(%addr, "api-coordinator listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await?;

    Ok(())
}
