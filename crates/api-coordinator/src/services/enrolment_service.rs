//! Enrolment keys: making them, and checking the one a device registers with.
//!
//! A key is `pgek_` followed by 43 characters of URL-safe base64 (32 random
//! bytes). Only its SHA-256 hash is stored, so the key is shown once, when it
//! is made, and a database dump does not give anyone a working key.

use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use domain::{AppError, Scope};
use infra::enrolment::{EnrolmentKey, KeyRevocation, NewEnrolmentKey};
use infra::EnrolmentKeyRepository;
use rand::RngCore;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// What every enrolment key starts with, so one is easy to recognise (and
/// to find with a secret scanner) when it turns up somewhere it should not.
pub const KEY_PREFIX: &str = "pgek_";
/// Length of the random part: 32 bytes in URL-safe base64 without padding.
const RANDOM_LEN: usize = 43;
/// How much of a key is kept in the clear, to tell keys apart in a list.
const SHOWN_LEN: usize = KEY_PREFIX.len() + 7;
/// The longest a key may be valid for.
pub const MAX_KEY_LIFETIME_SECS: i64 = 365 * 86_400;
/// The most registrations one key may allow.
pub const MAX_DEVICES_PER_KEY: i32 = 10_000_000;

/// A new, random enrolment key.
pub fn generate_key() -> String {
    let mut raw = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    format!(
        "{KEY_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    )
}

/// SHA-256 of the key, lower-case hex: what is stored and looked up.
pub fn hash_key(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// True when `key` has the shape of an enrolment key. Anything else is
/// refused without asking the database.
pub fn looks_like_key(key: &str) -> bool {
    key.strip_prefix(KEY_PREFIX).is_some_and(|rest| {
        rest.len() == RANDOM_LEN
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// A key name: 1 to 64 characters, no control characters, not only spaces.
pub fn validate_name(name: &str) -> Result<&str, AppError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 || trimmed.chars().any(char::is_control) {
        return Err(AppError::Validation(
            "name must be 1 to 64 characters without control characters".into(),
        ));
    }
    Ok(trimmed)
}

/// When a key made at `now` that lives `secs` seconds stops working.
pub fn expiry_after(now: DateTime<Utc>, secs: i64) -> Result<DateTime<Utc>, AppError> {
    if !(1..=MAX_KEY_LIFETIME_SECS).contains(&secs) {
        return Err(AppError::Validation(format!(
            "expires_in_seconds must be between 1 and {MAX_KEY_LIFETIME_SECS}"
        )));
    }
    Ok(now + Duration::seconds(secs))
}

/// What an admin asks for when making a key.
#[derive(Debug, Clone)]
pub struct KeyRequest<'a> {
    pub name: &'a str,
    pub expires_in_seconds: Option<i64>,
    pub max_devices: Option<i32>,
    pub created_by: &'a str,
    pub org: Option<&'a str>,
}

#[derive(Clone)]
pub struct EnrolmentService {
    repo: EnrolmentKeyRepository,
}

impl EnrolmentService {
    pub fn new(repo: EnrolmentKeyRepository) -> Self {
        Self { repo }
    }

    /// Makes and stores a key. The key itself is returned only here.
    pub async fn create(
        &self,
        request: &KeyRequest<'_>,
    ) -> Result<(EnrolmentKey, String), AppError> {
        let name = validate_name(request.name)?;
        let expires_at = request
            .expires_in_seconds
            .map(|secs| expiry_after(Utc::now(), secs))
            .transpose()?;
        if let Some(max) = request.max_devices {
            if !(1..=MAX_DEVICES_PER_KEY).contains(&max) {
                return Err(AppError::Validation(format!(
                    "max_devices must be between 1 and {MAX_DEVICES_PER_KEY}"
                )));
            }
        }
        let key = generate_key();
        let hash = hash_key(&key);
        let stored = self
            .repo
            .create(&NewEnrolmentKey {
                id: Uuid::new_v4(),
                name,
                key_hash: &hash,
                key_prefix: &key[..SHOWN_LEN],
                created_by: request.created_by,
                expires_at,
                max_devices: request.max_devices,
                org: request.org,
            })
            .await?;
        Ok((stored, key))
    }

    pub async fn list(&self, scope: &Scope) -> Result<Vec<EnrolmentKey>, AppError> {
        self.repo.list(scope).await
    }

    /// Revokes the key, and with `with_devices` marks the devices that
    /// registered with it as revoked in the database. The caller still has
    /// to put those devices on the fast revocation list and tell them.
    pub async fn revoke(
        &self,
        id: Uuid,
        with_devices: bool,
        scope: &Scope,
    ) -> Result<KeyRevocation, AppError> {
        self.repo
            .revoke(id, with_devices, scope)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("enrolment key {id}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_random_and_have_one_shape() {
        let a = generate_key();
        let b = generate_key();
        assert_ne!(a, b);
        assert!(a.starts_with(KEY_PREFIX));
        assert_eq!(a.len(), KEY_PREFIX.len() + RANDOM_LEN);
        assert!(looks_like_key(&a), "{a}");
        assert!(looks_like_key(&b), "{b}");
    }

    #[test]
    fn only_well_formed_keys_are_looked_up() {
        let good = format!("{KEY_PREFIX}{}", "A".repeat(RANDOM_LEN));
        assert!(looks_like_key(&good));
        for bad in [
            String::new(),
            "pgek_".into(),
            "A".repeat(RANDOM_LEN),
            format!("{KEY_PREFIX}{}", "A".repeat(RANDOM_LEN - 1)),
            format!("{KEY_PREFIX}{}", "A".repeat(RANDOM_LEN + 1)),
            format!("{KEY_PREFIX}{}=", "A".repeat(RANDOM_LEN - 1)),
            format!("{KEY_PREFIX}{} ", "A".repeat(RANDOM_LEN - 1)),
            format!("PGEK_{}", "A".repeat(RANDOM_LEN)),
        ] {
            assert!(!looks_like_key(&bad), "{bad:?}");
        }
    }

    #[test]
    fn the_hash_is_sha256_in_hex() {
        assert_eq!(
            hash_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let key = generate_key();
        assert_eq!(hash_key(&key).len(), 64);
        assert_ne!(hash_key(&key), hash_key(&generate_key()));
    }

    #[test]
    fn names_and_lifetimes_are_checked() {
        assert_eq!(validate_name("  field team ").unwrap(), "field team");
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("bad\nname").is_err());
        assert!(validate_name(&"x".repeat(64)).is_ok());
        assert!(validate_name(&"x".repeat(65)).is_err());

        let now = Utc::now();
        assert_eq!(expiry_after(now, 60).unwrap(), now + Duration::seconds(60));
        assert!(expiry_after(now, MAX_KEY_LIFETIME_SECS).is_ok());
        for bad in [0, -1, MAX_KEY_LIFETIME_SECS + 1, i64::MAX] {
            assert!(expiry_after(now, bad).is_err(), "{bad}");
        }
    }
}
