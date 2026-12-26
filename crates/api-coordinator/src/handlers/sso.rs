//! Dashboard sign-in through the identity provider (see [`crate::sso`]).

use axum::extract::{Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, LOCATION, SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::errors::ApiError;
use crate::extractors::operator_auth::Operator;
use crate::services::audit_service::AuditAction;
use crate::sso::config::WHOLE_DEPLOYMENT;
use crate::sso::provider::SsoError;
use crate::sso::{Access, Wanted};
use crate::AppState;

/// A short page for the person in the browser. Plain text, so nothing from
/// the provider or the URL can ever be rendered as HTML.
fn page(status: StatusCode, text: &str) -> Response {
    (
        status,
        [
            (CONTENT_TYPE, "text/plain; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
        ],
        format!("{text}\n\nBack to the dashboard: /dashboard\n"),
    )
        .into_response()
}

/// Asks someone with a role in several organisations which one to work in.
/// The only page here that is HTML: it holds nothing but role names and
/// organisation names, which are letters, digits and `-`.
fn choice_page(choices: &[Access]) -> Response {
    let links: String = choices
        .iter()
        .map(|access| {
            let (value, name) = match &access.org {
                Some(org) => (org.as_str(), org.as_str()),
                None => (WHOLE_DEPLOYMENT, "The whole deployment"),
            };
            let role = access.role;
            format!("<li><a href=\"/dashboard/login?org={value}\">{name}</a> ({role})</li>\n")
        })
        .collect();
    let html = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>PulseGrid: choose where to work</title>\n</head>\n<body>\n\
         <h1>Where do you want to work?</h1>\n\
         <p>Your account has a role in more than one place, and a session is for one of them. \
         To change it later, sign out and sign in again.</p>\n<ul>\n{links}</ul>\n</body>\n</html>\n"
    );
    (
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                CONTENT_SECURITY_POLICY,
                "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
            (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response()
}

fn cookies(headers: &HeaderMap) -> Option<&str> {
    headers.get(COOKIE).and_then(|v| v.to_str().ok())
}

fn not_configured() -> Response {
    page(
        StatusCode::NOT_FOUND,
        "Sign-in is not set up on this server. Use an operator key.",
    )
}

/// `GET /dashboard/sso` (open): whether sign-in is on, for the page.
pub async fn sso_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({ "sso": state.sso.is_some() }))
}

#[derive(Debug, Deserialize)]
pub struct Login {
    /// An organisation, or `*` for the whole deployment.
    org: Option<String>,
}

/// `GET /dashboard/login` (open): sends the browser to the provider. With
/// `?org=`, to sign in to that organisation.
pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<Login>,
) -> Response {
    let Some(sso) = &state.sso else {
        return not_configured();
    };
    if query
        .org
        .as_deref()
        .is_some_and(|o| Wanted::parse(o).is_none())
    {
        return page(StatusCode::BAD_REQUEST, "This sign-in link is not valid.");
    }
    let browser = cookies(&headers).and_then(|h| sso.login_cookie_value(h));
    match sso.start_login(query.org, browser).await {
        Ok((url, cookie)) => (
            StatusCode::SEE_OTHER,
            [
                (LOCATION, url.as_str()),
                (SET_COOKIE, cookie.as_str()),
                (CACHE_CONTROL, "no-store"),
            ],
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "could not start a sign-in");
            state.metrics.sso_sign_ins.inc("provider_error");
            page(
                StatusCode::SERVICE_UNAVAILABLE,
                "The identity provider cannot be reached right now. Try again in a minute.",
            )
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// `GET /dashboard/auth/callback` (open): where the provider sends the
/// browser back. Checks everything, makes the session and sets its cookie.
pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Response {
    let Some(sso) = &state.sso else {
        return not_configured();
    };
    let metrics = &state.metrics.sso_sign_ins;
    if let Some(error) = &query.error {
        let error: String = error
            .chars()
            .take(64)
            .filter(|c| c.is_ascii_graphic())
            .collect();
        tracing::warn!(%error, "the identity provider sent an error instead of a code");
        metrics.inc("refused");
        return page(
            StatusCode::BAD_REQUEST,
            &format!("The identity provider did not sign you in ({error})."),
        );
    }
    let (Some(code), Some(login_state)) = (query.code.as_deref(), query.state.as_deref()) else {
        metrics.inc("bad_request");
        return page(StatusCode::BAD_REQUEST, "This sign-in link is incomplete.");
    };
    if code.len() > 2048 || login_state.len() > 128 {
        metrics.inc("bad_request");
        return page(StatusCode::BAD_REQUEST, "This sign-in link is not valid.");
    }
    let browser = cookies(&headers).and_then(|h| sso.login_cookie_value(h));
    match sso.finish_login(login_state, code, browser).await {
        Ok((session, cookie)) => {
            metrics.inc("ok");
            let operator = Operator {
                name: session.name.as_str().into(),
                role: session.role,
                scope: session.scope(),
                expires_at: Some(session.expires_at),
                request_id: headers
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned),
            };
            state
                .audit
                .record(&operator, AuditAction::SessionStart, "dashboard", "ok")
                .await;
            (
                StatusCode::SEE_OTHER,
                [
                    (LOCATION, "/dashboard".to_string()),
                    (SET_COOKIE, sso.set_cookie(&cookie)),
                    (CACHE_CONTROL, "no-store".to_string()),
                ],
            )
                .into_response()
        }
        Err(SsoError::NoRole(who)) => {
            tracing::warn!(person = %who, "signed in at the provider, but no group maps to a role there");
            metrics.inc("no_role");
            page(
                StatusCode::FORBIDDEN,
                "You signed in, but your account is in no group that has a PulseGrid role here. \
                 Ask an administrator to add you to one.",
            )
        }
        Err(SsoError::Choose(choices)) => {
            metrics.inc("choose_org");
            choice_page(&choices)
        }
        Err(SsoError::UnknownState) => {
            metrics.inc("unknown_state");
            page(
                StatusCode::BAD_REQUEST,
                "This sign-in link expired or was already used. Sign in again.",
            )
        }
        Err(SsoError::OtherBrowser) => {
            tracing::warn!("a sign-in was finished in another browser than it was started in");
            metrics.inc("other_browser");
            page(
                StatusCode::BAD_REQUEST,
                "This sign-in was not started in this browser. If someone sent you the link, \
                 do not use it. Otherwise make sure cookies are allowed and sign in again.",
            )
        }
        Err(e @ (SsoError::InvalidToken(_) | SsoError::Refused(_))) => {
            tracing::warn!(error = %e, "a sign-in was refused");
            metrics.inc("refused");
            page(
                StatusCode::UNAUTHORIZED,
                "The sign-in could not be verified. Sign in again.",
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "a sign-in failed");
            metrics.inc("provider_error");
            page(
                StatusCode::SERVICE_UNAVAILABLE,
                "Signing in failed on the server side. Try again in a minute.",
            )
        }
    }
}

/// `POST /dashboard/logout` (signed in, or any operator key): ends this
/// session, clears its cookie and names the provider's own sign-out page.
pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    operator: Operator,
) -> Response {
    let Some(sso) = &state.sso else {
        return Json(json!({ "logout_url": null })).into_response();
    };
    if let Some(cookie) = cookies(&headers).and_then(|h| sso.cookie_value(h)) {
        if let Err(e) = sso.sign_out(cookie).await {
            tracing::warn!(error = %e, "could not delete a session; it expires on its own");
        }
        state
            .audit
            .record(&operator, AuditAction::SessionEnd, "dashboard", "ok")
            .await;
    }
    (
        [(SET_COOKIE, sso.clear_cookie())],
        Json(json!({ "logout_url": sso.provider_logout_url().await })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct RevokeSessions {
    org: Option<String>,
}

/// `POST /admin/sessions/revoke` (admins): ends every dashboard session, or
/// with `?org=` those of one organisation. An admin of an organisation ends
/// those of their own.
pub async fn revoke_sessions(
    State(state): State<AppState>,
    operator: Operator,
    Query(query): Query<RevokeSessions>,
) -> Response {
    let scope = match operator.scope.within(query.org.as_deref()) {
        Ok(scope) => scope,
        Err(e) => return ApiError(e).into_response(),
    };
    let Some(sso) = &state.sso else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "sign-in is not set up on this server" })),
        )
            .into_response();
    };
    let target = match scope.org_name() {
        Some(org) => format!("dashboard:{org}"),
        None => "dashboard".to_owned(),
    };
    match sso.sign_out_everyone(&scope).await {
        Ok(generation) => {
            state
                .audit
                .record(&operator, AuditAction::SessionsRevoke, &target, "ok")
                .await;
            Json(json!({
                "revoked": true,
                "org": scope.org_name(),
                "generation": generation,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "could not end the sessions");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "sessions cannot be changed right now" })),
            )
                .into_response()
        }
    }
}
