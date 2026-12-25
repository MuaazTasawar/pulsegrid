//! A small OpenID Connect provider for the sign-in tests: discovery, a key
//! set, an authorization endpoint that signs the person in at once, and a
//! token endpoint that checks the client, the code and the PKCE verifier.
//!
//! Its signing keys are made fresh in each test process, so no private key
//! is ever kept in the repository.
//!
//! [`Tamper`] makes it hand out ID tokens that are wrong in one way each,
//! so the tests can check that the coordinator refuses every one of them.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

pub const CLIENT_ID: &str = "pulsegrid-dashboard";
pub const CLIENT_SECRET: &str = "test-client-secret-not-for-use";
const KID: &str = "test-key-1";

/// The provider's P-256 signing key, published in its key set, and an
/// attacker's key that is not.
struct Keys {
    provider: Vec<u8>,
    attacker: Vec<u8>,
    x: String,
    y: String,
}

fn keys() -> &'static Keys {
    static KEYS: OnceLock<Keys> = OnceLock::new();
    KEYS.get_or_init(|| {
        use p256::pkcs8::EncodePrivateKey;
        let make = || p256::ecdsa::SigningKey::random(&mut rand::rngs::OsRng);
        let der = |k: &p256::ecdsa::SigningKey| k.to_pkcs8_der().unwrap().as_bytes().to_vec();
        let (provider, attacker) = (make(), make());
        let point = provider.verifying_key().to_encoded_point(false);
        Keys {
            provider: der(&provider),
            attacker: der(&attacker),
            x: b64(point.x().unwrap()),
            y: b64(point.y().unwrap()),
        }
    })
}

/// One way to get the ID token wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tamper {
    None,
    /// Not the nonce the coordinator sent.
    WrongNonce,
    /// Issued to another client.
    WrongAudience,
    /// From another issuer.
    WrongIssuer,
    /// Expired an hour ago.
    Expired,
    /// Signed with a key that is not in the provider's key set, under the
    /// provider's key id.
    ForeignKey,
    /// `alg: none`, no signature.
    Unsigned,
    /// HMAC-signed with the client secret.
    Hmac,
}

#[derive(Debug, Clone)]
struct Pending {
    nonce: String,
    challenge: String,
    redirect_uri: String,
}

struct Inner {
    issuer: String,
    /// Who the next sign-in is: extra claims for the ID token.
    person: Value,
    tamper: Tamper,
    codes: HashMap<String, Pending>,
    token_requests: usize,
}

/// The running provider.
#[derive(Clone)]
pub struct MockProvider {
    inner: Arc<Mutex<Inner>>,
    pub issuer: String,
    task: Arc<JoinHandle<()>>,
}

impl MockProvider {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let issuer = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let inner = Arc::new(Mutex::new(Inner {
            issuer: issuer.clone(),
            person: json!({}),
            tamper: Tamper::None,
            codes: HashMap::new(),
            token_requests: 0,
        }));
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(discovery))
            .route("/jwks", get(jwks))
            .route("/authorize", get(authorize))
            .route("/token", post(token))
            .with_state(inner.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        Self {
            inner,
            issuer,
            task: Arc::new(task),
        }
    }

    /// The next sign-in is this person: `sub`, a name and their groups.
    pub fn sign_in_as(&self, sub: &str, username: &str, groups: &[&str]) {
        self.inner.lock().unwrap().person = json!({
            "sub": sub,
            "preferred_username": username,
            "groups": groups,
        });
    }

    pub fn tamper(&self, tamper: Tamper) {
        self.inner.lock().unwrap().tamper = tamper;
    }

    pub fn token_requests(&self) -> usize {
        self.inner.lock().unwrap().token_requests
    }

    /// The coordinator's `OIDC_*` settings for this provider, mapping
    /// `pg-viewers`, `pg-ops` and `pg-admins` to the three roles.
    pub fn settings(&self) -> Vec<(&'static str, String)> {
        vec![
            ("OIDC_ISSUER_URL", self.issuer.clone()),
            ("OIDC_CLIENT_ID", CLIENT_ID.to_owned()),
            ("OIDC_CLIENT_SECRET", CLIENT_SECRET.to_owned()),
            (
                "OIDC_REDIRECT_URL",
                "{coordinator}/dashboard/auth/callback".to_owned(),
            ),
            (
                "OIDC_ROLE_MAP",
                "pg-viewers=viewer,pg-ops=dispatcher,pg-admins=admin".to_owned(),
            ),
        ]
    }
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        if Arc::strong_count(&self.task) == 1 {
            self.task.abort();
        }
    }
}

type Shared = State<Arc<Mutex<Inner>>>;

async fn discovery(State(inner): Shared) -> Json<Value> {
    let issuer = inner.lock().unwrap().issuer.clone();
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/jwks"),
        "end_session_endpoint": format!("{issuer}/logout"),
        "response_types_supported": ["code"],
        "id_token_signing_alg_values_supported": ["ES256"],
    }))
}

async fn jwks() -> Json<Value> {
    Json(json!({ "keys": [{
        "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256",
        "kid": KID, "x": keys().x, "y": keys().y,
    }]}))
}

#[derive(Deserialize)]
struct AuthorizeQuery {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    state: String,
    nonce: String,
    code_challenge: String,
    code_challenge_method: String,
    scope: String,
}

/// Signs the person in at once and sends them back with a code.
async fn authorize(State(inner): Shared, Query(q): Query<AuthorizeQuery>) -> Response {
    if q.response_type != "code"
        || q.client_id != CLIENT_ID
        || q.code_challenge_method != "S256"
        || !q.scope.split(' ').any(|s| s == "openid")
    {
        return (StatusCode::BAD_REQUEST, "bad authorization request").into_response();
    }
    let code = format!("code-{}", uuid::Uuid::new_v4());
    inner.lock().unwrap().codes.insert(
        code.clone(),
        Pending {
            nonce: q.nonce,
            challenge: q.code_challenge,
            redirect_uri: q.redirect_uri.clone(),
        },
    );
    let mut back = reqwest::Url::parse(&q.redirect_uri).expect("redirect uri");
    back.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &q.state);
    Redirect::to(back.as_str()).into_response()
}

#[derive(Deserialize)]
struct TokenForm {
    grant_type: String,
    code: String,
    redirect_uri: String,
    code_verifier: String,
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

async fn token(State(inner): Shared, headers: HeaderMap, Form(form): Form<TokenForm>) -> Response {
    let refuse =
        |error: &str| (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response();
    let mut inner = inner.lock().unwrap();
    inner.token_requests += 1;

    let expected = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{CLIENT_ID}:{CLIENT_SECRET}"))
    );
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(expected.as_str()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_client" })),
        )
            .into_response();
    }
    if form.grant_type != "authorization_code" {
        return refuse("unsupported_grant_type");
    }
    // A code works once.
    let Some(pending) = inner.codes.remove(&form.code) else {
        return refuse("invalid_grant");
    };
    if pending.redirect_uri != form.redirect_uri
        || b64(&Sha256::digest(form.code_verifier.as_bytes())) != pending.challenge
    {
        return refuse("invalid_grant");
    }

    let now = chrono::Utc::now().timestamp();
    let tamper = inner.tamper;
    let mut claims = json!({
        "iss": if tamper == Tamper::WrongIssuer { "http://elsewhere.invalid".to_owned() } else { inner.issuer.clone() },
        "aud": if tamper == Tamper::WrongAudience { "another-client" } else { CLIENT_ID },
        "iat": now,
        "exp": if tamper == Tamper::Expired { now - 3600 } else { now + 300 },
        "nonce": if tamper == Tamper::WrongNonce { "not-the-nonce".to_owned() } else { pending.nonce },
    });
    if let (Value::Object(c), Value::Object(p)) = (&mut claims, &inner.person) {
        c.extend(p.clone());
    }

    let id_token = match tamper {
        Tamper::Unsigned => format!(
            "{}.{}.",
            b64(br#"{"alg":"none","typ":"JWT"}"#),
            b64(claims.to_string().as_bytes())
        ),
        Tamper::Hmac => {
            let mut header = Header::new(Algorithm::HS256);
            header.kid = Some(KID.into());
            jsonwebtoken::encode(
                &header,
                &claims,
                &EncodingKey::from_secret(CLIENT_SECRET.as_bytes()),
            )
            .unwrap()
        }
        _ => {
            let der = if tamper == Tamper::ForeignKey {
                &keys().attacker
            } else {
                &keys().provider
            };
            let mut header = Header::new(Algorithm::ES256);
            header.kid = Some(KID.into());
            jsonwebtoken::encode(&header, &claims, &EncodingKey::from_ec_der(der)).unwrap()
        }
    };
    Json(json!({
        "access_token": "opaque",
        "token_type": "Bearer",
        "expires_in": 300,
        "id_token": id_token,
    }))
    .into_response()
}

/// A browser: keeps cookies, follows no redirects by itself, so each step
/// of the sign-in can be checked.
pub fn browser() -> reqwest::Client {
    reqwest::Client::builder()
        .cookie_store(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// Where a redirect response points.
pub fn location(response: &reqwest::Response) -> String {
    response
        .headers()
        .get("location")
        .unwrap_or_else(|| panic!("no Location in a {} response", response.status()))
        .to_str()
        .unwrap()
        .to_owned()
}

/// The full sign-in in a browser: the coordinator's login page, the
/// provider, and back to the coordinator's callback. Returns the callback's
/// response.
pub async fn sign_in(browser: &reqwest::Client, coordinator: &str) -> reqwest::Response {
    sign_in_with(browser, coordinator, "/dashboard/login").await
}

/// The same from another link to the login page (one with `?org=`).
pub async fn sign_in_with(
    browser: &reqwest::Client,
    coordinator: &str,
    link: &str,
) -> reqwest::Response {
    let start = browser
        .get(format!("{coordinator}{link}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        start.status(),
        303,
        "the login page sends the browser to the provider"
    );
    let at_provider = browser.get(location(&start)).send().await.unwrap();
    assert!(
        at_provider.status().is_redirection(),
        "the provider sends the browser back"
    );
    browser.get(location(&at_provider)).send().await.unwrap()
}
