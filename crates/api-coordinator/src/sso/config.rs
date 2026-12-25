//! `OIDC_*` settings: dashboard sign-in through an OpenID Connect provider.

use std::collections::BTreeMap;

use domain::org::{is_valid_org, MAX_ORG_LEN};
use domain::{AppError, OperatorRole};

/// What a group lets a person do, and where: in one organisation, or in the
/// whole deployment (`org` is None).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    pub role: OperatorRole,
    pub org: Option<String>,
}

/// Which access a person asks for when they start a sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wanted {
    WholeDeployment,
    Org(String),
}

/// `org=` of the login link that stands for the whole deployment. Not a
/// valid organisation name.
pub const WHOLE_DEPLOYMENT: &str = "*";

impl Wanted {
    /// Reads `org=` of a login link.
    pub fn parse(raw: &str) -> Option<Self> {
        if raw == WHOLE_DEPLOYMENT {
            Some(Self::WholeDeployment)
        } else {
            is_valid_org(raw).then(|| Self::Org(raw.to_owned()))
        }
    }
}

/// What a person's groups amount to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// No mapped group, or none for what they asked for.
    Nothing,
    One(Access),
    /// They have to say which: a session is for one organisation, or for
    /// the whole deployment.
    Choose(Vec<Access>),
}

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
    /// Group -> role, and the organisation it is for. A person with several
    /// mapped groups gets the highest role; one with none is not let in.
    pub role_map: BTreeMap<String, Access>,
    /// How long a dashboard session lasts.
    pub session_ttl_secs: u64,
}

impl SsoConfig {
    /// Cookies are `Secure` (and use the `__Host-` prefix) whenever the
    /// callback is served over https.
    pub fn secure_cookies(&self) -> bool {
        self.redirect_url.starts_with("https://")
    }

    /// What the given groups allow. In each organisation the highest role
    /// counts, and a role in the whole deployment counts in all of them.
    pub fn access_for<'a>(
        &self,
        groups: impl IntoIterator<Item = &'a str>,
        wanted: Option<&Wanted>,
    ) -> Resolved {
        let mut roles: BTreeMap<Option<&str>, OperatorRole> = BTreeMap::new();
        for access in groups.into_iter().filter_map(|g| self.role_map.get(g)) {
            let role = roles.entry(access.org.as_deref()).or_insert(access.role);
            *role = (*role).max(access.role);
        }
        let everywhere = roles.get(&None).copied();
        // An organisation where they may do no more than everywhere is not a
        // choice worth asking about.
        let mut choices: Vec<Access> = roles
            .iter()
            .filter(|(org, role)| org.is_none() || everywhere.is_none_or(|e| **role > e))
            .map(|(org, role)| Access {
                role: *role,
                org: org.map(str::to_owned),
            })
            .collect();
        let found =
            match wanted {
                None if choices.len() > 1 => return Resolved::Choose(choices),
                None => choices.pop(),
                Some(Wanted::WholeDeployment) => everywhere.map(|role| Access { role, org: None }),
                Some(Wanted::Org(org)) => roles
                    .get(&Some(org.as_str()))
                    .copied()
                    .max(everywhere)
                    .map(|role| Access {
                        role,
                        org: Some(org.clone()),
                    }),
            };
        found.map_or(Resolved::Nothing, Resolved::One)
    }
}

fn cfg_err(msg: impl Into<String>) -> AppError {
    AppError::Config(msg.into())
}

/// `group=role,group=role@organisation`. Group names may contain anything
/// but `,` and `=`, and surrounding spaces are ignored.
pub fn parse_role_map(raw: &str) -> Result<BTreeMap<String, Access>, AppError> {
    let mut map = BTreeMap::new();
    for item in raw.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        let (group, access) = item.split_once('=').ok_or_else(|| {
            cfg_err(format!(
                "OIDC_ROLE_MAP: '{item}' is not group=role or group=role@organisation \
                 (role: viewer, dispatcher or admin)"
            ))
        })?;
        let group = group.trim();
        let (role, org) = match access.split_once('@') {
            Some((role, org)) => (role, Some(org.trim())),
            None => (access, None),
        };
        // `admin@` must not quietly mean the whole deployment.
        if let Some(org) = org.filter(|o| !is_valid_org(o)) {
            return Err(cfg_err(format!(
                "OIDC_ROLE_MAP: '{org}' is not an organisation (1 to {MAX_ORG_LEN} lower-case \
                 letters, digits and '-')"
            )));
        }
        let role = OperatorRole::parse(role.trim()).ok_or_else(|| {
            cfg_err(format!(
                "OIDC_ROLE_MAP: '{}' is not a role (viewer, dispatcher or admin)",
                role.trim()
            ))
        })?;
        if group.is_empty() {
            return Err(cfg_err("OIDC_ROLE_MAP: a group name is empty"));
        }
        let access = Access {
            role,
            org: org.map(str::to_owned),
        };
        if map.insert(group.to_string(), access).is_some() {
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
        assert_eq!(c.role_map["pg-ops"], access(OperatorRole::Dispatcher, None));
        assert_eq!(
            c.access_for(["other", "pg-viewers", "pg-ops"], None),
            Resolved::One(access(OperatorRole::Dispatcher, None))
        );
        assert_eq!(
            c.access_for(["pg-admins", "pg-viewers"], None),
            Resolved::One(access(OperatorRole::Admin, None))
        );
        assert_eq!(c.access_for(["other"], None), Resolved::Nothing);
        assert_eq!(c.access_for([], None), Resolved::Nothing);
    }

    fn access(role: OperatorRole, org: Option<&str>) -> Access {
        Access {
            role,
            org: org.map(str::to_owned),
        }
    }

    fn with_orgs() -> SsoConfig {
        let mut v = base();
        v.insert(
            "OIDC_ROLE_MAP",
            "pg-viewers=viewer, pg-admins=admin, acme-view = viewer@acme, \
             acme-ops=dispatcher@acme, bolt-admins=admin @ bolt, who@acme=viewer",
        );
        load(&v, true).unwrap().unwrap()
    }

    #[test]
    fn a_group_can_be_for_one_organisation() {
        use OperatorRole::*;
        let c = with_orgs();
        assert_eq!(c.role_map["bolt-admins"], access(Admin, Some("bolt")));
        // Only what follows the role names an organisation.
        assert_eq!(c.role_map["who@acme"], access(Viewer, None));
        assert_eq!(
            c.access_for(["acme-view", "acme-ops", "other"], None),
            Resolved::One(access(Dispatcher, Some("acme")))
        );
    }

    #[test]
    fn someone_with_several_accesses_has_to_choose() {
        use OperatorRole::*;
        let c = with_orgs();
        let both = ["acme-ops", "bolt-admins"];
        assert_eq!(
            c.access_for(both, None),
            Resolved::Choose(vec![
                access(Dispatcher, Some("acme")),
                access(Admin, Some("bolt")),
            ])
        );
        let org = |name: &str| Wanted::parse(name).unwrap();
        assert_eq!(
            c.access_for(both, Some(&org("acme"))),
            Resolved::One(access(Dispatcher, Some("acme")))
        );
        // A role in one organisation is none in another, or everywhere.
        assert_eq!(
            c.access_for(["acme-ops"], Some(&org("bolt"))),
            Resolved::Nothing
        );
        assert_eq!(c.access_for(both, Some(&org("*"))), Resolved::Nothing);
    }

    #[test]
    fn a_role_everywhere_counts_in_each_organisation() {
        use OperatorRole::*;
        let c = with_orgs();
        // Nothing to choose: acme adds nothing to being admin everywhere.
        assert_eq!(
            c.access_for(["pg-admins", "acme-ops"], None),
            Resolved::One(access(Admin, None))
        );
        let watcher = ["pg-viewers", "acme-ops"];
        assert_eq!(
            c.access_for(watcher, None),
            Resolved::Choose(vec![access(Viewer, None), access(Dispatcher, Some("acme"))])
        );
        let wanted = |raw: &str| c.access_for(watcher, Wanted::parse(raw).as_ref());
        assert_eq!(wanted("*"), Resolved::One(access(Viewer, None)));
        assert_eq!(wanted("bolt"), Resolved::One(access(Viewer, Some("bolt"))));
        assert_eq!(
            wanted("acme"),
            Resolved::One(access(Dispatcher, Some("acme")))
        );
        for bad in ["", "Acme", "a b", "**"] {
            assert_eq!(Wanted::parse(bad), None, "{bad}");
        }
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
            ("OIDC_ROLE_MAP", "a=admin@"),
            ("OIDC_ROLE_MAP", "a=admin@Acme"),
            ("OIDC_ROLE_MAP", "a=@acme"),
            ("OIDC_ROLE_MAP", "a=admin@acme@bolt"),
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
