//! Finding the operator key to send alerts with.

use anyhow::{bail, Result};

/// The first key in an `OPERATOR_API_KEYS` value that may dispatch alerts.
/// Entries may be `name[;role=...][;expires=...]:key`; only the key is sent,
/// and viewer keys are skipped because they cannot send alerts.
pub fn first_key(value: &str) -> Option<String> {
    use domain::auth::{parse_key_head, split_key_entry};
    use domain::OperatorRole;
    value
        .split(',')
        .map(|entry| split_key_entry(entry.trim().trim_matches('"')))
        .find(|(head, key)| {
            !key.is_empty()
                && head.is_none_or(|h| {
                    parse_key_head(h).is_ok_and(|h| h.role.allows(OperatorRole::Dispatcher))
                })
        })
        .map(|(_, key)| key.to_owned())
}

/// `--operator-key`, else the first usable key of `OPERATOR_API_KEYS` in the
/// environment, else in `./.env`.
pub fn find_operator_key(arg: Option<String>) -> Result<String> {
    if let Some(key) = arg {
        return Ok(key);
    }
    if let Some(key) = std::env::var("OPERATOR_API_KEYS")
        .ok()
        .as_deref()
        .and_then(first_key)
    {
        return Ok(key);
    }
    if let Ok(text) = std::fs::read_to_string(".env") {
        for line in text.lines() {
            if let Some(key) = line
                .trim()
                .strip_prefix("OPERATOR_API_KEYS=")
                .and_then(first_key)
            {
                return Ok(key);
            }
        }
    }
    bail!("no operator key: pass --operator-key or set OPERATOR_API_KEYS (env or ./.env)")
}

#[cfg(test)]
mod tests {
    use super::first_key;

    #[test]
    fn the_first_key_that_may_dispatch_is_used() {
        assert_eq!(first_key("plain").as_deref(), Some("plain"));
        assert_eq!(first_key("ana:k-ana,bob:k-bob").as_deref(), Some("k-ana"));
        assert_eq!(
            first_key("ana;role=viewer:k-view, bob;role=dispatcher;expires=2027-01-01:k-disp")
                .as_deref(),
            Some("k-disp")
        );
        assert_eq!(first_key("ana;role=viewer:k-view"), None);
        assert_eq!(first_key(""), None);
    }
}
