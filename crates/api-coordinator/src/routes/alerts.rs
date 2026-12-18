use axum::routing::{get, patch, post};
use axum::Router;

use crate::config::RateLimits;
use crate::extractors::operator_auth::require_operator;
use crate::handlers::alerts::{cancel_alert, dispatch_alert, get_alert, list_alerts, update_alert};
use crate::middleware::rate_limit::with_limit;
use crate::AppState;
use domain::OperatorRole;

/// Alert endpoints, operators only (`X-API-Key`): dispatching, updating and
/// cancelling need the dispatcher role, reading any role. The rate limit is the outer layer on
/// purpose, so guessing API keys is throttled too. Dispatching has its own
/// tight limit; the read endpoints use the more generous one.
pub fn router(state: &AppState, limits: &RateLimits) -> Router<AppState> {
    let auth =
        |role| axum::middleware::from_fn_with_state(state.operator_gate(role), require_operator);

    let dispatch = with_limit(
        Router::new()
            .route("/alerts", post(dispatch_alert))
            .layer(auth(OperatorRole::Dispatcher)),
        limits.alerts,
        limits,
    );
    // As tight as dispatching but counted apart, so that a burst of alerts
    // never stops an operator from calling one of them off.
    let changes = with_limit(
        Router::new()
            .route("/alerts/{id}", patch(update_alert))
            .route("/alerts/{id}/cancel", post(cancel_alert))
            .layer(auth(OperatorRole::Dispatcher)),
        limits.alerts,
        limits,
    );
    let reads = with_limit(
        Router::new()
            .route("/alerts", get(list_alerts))
            .route("/alerts/{id}", get(get_alert))
            .layer(auth(OperatorRole::Viewer)),
        limits.location,
        limits,
    );

    dispatch.merge(changes).merge(reads)
}
