//! Organisations that share one deployment.
//!
//! An organisation is a short name, `acme`. It is not something that is
//! created: it exists where it is named, in the operator keys
//! (`alice;org=acme:<key>`) and on what those operators make. An enrolment
//! key belongs to the organisation of the admin who made it, a device to
//! that of the key it registered with, an alert to that of its sender.
//!
//! What has no organisation belongs to the deployment as a whole. An alert
//! without one is for every device, and an operator without one sees and
//! does everything, which is how it was before organisations.

use std::sync::Arc;

use crate::errors::AppError;

pub const MAX_ORG_LEN: usize = 32;

/// 1 to 32 lower-case letters, digits and `-`, starting with a letter or
/// digit. Upper case is refused rather than converted: `Acme` and `acme`
/// must not look like two organisations anywhere.
pub fn is_valid_org(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    name.len() <= MAX_ORG_LEN
        && name.starts_with(plain)
        && name.chars().all(|c| plain(c) || c == '-')
}

/// Whether an alert of `alert_org` is meant for a device of `device_org`.
pub fn reaches(alert_org: Option<&str>, device_org: Option<&str>) -> bool {
    alert_org.is_none() || alert_org == device_org
}

/// What an operator may see and change: everything, or what belongs to one
/// organisation. A type of its own, because in "the organisation of this
/// alert" None means everyone's, and in a permission that must be said aloud.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope(Option<Arc<str>>);

impl Scope {
    /// The whole deployment.
    pub fn everything() -> Self {
        Self(None)
    }

    pub fn org(name: &str) -> Self {
        Self(Some(Arc::from(name)))
    }

    /// The organisation this is limited to; None for the whole deployment.
    pub fn org_name(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// Whether something that belongs to `owner` is within it.
    pub fn covers(&self, owner: Option<&str>) -> bool {
        self.0.is_none() || self.0.as_deref() == owner
    }

    /// The organisation that something new belongs to, when the request names
    /// `requested`. An operator of an organisation can only name their own.
    pub fn owner_for(&self, requested: Option<&str>) -> Result<Option<String>, AppError> {
        if let Some(name) = requested {
            if !is_valid_org(name) {
                return Err(AppError::Validation(format!(
                    "org must be 1 to {MAX_ORG_LEN} lower-case letters, digits and '-'"
                )));
            }
            if !self.covers(Some(name)) {
                return Err(AppError::Forbidden(
                    "this key belongs to another organisation".into(),
                ));
            }
        }
        Ok(requested.or(self.org_name()).map(str::to_owned))
    }

    /// This scope limited to the organisation that a request names, if it
    /// names one. An operator of an organisation can only name their own.
    pub fn within(&self, requested: Option<&str>) -> Result<Self, AppError> {
        Ok(match self.owner_for(requested)? {
            Some(org) => Self::org(&org),
            None => Self::everything(),
        })
    }

    /// Refuses operators of one organisation what concerns all of them.
    pub fn require_everything(&self) -> Result<(), AppError> {
        match self.0 {
            None => Ok(()),
            Some(_) => Err(AppError::Forbidden(
                "this needs an operator of the whole deployment, not of one organisation".into(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_short_and_lower_case() {
        for good in ["acme", "a", "3rd-district", "x-", &"a".repeat(32)] {
            assert!(is_valid_org(good), "{good}");
        }
        for bad in ["", "Acme", "-a", "a b", "a_b", "a/b", "é", &"a".repeat(33)] {
            assert!(!is_valid_org(bad), "{bad}");
        }
    }

    #[test]
    fn an_alert_reaches_its_own_organisation_or_everyone() {
        assert!(reaches(None, None));
        assert!(reaches(None, Some("acme")));
        assert!(reaches(Some("acme"), Some("acme")));
        assert!(!reaches(Some("acme"), Some("bolt")));
        // A device of no organisation gets only what is for everyone.
        assert!(!reaches(Some("acme"), None));
    }

    #[test]
    fn a_scope_covers_only_its_own() {
        let all = Scope::everything();
        let acme = Scope::org("acme");
        for owner in [None, Some("acme"), Some("bolt")] {
            assert!(all.covers(owner));
            assert_eq!(acme.covers(owner), owner == Some("acme"));
        }
        assert!(all.require_everything().is_ok());
        assert!(acme.require_everything().is_err());
    }

    #[test]
    fn only_the_deployment_can_make_things_for_others() {
        let all = Scope::everything();
        let acme = Scope::org("acme");
        assert_eq!(all.owner_for(None).unwrap(), None);
        assert_eq!(all.owner_for(Some("bolt")).unwrap().unwrap(), "bolt");
        assert_eq!(acme.owner_for(None).unwrap().unwrap(), "acme");
        assert_eq!(acme.owner_for(Some("acme")).unwrap().unwrap(), "acme");
        assert!(matches!(
            acme.owner_for(Some("bolt")),
            Err(AppError::Forbidden(_))
        ));
        assert!(matches!(
            all.owner_for(Some("Not Valid")),
            Err(AppError::Validation(_))
        ));
    }

    #[test]
    fn a_scope_narrows_but_never_widens() {
        let all = Scope::everything();
        let acme = Scope::org("acme");
        assert_eq!(all.within(None).unwrap(), all);
        assert_eq!(all.within(Some("acme")).unwrap(), acme);
        assert_eq!(acme.within(None).unwrap(), acme);
        assert_eq!(acme.within(Some("acme")).unwrap(), acme);
        assert!(acme.within(Some("bolt")).is_err());
    }
}
