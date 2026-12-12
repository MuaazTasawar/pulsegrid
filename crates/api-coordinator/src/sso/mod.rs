//! Dashboard sign-in through an OpenID Connect provider (single sign-on).
//!
//! 1. `GET /dashboard/login` starts a sign-in: a random `state`, `nonce`
//!    and PKCE verifier are kept in Redis for ten minutes, and the browser
//!    is sent to the provider.
//! 2. The provider sends the browser back to `/dashboard/auth/callback`
//!    with a code. The `state` is taken out of Redis (so a callback works
//!    once), the code is exchanged, and the ID token is checked.
//! 3. The person's groups are mapped to a role (`OIDC_ROLE_MAP`). With a
//!    role, a session is made: a random cookie value, whose SHA-256 is the
//!    key of the session in Redis. Without one, they are not let in.
//!
//! The operator gate accepts the session cookie wherever it accepts an
//! operator key. A request that changes something and is authenticated by
//! the cookie must also carry `X-PulseGrid-CSRF: 1`: a page on another site
//! cannot add that header without a CORS preflight, which is never allowed.

pub mod config;
pub mod provider;

use std::sync::Arc;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use domain::OperatorRole;
use infra::SsoStore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use config::SsoConfig;
use provider::{random_token, Provider, SsoError};

/// How long a started sign-in may take.
const LOGIN_TTL_SECS: u64 = 600;

/// The header a cookie-authenticated request must carry to change anything.
pub const CSRF_HEADER: &str = "x-pulsegrid-csrf";

/// A signed-in person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// `sso:<name>`: what the audit trail and the dashboard show.
    pub name: String,
    pub role: OperatorRole,
    pub subject: String,
    pub expires_at: DateTime<Utc>,
    pub generation: u64,
}

#[derive(Serialize, Deserialize)]
struct PendingLogin {
    nonce: String,
    verifier: String,
}

fn store_err(e: impl std::fmt::Display) -> SsoError {
    SsoError::Store(e.to_string())
}

/// The sign-in service: the provider, where sessions are kept, and the
/// cookie that carries them.
#[derive(Clone)]
pub struct Sso {
    provider: Arc<Provider>,
    store: SsoStore,
}

impl Sso {
    pub fn new(config: SsoConfig, store: SsoStore) -> Self {
        Self {
            provider: Arc::new(Provider::new(config)),
            store,
        }
    }

    pub fn config(&self) -> &SsoConfig {
        self.provider.config()
    }

    /// The cookie's name: `__Host-` prefixed (so it is only ever set by this
    /// host, over https, for every path) when cookies are secure.
    pub fn cookie_name(&self) -> &'static str {
        if self.config().secure_cookies() {
            "__Host-pg_session"
        } else {
            "pg_session"
        }
    }

    fn cookie_attributes(&self) -> &'static str {
        if self.config().secure_cookies() {
            "Path=/; HttpOnly; Secure; SameSite=Lax"
        } else {
            "Path=/; HttpOnly; SameSite=Lax"
        }
    }

    /// The `Set-Cookie` value for a new session.
    pub fn set_cookie(&self, value: &str) -> String {
        format!(
            "{}={value}; Max-Age={}; {}",
            self.cookie_name(),
            self.config().session_ttl_secs,
            self.cookie_attributes()
        )
    }

    /// The `Set-Cookie` value that removes the session cookie.
    pub fn clear_cookie(&self) -> String {
        format!(
            "{}=; Max-Age=0; {}",
            self.cookie_name(),
            self.cookie_attributes()
        )
    }

    /// The session cookie's value in a `Cookie` header, if there is one.
    pub fn cookie_value<'a>(&self, cookie_header: &'a str) -> Option<&'a str> {
        let name = self.cookie_name();
        cookie_header
            .split(';')
            .filter_map(|c| c.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty() && v.len() <= 128)
    }

    fn key(cookie: &str) -> String {
        hex(&Sha256::digest(cookie.as_bytes()))
    }

    /// Step 1: returns the URL to send the browser to.
    pub async fn start_login(&self) -> Result<String, SsoError> {
        let started = self.provider.start().await?;
        let pending = serde_json::to_string(&PendingLogin {
            nonce: started.nonce,
            verifier: started.verifier,
        })
        .map_err(store_err)?;
        if !self
            .store
            .put_login(&started.state, &pending, LOGIN_TTL_SECS)
            .await
            .map_err(store_err)?
        {
            return Err(SsoError::Store(
                "a sign-in state was generated twice".into(),
            ));
        }
        Ok(started.url)
    }

    /// Steps 2 and 3: returns the new session and its cookie value.
    pub async fn finish_login(
        &self,
        state: &str,
        code: &str,
    ) -> Result<(Session, String), SsoError> {
        let pending = self
            .store
            .take_login(state)
            .await
            .map_err(store_err)?
            .ok_or(SsoError::UnknownState)?;
        let pending: PendingLogin = serde_json::from_str(&pending).map_err(store_err)?;
        let identity = self
            .provider
            .finish(code, &pending.nonce, &pending.verifier)
            .await?;
        let role = self
            .config()
            .role_for(identity.groups.iter().map(String::as_str))
            .ok_or_else(|| SsoError::NoRole(identity.display.clone()))?;
        let session = Session {
            name: identity.display,
            role,
            subject: identity.subject,
            expires_at: Utc::now() + ChronoDuration::seconds(self.config().session_ttl_secs as i64),
            generation: self.store.generation().await.map_err(store_err)?,
        };
        let cookie = random_token(32);
        let value = serde_json::to_string(&session).map_err(store_err)?;
        self.store
            .put_session(&Self::key(&cookie), &value, self.config().session_ttl_secs)
            .await
            .map_err(store_err)?;
        Ok((session, cookie))
    }

    /// The session behind a cookie value, if it is still valid.
    pub async fn session(&self, cookie: &str) -> Result<Option<Session>, SsoError> {
        let Some(value) = self
            .store
            .get_session(&Self::key(cookie))
            .await
            .map_err(store_err)?
        else {
            return Ok(None);
        };
        let Ok(session) = serde_json::from_str::<Session>(&value) else {
            return Ok(None);
        };
        if session.expires_at <= Utc::now() {
            return Ok(None);
        }
        let generation = self.store.generation().await.map_err(store_err)?;
        Ok((session.generation >= generation).then_some(session))
    }

    /// Ends one session.
    pub async fn sign_out(&self, cookie: &str) -> Result<(), SsoError> {
        self.store
            .delete_session(&Self::key(cookie))
            .await
            .map_err(store_err)
    }

    /// Ends every session (an admin action).
    pub async fn sign_out_everyone(&self) -> Result<u64, SsoError> {
        self.store.next_generation().await.map_err(store_err)
    }

    /// The provider's own sign-out page, if it has one.
    pub async fn provider_logout_url(&self) -> Option<String> {
        self.provider.logout_url().await
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sso(redirect: &str) -> Sso {
        let config = SsoConfig {
            issuer: "https://id.example.com".into(),
            client_id: "pulsegrid".into(),
            client_secret: "s".into(),
            redirect_url: redirect.into(),
            scopes: "openid".into(),
            role_claim: "groups".into(),
            role_map: BTreeMap::from([("ops".into(), OperatorRole::Dispatcher)]),
            session_ttl_secs: 3600,
        };
        // A pool that is never used by these tests.
        let pool = infra::redis::build_pool("redis://127.0.0.1:1").unwrap();
        Sso::new(config, SsoStore::new(pool))
    }

    #[test]
    fn secure_cookies_are_host_only_and_https_only() {
        let s = sso("https://api.example.com/dashboard/auth/callback");
        assert_eq!(s.cookie_name(), "__Host-pg_session");
        let set = s.set_cookie("abc");
        assert_eq!(
            set,
            "__Host-pg_session=abc; Max-Age=3600; Path=/; HttpOnly; Secure; SameSite=Lax"
        );
        assert!(s
            .clear_cookie()
            .starts_with("__Host-pg_session=; Max-Age=0;"));

        let dev = sso("http://localhost:8090/dashboard/auth/callback");
        assert_eq!(dev.cookie_name(), "pg_session");
        assert!(!dev.set_cookie("abc").contains("Secure"));
    }

    #[test]
    fn the_session_cookie_is_found_among_others() {
        let s = sso("http://localhost:8090/dashboard/auth/callback");
        assert_eq!(s.cookie_value("a=1; pg_session=xyz; b=2"), Some("xyz"));
        assert_eq!(s.cookie_value("pg_session=xyz"), Some("xyz"));
        assert_eq!(s.cookie_value("pg_sessionx=xyz"), None);
        assert_eq!(s.cookie_value("pg_session="), None);
        assert_eq!(
            s.cookie_value(&format!("pg_session={}", "x".repeat(200))),
            None
        );
        assert_eq!(s.cookie_value(""), None);
    }

    #[test]
    fn session_keys_are_hashes_of_the_cookie() {
        assert_eq!(
            Sso::key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
