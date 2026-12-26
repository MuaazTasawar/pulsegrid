//! Talking to the OpenID Connect provider: discovery, the authorization
//! request (with PKCE and a nonce), the code exchange, and the checks on the
//! ID token.
//!
//! The provider's metadata and keys are fetched on first use and kept; the
//! keys are fetched again when a token names a key id that is not known
//! (the provider rotated its keys), at most once a minute.

use std::time::{Duration, Instant};

use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use rand::RngCore;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use super::config::{Access, SsoConfig};

/// Why a sign-in did not work. The text is for logs; people see a short,
/// general message.
#[derive(Debug, thiserror::Error)]
pub enum SsoError {
    #[error("the identity provider could not be reached: {0}")]
    Provider(String),
    #[error("the identity provider refused the sign-in: {0}")]
    Refused(String),
    #[error("the ID token is not valid: {0}")]
    InvalidToken(String),
    #[error("the sign-in request is unknown or expired")]
    UnknownState,
    #[error("the sign-in was started in another browser")]
    OtherBrowser,
    #[error("{0} has no PulseGrid role")]
    NoRole(String),
    #[error("the person has a role in several organisations and has to choose")]
    Choose(Vec<Access>),
    #[error("{0}")]
    Store(String),
}

/// The parts of the discovery document that are used.
#[derive(Debug, Clone, Deserialize)]
pub struct Metadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
}

struct Keys {
    set: JwkSet,
    fetched: Instant,
}

/// The provider, as this coordinator knows it.
pub struct Provider {
    config: SsoConfig,
    http: reqwest::Client,
    metadata: RwLock<Option<Metadata>>,
    keys: RwLock<Option<Keys>>,
}

/// What the provider says about the person, after every check passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The provider's id for the person (`sub`).
    pub subject: String,
    /// What the audit trail and the dashboard show: `sso:<name>`, from
    /// `preferred_username`, else `email`, else `sub`; at most 64 characters.
    pub display: String,
    pub groups: Vec<String>,
}

/// A started sign-in: the URL to send the browser to, and what must be
/// kept until the provider sends it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub url: String,
    pub state: String,
    pub nonce: String,
    pub verifier: String,
}

/// A random URL-safe string from `bytes` random bytes.
pub fn random_token(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// PKCE (RFC 7636): the S256 challenge for a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Signature algorithms accepted for ID tokens. Never `none`, and never an
/// HMAC algorithm, which would let anyone who knows the client secret mint
/// tokens.
const ALLOWED: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// How often the provider's keys may be fetched again for an unknown key id.
const KEY_REFETCH_INTERVAL: Duration = Duration::from_secs(60);

impl Provider {
    pub fn new(config: SsoConfig) -> Self {
        Self {
            config,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("an HTTP client"),
            metadata: RwLock::new(None),
            keys: RwLock::new(None),
        }
    }

    pub fn config(&self) -> &SsoConfig {
        &self.config
    }

    async fn get_json(&self, url: &str) -> Result<Value, SsoError> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| SsoError::Provider(format!("{url}: {e}")))?;
        if !response.status().is_success() {
            return Err(SsoError::Provider(format!(
                "{url}: HTTP {}",
                response.status()
            )));
        }
        response
            .json()
            .await
            .map_err(|e| SsoError::Provider(format!("{url}: {e}")))
    }

    /// The discovery document, fetched once.
    pub async fn metadata(&self) -> Result<Metadata, SsoError> {
        if let Some(m) = self.metadata.read().await.as_ref() {
            return Ok(m.clone());
        }
        let url = format!("{}/.well-known/openid-configuration", self.config.issuer);
        let value = self.get_json(&url).await?;
        let metadata: Metadata = serde_json::from_value(value)
            .map_err(|e| SsoError::Provider(format!("discovery document: {e}")))?;
        // OpenID Connect Discovery 1.0, section 4.3: the issuer in the
        // document must be the one that was asked for.
        if metadata.issuer.trim_end_matches('/') != self.config.issuer {
            return Err(SsoError::Provider(format!(
                "the discovery document names issuer {}, not {}",
                metadata.issuer, self.config.issuer
            )));
        }
        *self.metadata.write().await = Some(metadata.clone());
        Ok(metadata)
    }

    async fn fetch_keys(&self, metadata: &Metadata) -> Result<(), SsoError> {
        let value = self.get_json(&metadata.jwks_uri).await?;
        let set: JwkSet = serde_json::from_value(value)
            .map_err(|e| SsoError::Provider(format!("key set: {e}")))?;
        *self.keys.write().await = Some(Keys {
            set,
            fetched: Instant::now(),
        });
        Ok(())
    }

    /// The decoding key for `kid`, fetching the key set when it is not
    /// known yet (or is new since the last fetch).
    async fn key_for(
        &self,
        metadata: &Metadata,
        kid: Option<&str>,
    ) -> Result<DecodingKey, SsoError> {
        for attempt in 0..2 {
            {
                let keys = self.keys.read().await;
                if let Some(keys) = keys.as_ref() {
                    let jwk = match kid {
                        Some(kid) => keys.set.find(kid),
                        // Without a key id, only a set of one key is unambiguous.
                        None if keys.set.keys.len() == 1 => keys.set.keys.first(),
                        None => None,
                    };
                    if let Some(jwk) = jwk {
                        return DecodingKey::from_jwk(jwk)
                            .map_err(|e| SsoError::InvalidToken(format!("unusable key: {e}")));
                    }
                    let recent = keys.fetched.elapsed() < KEY_REFETCH_INTERVAL;
                    if attempt > 0 || recent {
                        break;
                    }
                }
            }
            self.fetch_keys(metadata).await?;
        }
        Err(SsoError::InvalidToken(format!(
            "no key {} in the provider's key set",
            kid.unwrap_or("(no key id)")
        )))
    }

    /// Starts a sign-in: a fresh state, nonce and PKCE verifier, and the
    /// provider URL to send the browser to.
    pub async fn start(&self) -> Result<Started, SsoError> {
        let metadata = self.metadata().await?;
        let state = random_token(24);
        let nonce = random_token(24);
        let verifier = random_token(48);
        let mut url = reqwest::Url::parse(&metadata.authorization_endpoint)
            .map_err(|e| SsoError::Provider(format!("authorization endpoint: {e}")))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.config.client_id)
            .append_pair("redirect_uri", &self.config.redirect_url)
            .append_pair("scope", &self.config.scopes)
            .append_pair("state", &state)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge", &pkce_challenge(&verifier))
            .append_pair("code_challenge_method", "S256");
        Ok(Started {
            url: url.into(),
            state,
            nonce,
            verifier,
        })
    }

    /// Exchanges the code for tokens and checks the ID token: signature with
    /// the provider's key, issuer, audience, authorized party, expiry and
    /// nonce.
    pub async fn finish(
        &self,
        code: &str,
        nonce: &str,
        verifier: &str,
    ) -> Result<Identity, SsoError> {
        let metadata = self.metadata().await?;
        let response = self
            .http
            .post(&metadata.token_endpoint)
            .basic_auth(&self.config.client_id, Some(&self.config.client_secret))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", self.config.redirect_url.as_str()),
                ("code_verifier", verifier),
            ])
            .send()
            .await
            .map_err(|e| SsoError::Provider(format!("token endpoint: {e}")))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(SsoError::Refused(format!(
                "token endpoint answered {status}: {}",
                body["error"].as_str().unwrap_or("no error code")
            )));
        }
        let id_token = body["id_token"]
            .as_str()
            .ok_or_else(|| SsoError::Refused("the token response has no id_token".into()))?;
        self.check_id_token(&metadata, id_token, nonce).await
    }

    async fn check_id_token(
        &self,
        metadata: &Metadata,
        token: &str,
        nonce: &str,
    ) -> Result<Identity, SsoError> {
        let header = jsonwebtoken::decode_header(token)
            .map_err(|e| SsoError::InvalidToken(format!("header: {e}")))?;
        if !ALLOWED.contains(&header.alg) {
            return Err(SsoError::InvalidToken(format!(
                "signature algorithm {:?} is not accepted",
                header.alg
            )));
        }
        let key = self.key_for(metadata, header.kid.as_deref()).await?;
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[metadata.issuer.as_str()]);
        validation.set_audience(&[self.config.client_id.as_str()]);
        validation.set_required_spec_claims(&["exp", "iat", "iss", "aud", "sub"]);
        validation.leeway = 60;
        let claims: Value = jsonwebtoken::decode::<Value>(token, &key, &validation)
            .map_err(|e| SsoError::InvalidToken(e.to_string()))?
            .claims;
        identity_from_claims(&claims, &self.config, nonce)
    }

    /// Where to send the browser to end the provider's own session too, if
    /// the provider offers it.
    pub async fn logout_url(&self) -> Option<String> {
        let metadata = self.metadata().await.ok()?;
        let endpoint = metadata.end_session_endpoint?;
        let mut url = reqwest::Url::parse(&endpoint).ok()?;
        let back = self
            .config
            .redirect_url
            .trim_end_matches("/auth/callback")
            .to_string();
        url.query_pairs_mut()
            .append_pair("client_id", &self.config.client_id)
            .append_pair("post_logout_redirect_uri", &back);
        Some(url.into())
    }
}

/// The checks on the claims that the JWT library does not make, and the
/// person's identity. The signature, issuer, audience and times are checked
/// before this.
pub fn identity_from_claims(
    claims: &Value,
    config: &SsoConfig,
    nonce: &str,
) -> Result<Identity, SsoError> {
    if claims["nonce"].as_str() != Some(nonce) {
        return Err(SsoError::InvalidToken("the nonce does not match".into()));
    }
    // OpenID Connect Core 1.0, 3.1.3.7: with several audiences, the token
    // must have been issued to this client.
    if claims["aud"].is_array() {
        if let Some(azp) = claims["azp"].as_str() {
            if azp != config.client_id {
                return Err(SsoError::InvalidToken(format!("issued to {azp}")));
            }
        } else if claims["aud"].as_array().is_some_and(|a| a.len() > 1) {
            return Err(SsoError::InvalidToken(
                "several audiences and no azp".into(),
            ));
        }
    }
    let subject = claims["sub"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| SsoError::InvalidToken("no sub".into()))?
        .to_string();
    let name = ["preferred_username", "email"]
        .iter()
        .find_map(|c| claims[*c].as_str().filter(|s| !s.trim().is_empty()))
        .unwrap_or(&subject);
    let display: String = format!("sso:{}", name.trim())
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let groups = match &claims[config.role_claim.as_str()] {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|g| g.trim_start_matches('/').to_string())
            .collect(),
        Value::String(one) => one
            .split([' ', ','])
            .filter(|g| !g.is_empty())
            .map(|g| g.trim_start_matches('/').to_string())
            .collect(),
        _ => Vec::new(),
    };
    Ok(Identity {
        subject,
        display,
        groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sso::config::Resolved;
    use domain::OperatorRole;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn ops() -> Access {
        Access {
            role: OperatorRole::Dispatcher,
            org: None,
        }
    }

    fn config() -> SsoConfig {
        SsoConfig {
            issuer: "https://id.example.com".into(),
            client_id: "pulsegrid".into(),
            client_secret: "s".into(),
            redirect_url: "https://api.example.com/dashboard/auth/callback".into(),
            scopes: "openid".into(),
            role_claim: "groups".into(),
            role_map: BTreeMap::from([("ops".into(), ops())]),
            session_ttl_secs: 3600,
        }
    }

    #[test]
    fn the_pkce_challenge_matches_rfc_7636() {
        // RFC 7636, appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_are_long_and_different() {
        let a = random_token(24);
        assert_eq!(a.len(), 32);
        assert_ne!(a, random_token(24));
        assert!(a
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[test]
    fn claims_give_a_name_and_groups() {
        let c = config();
        let claims = json!({"sub": "u-1", "nonce": "n", "aud": "pulsegrid",
            "preferred_username": "ayesha", "email": "a@example.com", "groups": ["/ops", "other"]});
        let id = identity_from_claims(&claims, &c, "n").unwrap();
        assert_eq!(id.display, "sso:ayesha");
        assert_eq!(id.groups, ["ops", "other"]);
        assert_eq!(
            c.access_for(id.groups.iter().map(String::as_str), None),
            Resolved::One(ops())
        );

        let email_only =
            json!({"sub": "u-2", "nonce": "n", "email": "b@example.com", "groups": "ops other"});
        let id = identity_from_claims(&email_only, &c, "n").unwrap();
        assert_eq!(id.display, "sso:b@example.com");
        assert_eq!(id.groups, ["ops", "other"]);

        let bare = json!({"sub": "u-3", "nonce": "n"});
        let id = identity_from_claims(&bare, &c, "n").unwrap();
        assert_eq!(id.display, "sso:u-3");
        assert!(id.groups.is_empty());

        let long = json!({"sub": "x", "nonce": "n", "preferred_username": "z".repeat(200)});
        assert_eq!(
            identity_from_claims(&long, &c, "n")
                .unwrap()
                .display
                .chars()
                .count(),
            64
        );
    }

    #[test]
    fn a_wrong_nonce_or_party_is_refused() {
        let c = config();
        let ok = json!({"sub": "u", "nonce": "n"});
        assert!(identity_from_claims(&ok, &c, "other").is_err());
        assert!(identity_from_claims(&json!({"sub": "u"}), &c, "n").is_err());
        assert!(identity_from_claims(&json!({"nonce": "n"}), &c, "n").is_err());
        let foreign = json!({"sub": "u", "nonce": "n", "aud": ["pulsegrid", "x"], "azp": "x"});
        assert!(identity_from_claims(&foreign, &c, "n").is_err());
        let ambiguous = json!({"sub": "u", "nonce": "n", "aud": ["pulsegrid", "x"]});
        assert!(identity_from_claims(&ambiguous, &c, "n").is_err());
        let mine = json!({"sub": "u", "nonce": "n", "aud": ["pulsegrid", "x"], "azp": "pulsegrid"});
        assert!(identity_from_claims(&mine, &c, "n").is_ok());
    }
}
