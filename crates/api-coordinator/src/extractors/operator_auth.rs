use std::sync::Arc;

use axum::extract::{FromRef, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use domain::{ApiKeys, AppError};

use crate::errors::ApiError;

const API_KEY_HEADER: &str = "x-api-key";
const REQUEST_ID_HEADER: &str = "x-request-id";

/// The operator who made a request: the name tied to the API key they sent
/// (see `OPERATOR_API_KEYS`), plus the request id, so an action can be
/// written to the audit trail and matched to its log lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    pub name: Arc<str>,
    pub request_id: Option<String>,
}

fn identify(headers: &HeaderMap, keys: &ApiKeys) -> Result<Operator, ApiError> {
    let presented = headers
        .get(API_KEY_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // An empty key set (nothing configured) rejects everything, and the
    // answer is identical for "no key", "wrong key" and "not configured".
    let name = keys
        .identify(presented)
        .ok_or(ApiError(AppError::Unauthorized))?;
    // Every log line of this request names the operator. `make_span`
    // declares the field; outside an HTTP span this does nothing.
    tracing::Span::current().record("operator", name);
    Ok(Operator {
        name: Arc::from(name),
        // Set by the request id middleware, which already sanitised it.
        request_id: headers
            .get(REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
    })
}

/// Use as a handler argument. Behind [`require_operator`] it reads the
/// identity the layer already established; on its own it checks the
/// `X-API-Key` header itself. Either way a request without a valid key is
/// refused with 401.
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
        identify(&parts.headers, &ApiKeys::from_ref(state))
    }
}

/// Protects a whole router: `axum::middleware::from_fn_with_state(keys,
/// require_operator)`. Handlers behind it can take an [`Operator`] argument
/// to learn who is calling.
pub async fn require_operator(
    State(keys): State<ApiKeys>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let operator = identify(request.headers(), &keys)?;
    request.extensions_mut().insert(operator);
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::{Extension, Router};
    use tower::ServiceExt;

    fn protected(keys: ApiKeys) -> Router {
        Router::new()
            .route("/secret", get(|| async { "classified" }))
            .layer(axum::middleware::from_fn_with_state(keys, require_operator))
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
        let app = protected(ApiKeys::from_csv("alpha-key,beta-key", false).unwrap());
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
        let app = protected(ApiKeys::default());
        assert_eq!(
            status(&app, Some("anything")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status(&app, Some("")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(&app, None).await, StatusCode::UNAUTHORIZED);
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
                get(|op: Operator| async move { op.name.to_string() }),
            )
            .with_state(TestState(ApiKeys::from_csv("k-123", false).unwrap()));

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
        assert_eq!(&body[..], b"operator-1");

        let bad = axum::http::Request::builder()
            .uri("/secret")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.oneshot(bad).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn the_layer_hands_the_operator_and_request_id_to_the_handler() {
        let keys = ApiKeys::from_csv("alice:key-a,bob:key-b", false).unwrap();
        let app = Router::new()
            .route(
                "/whoami",
                get(|Extension(op): Extension<Operator>| async move {
                    format!("{}|{}", op.name, op.request_id.unwrap_or_default())
                }),
            )
            .layer(axum::middleware::from_fn_with_state(keys, require_operator));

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
        assert_eq!(&body[..], b"bob|req-7");
    }
}
