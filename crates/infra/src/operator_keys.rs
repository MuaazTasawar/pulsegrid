//! Startup report on the operator keys: which have expired and which are
//! about to.

use chrono::{DateTime, Duration, Utc};
use domain::ApiKeys;

/// Keys expiring within this many days are warned about at startup, the
/// same window as the `OperatorKeyExpiringSoon` alert.
pub const KEY_EXPIRY_WARNING_DAYS: i64 = 14;

/// What the startup report says about one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyNotice<'a> {
    Expired {
        operator: &'a str,
        at: DateTime<Utc>,
    },
    ExpiresSoon {
        operator: &'a str,
        at: DateTime<Utc>,
    },
}

/// The keys that have expired at `now` or expire within
/// [`KEY_EXPIRY_WARNING_DAYS`], soonest first.
pub fn key_notices(keys: &ApiKeys, now: DateTime<Utc>) -> Vec<KeyNotice<'_>> {
    let soon = now + Duration::days(KEY_EXPIRY_WARNING_DAYS);
    keys.expiries()
        .into_iter()
        .filter_map(|(operator, at)| {
            if at <= now {
                Some(KeyNotice::Expired { operator, at })
            } else if at <= soon {
                Some(KeyNotice::ExpiresSoon { operator, at })
            } else {
                None
            }
        })
        .collect()
}

/// Logs the operator names, and an ERROR for each expired key and a WARN
/// for each key that expires soon. Expired keys stay configured but every
/// request with one is refused.
pub fn log_operator_keys(keys: &ApiKeys, what_is_closed: &str) {
    if keys.is_empty() {
        tracing::warn!("OPERATOR_API_KEYS is empty: {what_is_closed} will reject every request");
        return;
    }
    let operators = keys.operator_names().join(", ");
    tracing::info!(%operators, "operator keys loaded");
    for notice in key_notices(keys, Utc::now()) {
        match notice {
            KeyNotice::Expired { operator, at } => tracing::error!(
                operator,
                expired_at = %at,
                "an operator key has expired and is refused; remove it from OPERATOR_API_KEYS"
            ),
            KeyNotice::ExpiresSoon { operator, at } => tracing::warn!(
                operator,
                expires_at = %at,
                "an operator key expires soon; add its replacement to OPERATOR_API_KEYS"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_and_soon_to_expire_keys_are_reported() {
        let keys = ApiKeys::from_csv(
            "ana;expires=2027-01-09:a1,bob;expires=2027-01-20:b1,carl;expires=2027-03-01:c1,dora:d1",
            false,
        )
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2027-01-10T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc);
        assert_eq!(
            key_notices(&keys, now),
            [
                KeyNotice::Expired {
                    operator: "ana",
                    at: at("2027-01-10T00:00:00Z")
                },
                KeyNotice::ExpiresSoon {
                    operator: "bob",
                    at: at("2027-01-21T00:00:00Z")
                },
            ]
        );
    }
}
