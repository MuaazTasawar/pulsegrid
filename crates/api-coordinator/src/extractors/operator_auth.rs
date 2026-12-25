use std::sync::Arc;

use axum::extract::{FromRef, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method};
use axum::middleware::Next;
use axum::response::Response;
use chrono::{DateTime, Utc};
use domain::{ApiKeys, AppError, OperatorRole, Scope};

use crate::errors::ApiError;
use crate::services::audit_service::{AuditAction, AuditService};
use crate::sso::{Sso, CSRF_HEADER};

const API_KEY_HEADER: &str = "x-api-key";
const REQUEST_ID_HEADER: &str = "x-request-id";

/// The operator who made a request: the name tied to the API key they sent
/// (see `OPERATOR_API_KEYS`), the key's role, and the request id, so an
/// action can be written to the audit trail and matched to its log lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    pub name: Arc<str>,
    pub role: OperatorRole,
    /// What the operator may see and change: everything, or what belongs to
    /// their organisation.
    pub scope: Scope,
    /// When the key that was used stops working, if it ever does.
    pub expires_at: Option<DateTime<Utc>>,
    pub request_id: Option<String>,
}

/// Why a request was not let through.
#[derive(Debug)]
enum Refusal {
    /// No key, or one that is not configured. Nobody to attribute it to.
    Unknown,
    /// A configured key whose expiry has passed.
    Expired(Operator),
    /// A valid key whose role is below what the route needs.
    Forbidden(Operator, OperatorRole),
    /// A signed-in person's request that changes something but lacks the
    /// CSRF header.
    NoCsrfHeader(Operator),
    /// The session store could not be asked.
    Unavailable,
}

impl Refusal {
    fn into_error(self) -> ApiError {
        match self {
            // The same answer as an unknown key: an old key that leaked
            // tells its finder nothing.
            Refusal::Unknown | Refusal::Expired(_) => ApiError(AppError::Unauthorized),
            Refusal::Forbidden(_, required) => ApiError(AppError::Forbidden(format!(
                "this needs the {required} role"
            ))),
            Refusal::NoCsrfHeader(_) => ApiError(AppError::Forbidden(format!(
                "a signed-in request that changes something needs the {CSRF_HEADER} header"
            ))),
            Refusal::Unavailable => ApiError(AppError::ServiceUnavailable(
                "sessions cannot be checked right now".into(),
            )),
        }
    }
}

fn request_id(headers: &HeaderMap) -> Option<String> {
    // Set by the request id middleware, which already sanitised it.
    headers
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn identify(
    headers: &HeaderMap,
    keys: &ApiKeys,
    required: OperatorRole,
) -> Result<Operator, Refusal> {
    let presented = headers
        .get(API_KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // An empty key set (nothing configured) rejects everything, and the
    // answer is identical for "no key", "wrong key" and "not configured".
    let found = keys.identify(presented).ok_or(Refusal::Unknown)?;
    // Every log line of this request names the operator. `make_span`
    // declares the field; outside an HTTP span this does nothing.
    tracing::Span::current().record("operator", found.name);
    let operator = Operator {
        name: Arc::from(found.name),
        role: found.role,
        scope: found.scope(),
        expires_at: found.expires_at,
        request_id: request_id(headers),
    };
    if found.is_expired(Utc::now()) {
        return Err(Refusal::Expired(operator));
    }
    if !found.role.allows(required) {
        return Err(Refusal::Forbidden(operator, required));
    }
    Ok(operator)
}

/// A key in `X-API-Key` decides; without one, a dashboard session cookie
/// (when sign-in is on). A cookie-authenticated request that changes
/// something must also carry the CSRF header.
async fn identify_request(
    headers: &HeaderMap,
    method: &Method,
    keys: &ApiKeys,
    sso: Option<&Sso>,
    required: OperatorRole,
) -> Result<Operator, Refusal> {
    let has_key = headers
        .get(API_KEY_HEADER)
        .is_some_and(|v| !v.as_bytes().is_empty());
    let cookie = sso.zip(
        headers
            .get(axum::http::header::COOKIE)
            .and_then(|v| v.to_str().ok()),
    );
    let (sso, cookie_header) = match cookie {
        Some(found) if !has_key => found,
        _ => return identify(headers, keys, required),
    };
    let Some(value) = sso.cookie_value(cookie_header) else {
        return Err(Refusal::Unknown);
    };
    let session = match sso.session(value).await {
        Ok(Some(session)) => session,
        Ok(None) => return Err(Refusal::Unknown),
        Err(e) => {
            tracing::warn!(error = %e, "could not check a dashboard session");
            return Err(Refusal::Unavailable);
        }
    };
    tracing::Span::current().record("operator", session.name.as_str());
    let operator = Operator {
        name: Arc::from(session.name.as_str()),
        role: session.role,
        scope: Scope::everything(),
        expires_at: Some(session.expires_at),
        request_id: request_id(headers),
    };
    let safe = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    if !safe && headers.get(CSRF_HEADER).map(|v| v.as_bytes()) != Some(b"1") {
        return Err(Refusal::NoCsrfHeader(operator));
    }
    if !session.role.allows(required) {
        return Err(Refusal::Forbidden(operator, required));
    }
    Ok(operator)
}

/// Use as a handler argument. Behind [`require_operator`] it reads the
/// identity the layer already established; on its own it checks the
/// `X-API-Key` header itself and accepts any role. Either way a request
/// without a valid, unexpired key is refused with 401.
impl<S> FromRequestParts<S> for Operator
where
    S: Send + Sync,
    ApiKeys: FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if let Some(operator) = parts.extensions.get::<Operator>() {
            return Ok(operator.clone());
        }
        identify(
            &parts.headers,
            &ApiKeys::from_ref(state),
            OperatorRole::Viewer,
        )
        .map_err(Refusal::into_error)
    }
}

/// The state [`require_operator`] runs with: the keys, the least role the
/// routes behind it need, and where refusals are recorded.
#[derive(Clone)]
pub struct OperatorGate {
    keys: ApiKeys,
    required: OperatorRole,
    audit: Option<AuditService>,
    sso: Option<Sso>,
}

impl OperatorGate {
    pub fn new(keys: ApiKeys, required: OperatorRole) -> Self {
        Self {
            keys,
            required,
            audit: None,
            sso: None,
        }
    }

    /// Also accepts dashboard sessions (see [`crate::sso`]).
    pub fn with_sso(mut self, sso: Sso) -> Self {
        self.sso = Some(sso);
        self
    }

    /// Records refusals of known operators (an expired key, or a role too
    /// low) in the audit trail. Unknown keys are not recorded: there is no
    /// one to attribute them to, and the rate limit already throttles them.
    pub fn with_audit(mut self, audit: AuditService) -> Self {
        self.audit = Some(audit);
        self
    }
}

/// Protects a whole router: `axum::middleware::from_fn_with_state(gate,
/// require_operator)`. A request needs a configured key that has not
/// expired (401 otherwise) and whose role is at least the gate's (403
/// otherwise). Handlers behind it can take an [`Operator`] argument to
/// learn who is calling.
pub async fn require_operator(
    State(gate): State<OperatorGate>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let identified = identify_request(
        request.headers(),
        request.method(),
        &gate.keys,
        gate.sso.as_ref(),
        gate.required,
    )
    .await;
    match identified {
        Ok(operator) => {
            request.extensions_mut().insert(operator);
            Ok(next.run(request).await)
        }
        Err(refusal) => {
            let target = format!("{} {}", request.method(), request.uri().path());
            let (operator, outcome) = match &refusal {
                Refusal::Unknown | Refusal::Unavailable => (None, ""),
                Refusal::Expired(op) => (Some(op), "expired"),
                Refusal::Forbidden(op, _) => (Some(op), "forbidden"),
                Refusal::NoCsrfHeader(op) => (Some(op), "no_csrf_header"),
            };
            if let Some(operator) = operator {
                tracing::warn!(
                    operator = %operator.name,
                    role = %operator.role,
                    required = %gate.required,
                    target,
                    outcome,
                    "operator request refused"
                );
                if let Some(audit) = &gate.audit {
                    audit
                        .record(operator, AuditAction::AccessDenied, &target, outcome)
                        .await;
                }
            }
            Err(refusal.into_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Extension, Router};
    use tower::ServiceExt;

    fn protected(keys: ApiKeys, role: OperatorRole) -> Router {
        Router::new()
            .route("/secret", get(|| async { "classified" }))
            .layer(axum::middleware::from_fn_with_state(
                OperatorGate::new(keys, role),
                require_operator,
            ))
    }

    async fn status(app: &Router, key: Option<&str>) -> StatusCode {
        let mut builder = axum::http::Request::builder().uri("/secret");
        if let Some(k) = key {
            builder = builder.header("x-api-key", k);
        }
        app.clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn only_a_configured_key_is_accepted() {
        let app = protected(
            ApiKeys::from_csv("alpha-key,beta-key", false).unwrap(),
            OperatorRole::Admin,
        );
        assert_eq!(status(&app, Some("alpha-key")).await, StatusCode::OK);
        assert_eq!(status(&app, Some("beta-key")).await, StatusCode::OK);
        assert_eq!(
            status(&app, Some("gamma-key")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status(&app, Some("alpha")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(&app, Some("")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(&app, None).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn without_configured_keys_everything_is_rejected() {
        let app = protected(ApiKeys::default(), OperatorRole::Viewer);
        assert_eq!(
            status(&app, Some("anything")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status(&app, Some("")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(&app, None).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_role_below_the_gate_gets_403_and_one_above_passes() {
        let keys = ApiKeys::from_csv(
            "v;role=viewer:k-view,d;role=dispatcher:k-disp,a;role=admin:k-admin",
            false,
        )
        .unwrap();
        let viewer_gate = protected(keys.clone(), OperatorRole::Viewer);
        let dispatcher_gate = protected(keys.clone(), OperatorRole::Dispatcher);
        let admin_gate = protected(keys, OperatorRole::Admin);

        for key in ["k-view", "k-disp", "k-admin"] {
            assert_eq!(status(&viewer_gate, Some(key)).await, StatusCode::OK);
        }
        assert_eq!(
            status(&dispatcher_gate, Some("k-view")).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(&dispatcher_gate, Some("k-disp")).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&dispatcher_gate, Some("k-admin")).await,
            StatusCode::OK
        );
        assert_eq!(
            status(&admin_gate, Some("k-disp")).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(status(&admin_gate, Some("k-admin")).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_expired_key_gets_401_whatever_its_role() {
        let keys = ApiKeys::from_csv(
            "old;expires=2020-01-01:k-old,new;expires=2999-12-31:k-new",
            false,
        )
        .unwrap();
        let app = protected(keys, OperatorRole::Viewer);
        assert_eq!(status(&app, Some("k-old")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(&app, Some("k-new")).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn works_as_a_handler_extractor_too() {
        #[derive(Clone)]
        struct TestState(ApiKeys);
        impl FromRef<TestState> for ApiKeys {
            fn from_ref(state: &TestState) -> ApiKeys {
                state.0.clone()
            }
        }

        let app: Router = Router::new()
            .route(
                "/secret",
                get(|op: Operator| async move { format!("{}|{}", op.name, op.role) }),
            )
            .with_state(TestState(
                ApiKeys::from_csv("k-123,gone;expires=2020-01-01:k-gone", false).unwrap(),
            ));

        let ok = axum::http::Request::builder()
            .uri("/secret")
            .header("x-api-key", "k-123")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(ok).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"operator-1|admin");

        for key in [None, Some("k-gone")] {
            let mut bad = axum::http::Request::builder().uri("/secret");
            if let Some(k) = key {
                bad = bad.header("x-api-key", k);
            }
            assert_eq!(
                app.clone()
                    .oneshot(bad.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
        }
    }

    #[tokio::test]
    async fn the_layer_hands_the_operator_and_request_id_to_the_handler() {
        let keys = ApiKeys::from_csv("alice:key-a,bob;role=viewer:key-b", false).unwrap();
        let app = Router::new()
            .route(
                "/whoami",
                get(|Extension(op): Extension<Operator>| async move {
                    format!(
                        "{}|{}|{}",
                        op.name,
                        op.role,
                        op.request_id.unwrap_or_default()
                    )
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                OperatorGate::new(keys, OperatorRole::Viewer),
                require_operator,
            ));

        let request = axum::http::Request::builder()
            .uri("/whoami")
            .header("x-api-key", "key-b")
            .header("x-request-id", "req-7")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&body[..], b"bob|viewer|req-7");
    }
}
