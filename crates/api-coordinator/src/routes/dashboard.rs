use axum::routing::{get, post};
use axum::Router;

use crate::config::RateLimits;
use crate::extractors::operator_auth::require_operator;
use crate::handlers::dashboard::{app_css, app_js, devices, page, stream, whoami};
use crate::handlers::sso::{callback, login, logout, sso_status};
use crate::middleware::rate_limit::with_limit;
use crate::AppState;
use domain::OperatorRole;

/// The live dashboard. The page and its two static files hold no secrets and
/// are open, and so are the sign-in routes; the delivery stream needs the
/// operator key (`X-API-Key`, which the page sends with `fetch`, as the
/// browser's `EventSource` cannot set headers) or a sign-in session cookie.
/// Any role may watch; sending an alert from the page needs a dispatcher.
pub fn router(state: &AppState, limits: &RateLimits) -> Router<AppState> {
    let public = Router::new()
        .route("/dashboard", get(page))
        .route("/dashboard/app.js", get(app_js))
        .route("/dashboard/app.css", get(app_css))
        .route("/dashboard/sso", get(sso_status))
        .route("/dashboard/login", get(login))
        .route("/dashboard/auth/callback", get(callback));

    let private = Router::new()
        .route("/dashboard/stream", get(stream))
        .route("/dashboard/devices", get(devices))
        .route("/dashboard/whoami", get(whoami))
        .route("/dashboard/logout", post(logout))
        .layer(axum::middleware::from_fn_with_state(
            state.operator_gate(OperatorRole::Viewer),
            require_operator,
        ));

    with_limit(public.merge(private), limits.location, limits)
}
