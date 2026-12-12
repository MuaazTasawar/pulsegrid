//! `OIDC_*` settings: dashboard sign-in through an OpenID Connect provider.

use std::collections::BTreeMap;

use domain::{AppError, OperatorRole};

/// Sign-in settings. Present only when `OIDC_ISSUER_URL` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsoConfig {
    /// The provider's issuer, exactly as its discovery document and its ID
    /// tokens name it (no trailing slash).
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// This coordinator's callback, registered at the provider:
    /// `https://<host>/dashboard/auth/callback`.
    pub redirect_url: String,
    pub scopes: String,
    /// The ID token claim holding the person's groups (or roles).
    pub role_claim: String,
    /// Group -> role. A person with several mapped groups gets the highest
    /// role; one with none is not let in.
    pub role_map: BTreeMap<String, OperatorRole>,
    /// How long a dashboard session lasts.
    pub session_ttl_secs: u64,
}

impl SsoConfig {
    /// Cookies are `Secure` (and use the `__Host-` prefix) whenever the
    /// callback is served over https.
    pub fn secure_cookies(&self) -> bool {
        self.redirect_url.starts_with("https://")
    }

    /// The highest role the given groups map to, if any.
    pub fn role_for<'a>(&self, groups: impl IntoIterator<Item = &'a str>) -> Option<OperatorRole> {
        groups
            .into_iter()
            .filter_map(|g| self.role_map.get(g).copied())
            .max()
    }
}

fn cfg_err(msg: impl Into<String>) -> AppError {
    AppError::Config(msg.into())
}

/// `group=role,group=role`. Group names may contain anything but `,` and
/// `=`, and surrounding spaces are ignored.
pub fn parse_role_map(raw: &str) -> Result<BTreeMap<String, OperatorRole>, AppError> {
    let mut map = BTreeMap::new();
    for item in raw.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        let (group, role) = item.split_once('=').ok_or_else(|| {
            cfg_err(format!(
                "OIDC_ROLE_MAP: '{item}' is not group=role (role: viewer, dispatcher or admin)"
            ))
        })?;
        let group = group.trim();
        let role = OperatorRole::parse(role.trim()).ok_or_else(|| {
            cfg_err(format!(
                "OIDC_ROLE_MAP: '{}' is not a role (viewer, dispatcher or admin)",
                role.trim()
            ))
        })?;
        if group.is_empty() {
            return Err(cfg_err("OIDC_ROLE_MAP: a group name is empty"));
        }
        if map.insert(group.to_string(), role).is_some() {
            return Err(cfg_err(format!("OIDC_ROLE_MAP: '{group}' is listed twice")));
        }
    }
    if map.is_empty() {
        return Err(cfg_err(
            "OIDC_ROLE_MAP must map at least one group to a role, e.g. pulsegrid-admins=admin",
        ));
    }
    Ok(map)
}

fn is_http_url(url: &str, production: bool) -> bool {
    url.starts_with("https://") || (!production && url.starts_with("http://"))
}

/// Reads the `OIDC_*` settings. `None` when `OIDC_ISSUER_URL` is not set
/// (sign-in is off and only operator keys work).
pub fn from_lookup(
    get: &dyn Fn(&str) -> Option<String>,
    production: bool,
) -> Result<Option<SsoConfig>, AppError> {
    let value = |name: &str| {
        get(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let Some(issuer) = value("OIDC_ISSUER_URL") else {
        for name in [
            "OIDC_CLIENT_ID",
            "OIDC_CLIENT_SECRET",
            "OIDC_REDIRECT_URL",
            "OIDC_ROLE_MAP",
        ] {
            if value(name).is_some() {
                return Err(cfg_err(format!(
                    "{name} is set but OIDC_ISSUER_URL is not; set it to turn sign-in on"
                )));
            }
        }
        return Ok(None);
    };
    let issuer = issuer.trim_end_matches('/').to_string();
    let scheme = if production {
        "https://"
    } else {
        "https:// or http://"
    };
    if !is_http_url(&issuer, production) {
        return Err(cfg_err(format!("OIDC_ISSUER_URL must start with {scheme}")));
    }
    let required = |name: &str| {
        value(name)
            .ok_or_else(|| cfg_err(format!("{name} is required when OIDC_ISSUER_URL is set")))
    };
    let redirect_url = required("OIDC_REDIRECT_URL")?;
    if !is_http_url(&redirect_url, production)
        || !redirect_url.ends_with("/dashboard/auth/callback")
    {
        return Err(cfg_err(format!(
            "OIDC_REDIRECT_URL must start with {scheme} and end with /dashboard/auth/callback"
        )));
    }
    let scopes = value("OIDC_SCOPES").unwrap_or_else(|| "openid profile email".to_string());
    if !scopes.split_whitespace().any(|s| s == "openid") {
        return Err(cfg_err("OIDC_SCOPES must include openid"));
    }
    let session_ttl_secs = match value("OIDC_SESSION_TTL_SECS") {
        None => 8 * 3600,
        Some(raw) => raw
            .parse::<u64>()
            .ok()
            .filter(|s| (300..=7 * 24 * 3600).contains(s))
            .ok_or_else(|| {
                cfg_err("OIDC_SESSION_TTL_SECS must be between 300 (5 minutes) and 604800 (7 days)")
            })?,
    };
    Ok(Some(SsoConfig {
        issuer,
        client_id: required("OIDC_CLIENT_ID")?,
        client_secret: required("OIDC_CLIENT_SECRET")?,
        redirect_url,
        scopes,
        role_claim: value("OIDC_ROLE_CLAIM").unwrap_or_else(|| "groups".to_string()),
        role_map: parse_role_map(&required("OIDC_ROLE_MAP")?)?,
        session_ttl_secs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("OIDC_ISSUER_URL", "https://id.example.com/realms/pg/"),
            ("OIDC_CLIENT_ID", "pulsegrid"),
            ("OIDC_CLIENT_SECRET", "s3cret"),
            (
                "OIDC_REDIRECT_URL",
                "https://api.example.com/dashboard/auth/callback",
            ),
            (
                "OIDC_ROLE_MAP",
                "pg-viewers=viewer, pg-ops = dispatcher,pg-admins=admin",
            ),
        ])
    }

    fn load(v: &HashMap<&str, &str>, production: bool) -> Result<Option<SsoConfig>, AppError> {
        from_lookup(&|k| v.get(k).map(|s| s.to_string()), production)
    }

    #[test]
    fn off_unless_an_issuer_is_set() {
        assert_eq!(load(&HashMap::new(), true).unwrap(), None);
        let stray = HashMap::from([("OIDC_CLIENT_ID", "x")]);
        assert!(load(&stray, false)
            .unwrap_err()
            .to_string()
            .contains("OIDC_ISSUER_URL"));
    }

    #[test]
    fn settings_are_read_with_defaults() {
        let c = load(&base(), true).unwrap().unwrap();
        assert_eq!(c.issuer, "https://id.example.com/realms/pg");
        assert_eq!(c.scopes, "openid profile email");
        assert_eq!(c.role_claim, "groups");
        assert_eq!(c.session_ttl_secs, 8 * 3600);
        assert!(c.secure_cookies());
        assert_eq!(c.role_map["pg-ops"], OperatorRole::Dispatcher);
        assert_eq!(
            c.role_for(["other", "pg-viewers", "pg-ops"]),
            Some(OperatorRole::Dispatcher)
        );
        assert_eq!(
            c.role_for(["pg-admins", "pg-viewers"]),
            Some(OperatorRole::Admin)
        );
        assert_eq!(c.role_for(["other"]), None);
        assert_eq!(c.role_for([]), None);
    }

    #[test]
    fn production_needs_https() {
        let mut v = base();
        v.insert("OIDC_ISSUER_URL", "http://keycloak:8080/realms/pg");
        assert!(load(&v, true).is_err());
        v.insert(
            "OIDC_REDIRECT_URL",
            "http://localhost:8090/dashboard/auth/callback",
        );
        let dev = load(&v, false).unwrap().unwrap();
        assert!(!dev.secure_cookies());
        assert!(load(&v, true).is_err());
    }

    #[test]
    fn bad_values_are_refused() {
        for (key, value) in [
            ("OIDC_ISSUER_URL", "id.example.com"),
            ("OIDC_REDIRECT_URL", "https://api.example.com/callback"),
            ("OIDC_SCOPES", "profile email"),
            ("OIDC_SESSION_TTL_SECS", "60"),
            ("OIDC_SESSION_TTL_SECS", "999999999"),
            ("OIDC_ROLE_MAP", "pg-ops"),
            ("OIDC_ROLE_MAP", "pg-ops=root"),
            ("OIDC_ROLE_MAP", "=admin"),
            ("OIDC_ROLE_MAP", "a=viewer,a=admin"),
            ("OIDC_ROLE_MAP", " , "),
        ] {
            let mut v = base();
            v.insert(key, value);
            assert!(load(&v, false).is_err(), "{key}={value} should be refused");
        }
        for name in [
            "OIDC_CLIENT_ID",
            "OIDC_CLIENT_SECRET",
            "OIDC_REDIRECT_URL",
            "OIDC_ROLE_MAP",
        ] {
            let mut v = base();
            v.remove(name);
            assert!(load(&v, false).unwrap_err().to_string().contains(name));
        }
    }
}
