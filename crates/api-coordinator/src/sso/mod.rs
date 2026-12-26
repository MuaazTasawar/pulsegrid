//! Dashboard sign-in through an OpenID Connect provider (single sign-on).
//!
//! 1. `GET /dashboard/login` starts a sign-in: a random `state`, `nonce`
//!    and PKCE verifier are kept in Redis for ten minutes, and the browser
//!    is sent to the provider. The browser also gets a cookie that ties the
//!    sign-in to it.
//! 2. The provider sends the browser back to `/dashboard/auth/callback`
//!    with a code. The `state` is taken out of Redis (so a callback works
//!    once), the browser must be the one that started, the code is
//!    exchanged, and the ID token is checked. Without the check on the
//!    browser, a person who follows a link with someone else's code would
//!    work in that other person's account without noticing.
//! 3. The person's groups are mapped to a role (`OIDC_ROLE_MAP`), in the
//!    whole deployment or in one organisation. With a role, a session is
//!    made: a random cookie value, whose SHA-256 is the key of the session
//!    in Redis. Without one, they are not let in. Someone with a role in
//!    several organisations is asked which one, and signs in again to it.
//!
//! The operator gate accepts the session cookie wherever it accepts an
//! operator key. A request that changes something and is authenticated by
//! the cookie must also carry `X-PulseGrid-CSRF: 1`: a page on another site
//! cannot add that header without a CORS preflight, which is never allowed.

pub mod config;
pub mod provider;

use std::sync::Arc;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use domain::{OperatorRole, Scope};
use infra::SsoStore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use config::Resolved;
pub use config::{Access, SsoConfig, Wanted};
use provider::{random_token, Provider, SsoError};

/// How long a started sign-in may take.
const LOGIN_TTL_SECS: u64 = 600;
const LOGIN_COOKIE_BYTES: usize = 24;

/// The header a cookie-authenticated request must carry to change anything.
pub const CSRF_HEADER: &str = "x-pulsegrid-csrf";

/// A signed-in person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// `sso:<name>`: what the audit trail and the dashboard show.
    pub name: String,
    pub role: OperatorRole,
    /// The organisation the session is limited to; None for the whole
    /// deployment. Kept beside the other fields, see [`Session::to_stored`].
    #[serde(skip)]
    pub org: Option<String>,
    pub subject: String,
    pub expires_at: DateTime<Utc>,
    pub generation: u64,
    /// The same for the sessions of `org` alone.
    #[serde(skip)]
    pub org_generation: u64,
}

/// A session limited to an organisation, as it is stored. A coordinator of a
/// version that does not know organisations finds none of the fields it
/// needs and refuses the session, where with an extra field it would have
/// let the person into the whole deployment.
#[derive(Serialize, Deserialize)]
struct OrgSession {
    org: String,
    #[serde(default)]
    org_generation: u64,
    session: Session,
}

impl Session {
    /// What the person may see and change.
    pub fn scope(&self) -> Scope {
        match &self.org {
            Some(org) => Scope::org(org),
            None => Scope::everything(),
        }
    }

    fn to_stored(&self) -> Result<String, serde_json::Error> {
        match &self.org {
            Some(org) => serde_json::to_string(&OrgSession {
                org: org.clone(),
                org_generation: self.org_generation,
                session: self.clone(),
            }),
            None => serde_json::to_string(self),
        }
    }

    fn from_stored(stored: &str) -> Option<Self> {
        if let Ok(stored) = serde_json::from_str::<OrgSession>(stored) {
            return Some(Self {
                org: Some(stored.org),
                org_generation: stored.org_generation,
                ..stored.session
            });
        }
        serde_json::from_str(stored).ok()
    }
}

#[derive(Serialize, Deserialize)]
struct PendingLogin {
    nonce: String,
    verifier: String,
    /// `org=` of the login link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    org: Option<String>,
    /// SHA-256 of the login cookie of the browser that started. Absent in a
    /// sign-in started by a coordinator from before the check, which is
    /// refused: starting again takes a second.
    #[serde(default)]
    browser: Option<String>,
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

    /// The name of the cookie that ties a started sign-in to its browser.
    fn login_cookie_name(&self) -> &'static str {
        if self.config().secure_cookies() {
            "__Host-pg_login"
        } else {
            "pg_login"
        }
    }

    /// The session cookie's value in a `Cookie` header, if there is one.
    pub fn cookie_value<'a>(&self, cookie_header: &'a str) -> Option<&'a str> {
        Self::find_cookie(cookie_header, self.cookie_name())
    }

    /// The same for the login cookie.
    pub fn login_cookie_value<'a>(&self, cookie_header: &'a str) -> Option<&'a str> {
        Self::find_cookie(cookie_header, self.login_cookie_name())
    }

    fn find_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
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

    /// Step 1: returns the URL to send the browser to, and the `Set-Cookie`
    /// value that ties the sign-in to it. `org` is what the person asks to
    /// sign in to, already checked with [`Wanted::parse`]. `browser` is the
    /// login cookie it already has: kept, so that sign-ins started in two
    /// tabs can both be finished.
    pub async fn start_login(
        &self,
        org: Option<String>,
        browser: Option<&str>,
    ) -> Result<(String, String), SsoError> {
        let started = self.provider.start().await?;
        let browser = match browser {
            Some(value) if is_login_cookie(value) => value.to_owned(),
            _ => random_token(LOGIN_COOKIE_BYTES),
        };
        let pending = serde_json::to_string(&PendingLogin {
            nonce: started.nonce,
            verifier: started.verifier,
            org,
            browser: Some(Self::key(&browser)),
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
        let cookie = format!(
            "{}={browser}; Max-Age={LOGIN_TTL_SECS}; {}",
            self.login_cookie_name(),
            self.cookie_attributes()
        );
        Ok((started.url, cookie))
    }

    /// Steps 2 and 3: returns the new session and its cookie value.
    /// `browser` is the login cookie that came with the callback.
    pub async fn finish_login(
        &self,
        state: &str,
        code: &str,
        browser: Option<&str>,
    ) -> Result<(Session, String), SsoError> {
        let pending = self
            .store
            .take_login(state)
            .await
            .map_err(store_err)?
            .ok_or(SsoError::UnknownState)?;
        let pending: PendingLogin = serde_json::from_str(&pending).map_err(store_err)?;
        if pending.browser.is_none() || pending.browser != browser.map(Self::key) {
            return Err(SsoError::OtherBrowser);
        }
        let identity = self
            .provider
            .finish(code, &pending.nonce, &pending.verifier)
            .await?;
        let wanted = pending.org.as_deref().and_then(Wanted::parse);
        let groups = identity.groups.iter().map(String::as_str);
        let access = match self.config().access_for(groups, wanted.as_ref()) {
            Resolved::One(access) => access,
            Resolved::Choose(choices) => return Err(SsoError::Choose(choices)),
            Resolved::Nothing => return Err(SsoError::NoRole(identity.display)),
        };
        let org_generation = match &access.org {
            Some(org) => self.generation(Some(org)).await?,
            None => 0,
        };
        let session = Session {
            name: identity.display,
            role: access.role,
            org: access.org,
            org_generation,
            subject: identity.subject,
            expires_at: Utc::now() + ChronoDuration::seconds(self.config().session_ttl_secs as i64),
            generation: self.generation(None).await?,
        };
        let cookie = random_token(32);
        let value = session.to_stored().map_err(store_err)?;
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
        let Some(session) = Session::from_stored(&value) else {
            return Ok(None);
        };
        if session.expires_at <= Utc::now() {
            return Ok(None);
        }
        if session.generation < self.generation(None).await? {
            return Ok(None);
        }
        if let Some(org) = &session.org {
            if session.org_generation < self.generation(Some(org)).await? {
                return Ok(None);
            }
        }
        Ok(Some(session))
    }

    async fn generation(&self, org: Option<&str>) -> Result<u64, SsoError> {
        self.store.generation(org).await.map_err(store_err)
    }

    /// Ends one session.
    pub async fn sign_out(&self, cookie: &str) -> Result<(), SsoError> {
        self.store
            .delete_session(&Self::key(cookie))
            .await
            .map_err(store_err)
    }

    /// Ends every session within `scope` (an admin action): all of them, or
    /// those limited to one organisation.
    pub async fn sign_out_everyone(&self, scope: &Scope) -> Result<u64, SsoError> {
        self.store
            .next_generation(scope.org_name())
            .await
            .map_err(store_err)
    }

    /// The provider's own sign-out page, if it has one.
    pub async fn provider_logout_url(&self) -> Option<String> {
        self.provider.logout_url().await
    }
}

/// Whether a login cookie is one that [`Sso::start_login`] made.
fn is_login_cookie(value: &str) -> bool {
    // Base64 without padding: four characters for each three bytes.
    value.len() == LOGIN_COOKIE_BYTES / 3 * 4
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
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
            role_map: BTreeMap::from([(
                "ops".into(),
                Access {
                    role: OperatorRole::Dispatcher,
                    org: None,
                },
            )]),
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
    fn a_stored_session_keeps_its_organisation() {
        let everywhere = Session {
            name: "sso:ayesha".into(),
            role: OperatorRole::Admin,
            org: None,
            subject: "u-1".into(),
            expires_at: Utc::now(),
            generation: 3,
            org_generation: 0,
        };
        let stored = everywhere.to_stored().unwrap();
        assert_eq!(Session::from_stored(&stored).unwrap(), everywhere);
        assert_eq!(everywhere.scope(), Scope::everything());

        let acme = Session {
            org: Some("acme".into()),
            org_generation: 5,
            ..everywhere
        };
        let stored = acme.to_stored().unwrap();
        assert_eq!(Session::from_stored(&stored).unwrap(), acme);
        assert_eq!(acme.scope(), Scope::org("acme"));
        // As a coordinator from before organisations reads it: not at all,
        // rather than as an admin of the whole deployment.
        assert!(serde_json::from_str::<Session>(&stored).is_err());
        assert_eq!(Session::from_stored("{}"), None);
    }

    #[test]
    fn the_login_cookie_is_its_own_and_only_ours_is_kept() {
        let s = sso("https://api.example.com/dashboard/auth/callback");
        let header = "__Host-pg_session=abc; __Host-pg_login=xyz";
        assert_eq!(s.login_cookie_value(header), Some("xyz"));
        assert_eq!(s.cookie_value(header), Some("abc"));
        assert_eq!(s.login_cookie_value("pg_login=xyz"), None);

        assert!(is_login_cookie(&random_token(LOGIN_COOKIE_BYTES)));
        for bad in ["", "xyz", &"a".repeat(33), &format!("{};", "a".repeat(31))] {
            assert!(!is_login_cookie(bad), "{bad}");
        }
    }

    #[test]
    fn session_keys_are_hashes_of_the_cookie() {
        assert_eq!(
            Sso::key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
