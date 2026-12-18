use axum::routing::{delete, get, post};
use axum::Router;

use crate::config::RateLimits;
use crate::extractors::operator_auth::require_operator;
use crate::handlers::admin::{
    create_enrolment_key, delete_device, list_audit, list_enrolment_keys, revoke_device,
    revoke_enrolment_key,
};
use crate::handlers::sso::revoke_sessions;
use crate::middleware::rate_limit::with_limit;
use crate::AppState;
use domain::OperatorRole;

/// Device administration, enrolment keys and the audit trail: admins only.
pub fn router(state: &AppState, limits: &RateLimits) -> Router<AppState> {
    let routes = Router::new()
        .route("/admin/devices/{id}/revoke", post(revoke_device))
        .route("/admin/devices/{id}", delete(delete_device))
        .route("/admin/audit", get(list_audit))
        .route("/admin/sessions/revoke", post(revoke_sessions))
        .route(
            "/admin/enrolment-keys",
            post(create_enrolment_key).get(list_enrolment_keys),
        )
        .route(
            "/admin/enrolment-keys/{id}/revoke",
            post(revoke_enrolment_key),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.operator_gate(OperatorRole::Admin),
            require_operator,
        ));

    with_limit(routes, limits.location, limits)
}
