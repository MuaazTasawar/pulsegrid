use std::fmt;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use subtle::{ConditionallySelectable, ConstantTimeEq};
use uuid::Uuid;

use crate::errors::AppError;
use crate::org::{is_valid_org, Scope};

/// Default device-token lifetime: 30 days.
pub const DEFAULT_TOKEN_TTL_HOURS: i64 = 24 * 30;
/// Minimum length of any secret / API key when running in production.
pub const MIN_PRODUCTION_SECRET_LEN: usize = 32;

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub exp: usize,
    #[serde(default)]
    pub iat: usize,
}

/// Issues device JWTs. Supports HS256 (shared secret) and EdDSA/Ed25519
/// (private key). Only the coordinator needs one.
#[derive(Clone)]
pub struct TokenSigner {
    algorithm: Algorithm,
    key: EncodingKey,
    ttl_hours: i64,
}

impl TokenSigner {
    pub fn hs256(secret: &str, ttl_hours: i64) -> Self {
        Self {
            algorithm: Algorithm::HS256,
            key: EncodingKey::from_secret(secret.as_bytes()),
            ttl_hours,
        }
    }

    /// `private_pem` is a PKCS#8 PEM Ed25519 private key, e.g. produced by
    /// `openssl genpkey -algorithm ED25519`.
    pub fn eddsa_from_pem(private_pem: &[u8], ttl_hours: i64) -> Result<Self, AppError> {
        let key = EncodingKey::from_ed_pem(private_pem)
            .map_err(|e| AppError::Config(format!("invalid Ed25519 private key PEM: {e}")))?;
        Ok(Self {
            algorithm: Algorithm::EdDSA,
            key,
            ttl_hours,
        })
    }

    pub fn algorithm(&self) -> Algorithm {
        self.algorithm
    }

    pub fn ttl_hours(&self) -> i64 {
        self.ttl_hours
    }

    pub fn issue(&self, device_id: Uuid) -> Result<String, AppError> {
        let now = Utc::now();
        let claims = Claims {
            sub: device_id.to_string(),
            exp: (now + Duration::hours(self.ttl_hours)).timestamp().max(0) as usize,
            iat: now.timestamp().max(0) as usize,
        };
        encode(&Header::new(self.algorithm), &claims, &self.key)
            .map_err(|e| AppError::Internal(e.into()))
    }
}

/// Verifies device JWTs. The accepted algorithm is fixed at construction,
/// so a token cannot pick its own algorithm (no algorithm-confusion).
#[derive(Clone)]
pub struct TokenVerifier {
    key: DecodingKey,
    validation: Validation,
}

impl TokenVerifier {
    fn build(algorithm: Algorithm, key: DecodingKey) -> Self {
        let mut validation = Validation::new(algorithm);
        validation.set_required_spec_claims(&["exp", "sub"]);
        Self { key, validation }
    }

    pub fn hs256(secret: &str) -> Self {
        Self::build(
            Algorithm::HS256,
            DecodingKey::from_secret(secret.as_bytes()),
        )
    }

    /// `public_pem` is an Ed25519 public key PEM (SubjectPublicKeyInfo).
    pub fn eddsa_from_pem(public_pem: &[u8]) -> Result<Self, AppError> {
        let key = DecodingKey::from_ed_pem(public_pem)
            .map_err(|e| AppError::Config(format!("invalid Ed25519 public key PEM: {e}")))?;
        Ok(Self::build(Algorithm::EdDSA, key))
    }

    /// Returns the device id the token was issued for.
    pub fn verify(&self, token: &str) -> Result<Uuid, AppError> {
        let data = decode::<Claims>(token, &self.key, &self.validation)
            .map_err(|_| AppError::Unauthorized)?;
        Uuid::parse_str(&data.claims.sub).map_err(|_| AppError::Unauthorized)
    }
}

/// Issues an HS256 token with the default 30-day lifetime.
/// Kept for callers that only have a shared secret.
pub fn issue_token(device_id: Uuid, secret: &str) -> Result<String, AppError> {
    TokenSigner::hs256(secret, DEFAULT_TOKEN_TTL_HOURS).issue(device_id)
}

/// Verifies an HS256 token and returns the device id it was issued for.
pub fn verify_token(token: &str, secret: &str) -> Result<Uuid, AppError> {
    TokenVerifier::hs256(secret).verify(token)
}

/// Generates a single-use WebSocket ticket: 64 hex characters (two random
/// v4 UUIDs, ~244 bits from the OS CSPRNG). The ticket is stored in Redis
/// with a short TTL and consumed atomically on connect, so it never has to
/// carry the long-lived JWT in a URL.
pub fn new_ws_ticket() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// True for empty values and the `change-me...` placeholders shipped in the
/// env templates.
pub fn is_placeholder_secret(value: &str) -> bool {
    let v = value.trim();
    v.is_empty() || v.to_ascii_lowercase().starts_with("change-me")
}

/// Rejects empty secrets everywhere, and placeholder or short secrets when
/// `production` is true. `name` is only used in the error message.
pub fn validate_secret_strength(name: &str, value: &str, production: bool) -> Result<(), AppError> {
    if value.trim().is_empty() {
        return Err(AppError::Config(format!("{name} must not be empty")));
    }
    if production {
        if is_placeholder_secret(value) {
            return Err(AppError::Config(format!(
                "{name} is still a placeholder; run scripts/gen-secrets.ps1"
            )));
        }
        if value.len() < MIN_PRODUCTION_SECRET_LEN {
            return Err(AppError::Config(format!(
                "{name} must be at least {MIN_PRODUCTION_SECRET_LEN} characters in production"
            )));
        }
    }
    Ok(())
}

/// The longest operator name accepted in `OPERATOR_API_KEYS`.
pub const MAX_OPERATOR_NAME_LEN: usize = 64;

/// True for a name made of letters, digits, `.`, `_` and `-`, starting with
/// a letter or digit, at most [`MAX_OPERATOR_NAME_LEN`] characters. Names end
/// up in logs and the audit trail, so nothing else is allowed.
pub fn is_valid_operator_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_OPERATOR_NAME_LEN
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Splits one `OPERATOR_API_KEYS` entry into its head and key. `alice:k3y`
/// and `alice;role=viewer:k3y` have a head; a plain `k3y` has none. The part
/// before the first `:` only counts as a head when it starts with a valid
/// operator name, so a bare key that happens to contain `:` still works as
/// before. The head is checked further by [`parse_key_head`].
pub fn split_key_entry(entry: &str) -> (Option<&str>, &str) {
    let entry = entry.trim();
    match entry.split_once(':') {
        Some((head, key))
            if head_name(head).is_some_and(is_valid_operator_name) && !key.trim().is_empty() =>
        {
            (Some(head.trim()), key.trim())
        }
        _ => (None, entry),
    }
}

fn head_name(head: &str) -> Option<&str> {
    head.split(';').next().map(str::trim)
}

/// What an operator key may do. Each role can do everything the roles
/// before it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperatorRole {
    /// Reads: alerts, the dashboard stream and devices, worker presence.
    Viewer,
    /// Also dispatches alerts.
    Dispatcher,
    /// Also revokes and deletes devices and reads the audit trail.
    Admin,
}

impl OperatorRole {
    pub const ALL: [OperatorRole; 3] = [
        OperatorRole::Viewer,
        OperatorRole::Dispatcher,
        OperatorRole::Admin,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            OperatorRole::Viewer => "viewer",
            OperatorRole::Dispatcher => "dispatcher",
            OperatorRole::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// True when this role is at least `required`.
    pub fn allows(self, required: OperatorRole) -> bool {
        self >= required
    }
}

impl fmt::Display for OperatorRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The parsed head of an `OPERATOR_API_KEYS` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyHead<'a> {
    pub name: &'a str,
    pub role: OperatorRole,
    /// The organisation the operator belongs to; None for an operator of
    /// the whole deployment.
    pub org: Option<&'a str>,
    /// The key works until this instant (the end of the `expires` day, UTC).
    pub expires_at: Option<DateTime<Utc>>,
}

/// Parses `name[;role=R][;org=O][;expires=YYYY-MM-DD]`. A key without a role is an
/// admin, which is what every key was before roles existed. A misspelt or
/// unknown attribute is an error, never ignored: a typo must not quietly
/// hand out more access than meant.
pub fn parse_key_head(head: &str) -> Result<KeyHead<'_>, AppError> {
    let mut parts = head.split(';').map(str::trim);
    let name = parts.next().unwrap_or("");
    if !is_valid_operator_name(name) {
        return Err(AppError::Config(format!(
            "OPERATOR_API_KEYS: {name:?} is not a valid operator name"
        )));
    }
    let mut role = None;
    let mut org = None;
    let mut expires_at = None;
    for part in parts {
        let bad = |why: &str| {
            AppError::Config(format!(
                "OPERATOR_API_KEYS entry for {name:?}: {why} in {part:?}"
            ))
        };
        let (attr, value) = part
            .split_once('=')
            .map(|(a, v)| (a.trim(), v.trim()))
            .ok_or_else(|| bad("expected attr=value"))?;
        match attr {
            "role" => {
                if role.is_some() {
                    return Err(bad("role is given twice"));
                }
                role = Some(
                    OperatorRole::parse(value)
                        .ok_or_else(|| bad("the role must be viewer, dispatcher or admin"))?,
                );
            }
            "org" => {
                if org.is_some() {
                    return Err(bad("org is given twice"));
                }
                if !is_valid_org(value) {
                    return Err(bad(
                        "org must be 1 to 32 lower-case letters, digits and '-'",
                    ));
                }
                org = Some(value);
            }
            "expires" => {
                if expires_at.is_some() {
                    return Err(bad("expires is given twice"));
                }
                let day = NaiveDate::parse_from_str(value, "%Y-%m-%d")
                    .map_err(|_| bad("expires must be a date, YYYY-MM-DD"))?;
                let end = day
                    .succ_opt()
                    .and_then(|next| next.and_hms_opt(0, 0, 0))
                    .ok_or_else(|| bad("the date is out of range"))?;
                expires_at = Some(end.and_utc());
            }
            _ => return Err(bad("unknown attribute (expected role, org or expires)")),
        }
    }
    Ok(KeyHead {
        name,
        role: role.unwrap_or(OperatorRole::Admin),
        org,
        expires_at,
    })
}

#[derive(Clone)]
struct OperatorKey {
    name: String,
    role: OperatorRole,
    org: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    secret: Vec<u8>,
}

/// The operator a presented key belongs to, with what the key allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyMatch<'a> {
    pub name: &'a str,
    pub role: OperatorRole,
    pub org: Option<&'a str>,
    pub expires_at: Option<DateTime<Utc>>,
}

impl KeyMatch<'_> {
    /// What the operator may see and change.
    pub fn scope(&self) -> Scope {
        self.org.map_or_else(Scope::everything, Scope::org)
    }

    /// True once the key's expiry has passed.
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }
}

/// The operator API keys (sent as the `X-API-Key` header), each tied to an
/// operator name so every privileged action can be attributed, and to a
/// role that limits what it may do.
///
/// `OPERATOR_API_KEYS` is a comma-separated list of entries:
/// `name[;role=viewer|dispatcher|admin][;org=NAME][;expires=YYYY-MM-DD]:key`. A key
/// without a name is called `operator-N`, N being its position in the list
/// (1-based); a key without a role is an admin; a key without an expiry
/// never expires; a key without an organisation is for the whole deployment.
/// So configurations written before roles and organisations keep working.
///
/// An empty set rejects everything: operator endpoints are closed unless a
/// key is configured.
#[derive(Clone, Default)]
pub struct ApiKeys {
    keys: Vec<OperatorKey>,
}

impl ApiKeys {
    /// Parses a comma-separated list. Blank entries are ignored. Keys must
    /// be unique; a name may appear more than once, which is how a key is
    /// rotated without a gap (add the new key under the same name, move the
    /// clients over, then remove the old one). In production at least one
    /// strong key is required.
    pub fn from_csv(csv: &str, production: bool) -> Result<Self, AppError> {
        let mut keys: Vec<OperatorKey> = Vec::new();
        let mut position = 0usize;
        for raw in csv.split(',') {
            if raw.trim().is_empty() {
                continue;
            }
            position += 1;
            let (head, key) = split_key_entry(raw);
            validate_secret_strength("OPERATOR_API_KEYS entry", key, production)?;
            let (name, role, org, expires_at) = match head {
                Some(head) => {
                    let head = parse_key_head(head)?;
                    (
                        head.name.to_owned(),
                        head.role,
                        head.org.map(str::to_owned),
                        head.expires_at,
                    )
                }
                None => (
                    format!("operator-{position}"),
                    OperatorRole::Admin,
                    None,
                    None,
                ),
            };
            if keys.iter().any(|k| k.secret == key.as_bytes()) {
                return Err(AppError::Config(format!(
                    "OPERATOR_API_KEYS gives operator {name:?} a key that is already in use"
                )));
            }
            if let Some(other) = keys.iter().find(|k| k.name == name && k.role != role) {
                return Err(AppError::Config(format!(
                    "OPERATOR_API_KEYS gives operator {name:?} two roles ({} and {role}); \
                     a name has one role",
                    other.role
                )));
            }
            if keys.iter().any(|k| k.name == name && k.org != org) {
                return Err(AppError::Config(format!(
                    "OPERATOR_API_KEYS gives operator {name:?} two organisations; \
                     a name belongs to one, or to none"
                )));
            }
            keys.push(OperatorKey {
                name,
                role,
                org,
                expires_at,
                secret: key.as_bytes().to_vec(),
            });
        }
        if production && keys.is_empty() {
            return Err(AppError::Config(
                "OPERATOR_API_KEYS must contain at least one key in production".into(),
            ));
        }
        Ok(Self { keys })
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The configured operator names, sorted, each once.
    pub fn operator_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.keys.iter().map(|k| k.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    /// For each operator whose keys all expire, the last of those expiries:
    /// the moment the operator is locked out unless a new key is added.
    /// Operators holding a key that never expires are left out. Sorted by
    /// name. While a key is being rotated the old key's expiry does not
    /// count, because the newer one is later.
    pub fn lockout_times(&self) -> Vec<(&str, DateTime<Utc>)> {
        let mut out: Vec<(&str, DateTime<Utc>)> = Vec::new();
        for name in self.operator_names() {
            let mut latest = None;
            let mut never = false;
            for key in self.keys.iter().filter(|k| k.name == name) {
                match key.expires_at {
                    None => never = true,
                    Some(at) => latest = latest.max(Some(at)),
                }
            }
            if let (false, Some(at)) = (never, latest) {
                out.push((name, at));
            }
        }
        out
    }

    /// Every key that expires, with its operator, soonest first.
    pub fn expiries(&self) -> Vec<(&str, DateTime<Utc>)> {
        let mut out: Vec<(&str, DateTime<Utc>)> = self
            .keys
            .iter()
            .filter_map(|k| k.expires_at.map(|at| (k.name.as_str(), at)))
            .collect();
        out.sort_by_key(|&(name, at)| (at, name));
        out
    }

    /// The operator a presented key belongs to. Every configured key is
    /// compared in constant time and the loop never exits early, so the
    /// response time does not reveal which key matched (or how many exist
    /// before it). Expiry is not checked here: the caller decides what an
    /// expired key gets (see [`KeyMatch::is_expired`]).
    pub fn identify(&self, presented: &str) -> Option<KeyMatch<'_>> {
        let presented = presented.as_bytes();
        // 0 means "no match"; otherwise the 1-based index of the key.
        let mut found = 0u64;
        for (i, key) in self.keys.iter().enumerate() {
            let candidate = i as u64 + 1;
            found = u64::conditional_select(&found, &candidate, key.secret.ct_eq(presented));
        }
        match found {
            0 => None,
            n => {
                let key = &self.keys[(n - 1) as usize];
                Some(KeyMatch {
                    name: key.name.as_str(),
                    role: key.role,
                    org: key.org.as_deref(),
                    expires_at: key.expires_at,
                })
            }
        }
    }

    /// True when the presented key belongs to some operator and has not
    /// expired at `now`.
    pub fn verify_at(&self, presented: &str, now: DateTime<Utc>) -> bool {
        self.identify(presented).is_some_and(|m| !m.is_expired(now))
    }

    /// [`Self::verify_at`] the current time.
    pub fn verify(&self, presented: &str) -> bool {
        self.verify_at(presented, Utc::now())
    }
}

impl fmt::Debug for ApiKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ApiKeys({} configured)", self.keys.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST-ONLY throwaway Ed25519 keys. Never used outside unit tests.
    const TEST_PRIV: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIBdWliWBNxPVRVGNuJcFBEdSpDmmFHDpF3CbIbRJDI/m\n-----END PRIVATE KEY-----\n";
    const TEST_PUB: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAUaSbdJyBNsZkUote1GDMqT99UGSCwto0HHs3sMPEZxY=\n-----END PUBLIC KEY-----\n";
    const OTHER_PUB: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAStiFiYmd0+urJCHuOBbq3thVyTVlZtmVyC0eUxBmo5g=\n-----END PUBLIC KEY-----\n";

    #[test]
    fn hs256_roundtrip() {
        let id = Uuid::new_v4();
        let token = issue_token(id, "a-secret").unwrap();
        assert_eq!(verify_token(&token, "a-secret").unwrap(), id);
    }

    #[test]
    fn hs256_wrong_secret_rejected() {
        let token = issue_token(Uuid::new_v4(), "a-secret").unwrap();
        assert!(matches!(
            verify_token(&token, "other"),
            Err(AppError::Unauthorized)
        ));
    }

    #[test]
    fn expired_token_rejected() {
        let signer = TokenSigner::hs256("s", -2);
        let token = signer.issue(Uuid::new_v4()).unwrap();
        assert!(matches!(
            TokenVerifier::hs256("s").verify(&token),
            Err(AppError::Unauthorized)
        ));
    }

    #[test]
    fn a_key_can_belong_to_an_organisation() {
        let keys = ApiKeys::from_csv(
            "ann;org=acme;role=dispatcher:k1,ann;role=dispatcher;org=acme:k2,root:k3",
            false,
        )
        .unwrap();
        for key in ["k1", "k2"] {
            let found = keys.identify(key).unwrap();
            assert_eq!(found.scope(), Scope::org("acme"));
            assert_eq!(found.role, OperatorRole::Dispatcher);
        }
        assert_eq!(keys.identify("k3").unwrap().scope(), Scope::everything());

        for (bad, why) in [
            ("ann;org=:k", "org must be"),
            ("ann;org=Acme:k", "org must be"),
            ("ann;org=a;org=b:k", "org is given twice"),
            ("ann;org=a:k1,ann;org=b:k2", "two organisations"),
            // Not a second key of the same person with wider access.
            ("ann;org=a:k1,ann:k2", "two organisations"),
        ] {
            let error = ApiKeys::from_csv(bad, false).unwrap_err().to_string();
            assert!(error.contains(why), "{bad}: {error}");
        }
    }

    #[test]
    fn garbage_token_rejected() {
        assert!(TokenVerifier::hs256("s").verify("not.a.jwt").is_err());
        assert!(TokenVerifier::hs256("s").verify("").is_err());
    }

    #[test]
    fn eddsa_roundtrip() {
        let signer = TokenSigner::eddsa_from_pem(TEST_PRIV.as_bytes(), 1).unwrap();
        let verifier = TokenVerifier::eddsa_from_pem(TEST_PUB.as_bytes()).unwrap();
        let id = Uuid::new_v4();
        let token = signer.issue(id).unwrap();
        assert_eq!(verifier.verify(&token).unwrap(), id);
    }

    #[test]
    fn eddsa_wrong_public_key_rejected() {
        let signer = TokenSigner::eddsa_from_pem(TEST_PRIV.as_bytes(), 1).unwrap();
        let verifier = TokenVerifier::eddsa_from_pem(OTHER_PUB.as_bytes()).unwrap();
        let token = signer.issue(Uuid::new_v4()).unwrap();
        assert!(verifier.verify(&token).is_err());
    }

    #[test]
    fn algorithm_confusion_rejected() {
        // An attacker signs an HS256 token using the *public* key bytes as
        // the HMAC secret. An EdDSA verifier must refuse it.
        let forged = TokenSigner::hs256(TEST_PUB, 1)
            .issue(Uuid::new_v4())
            .unwrap();
        let verifier = TokenVerifier::eddsa_from_pem(TEST_PUB.as_bytes()).unwrap();
        assert!(verifier.verify(&forged).is_err());
        // ...and an HS256 verifier must refuse an EdDSA token.
        let real = TokenSigner::eddsa_from_pem(TEST_PRIV.as_bytes(), 1)
            .unwrap()
            .issue(Uuid::new_v4())
            .unwrap();
        assert!(TokenVerifier::hs256(TEST_PUB).verify(&real).is_err());
    }

    #[test]
    fn bad_pem_is_a_config_error() {
        assert!(matches!(
            TokenSigner::eddsa_from_pem(b"nope", 1),
            Err(AppError::Config(_))
        ));
        assert!(matches!(
            TokenVerifier::eddsa_from_pem(b"nope"),
            Err(AppError::Config(_))
        ));
    }

    #[test]
    fn secret_strength_rules() {
        assert!(validate_secret_strength("S", "", false).is_err());
        assert!(validate_secret_strength("S", "tiny", false).is_ok());
        assert!(validate_secret_strength("S", "tiny", true).is_err());
        assert!(validate_secret_strength("S", "change-me-in-production", true).is_err());
        assert!(validate_secret_strength("S", &"x".repeat(31), true).is_err());
        assert!(validate_secret_strength("S", &"x".repeat(32), true).is_ok());
        assert!(is_placeholder_secret("CHANGE-ME-dev"));
        assert!(!is_placeholder_secret("a1b2c3"));
    }

    #[test]
    fn api_keys_verify_any_configured_key() {
        let keys = ApiKeys::from_csv(" key-one , key-two ,, ", false).unwrap();
        assert!(!keys.is_empty());
        assert!(keys.verify("key-one"));
        assert!(keys.verify("key-two"));
        assert!(!keys.verify("key-thr"));
        assert!(!keys.verify(""));
        assert!(!keys.verify("key-one,key-two"));
    }

    #[test]
    fn empty_api_keys_reject_everything() {
        let keys = ApiKeys::from_csv("", false).unwrap();
        assert!(keys.is_empty());
        assert!(!keys.verify(""));
        assert!(!keys.verify("anything"));
    }

    #[test]
    fn api_keys_production_rules() {
        assert!(ApiKeys::from_csv("", true).is_err());
        assert!(ApiKeys::from_csv("short", true).is_err());
        assert!(ApiKeys::from_csv(&"k".repeat(40), true).is_ok());
        assert_eq!(
            format!("{:?}", ApiKeys::from_csv("abc", false).unwrap()),
            "ApiKeys(1 configured)"
        );
    }

    #[test]
    fn named_keys_identify_their_operator() {
        let keys = ApiKeys::from_csv("alice:key-a, bob : key-b ,plain-key", false).unwrap();
        assert_eq!(keys.identify("key-a").map(|m| m.name), Some("alice"));
        assert_eq!(keys.identify("key-b").map(|m| m.name), Some("bob"));
        assert_eq!(
            keys.identify("plain-key").map(|m| m.name),
            Some("operator-3")
        );
        assert_eq!(keys.identify("alice:key-a").map(|m| m.name), None);
        assert_eq!(keys.identify("alice").map(|m| m.name), None);
        assert_eq!(keys.identify("").map(|m| m.name), None);
        assert_eq!(keys.operator_names(), ["alice", "bob", "operator-3"]);
    }

    #[test]
    fn unnamed_keys_are_numbered_by_position_ignoring_blanks() {
        let keys = ApiKeys::from_csv(",first,, second", false).unwrap();
        assert_eq!(keys.identify("first").map(|m| m.name), Some("operator-1"));
        assert_eq!(keys.identify("second").map(|m| m.name), Some("operator-2"));
    }

    #[test]
    fn a_colon_only_names_a_key_when_the_prefix_is_a_valid_name() {
        assert_eq!(split_key_entry("ops-1:secret"), (Some("ops-1"), "secret"));
        assert_eq!(
            split_key_entry(" bad name:secret"),
            (None, "bad name:secret")
        );
        assert_eq!(split_key_entry(":secret"), (None, ":secret"));
        assert_eq!(split_key_entry("name:"), (None, "name:"));
        assert_eq!(split_key_entry("abc"), (None, "abc"));
        // Only the first colon splits; the key may contain more.
        assert_eq!(split_key_entry("ci:a:b"), (Some("ci"), "a:b"));
    }

    #[test]
    fn duplicate_keys_are_rejected() {
        assert!(ApiKeys::from_csv("a:k1,b:k1", false).is_err());
        assert!(ApiKeys::from_csv("k1,k1", false).is_err());
    }

    #[test]
    fn one_operator_may_hold_two_keys_while_rotating() {
        let keys = ApiKeys::from_csv("alice:old-key,alice:new-key,bob:b-key", false).unwrap();
        assert_eq!(keys.identify("old-key").map(|m| m.name), Some("alice"));
        assert_eq!(keys.identify("new-key").map(|m| m.name), Some("alice"));
        assert_eq!(keys.operator_names(), ["alice", "bob"]);
    }

    #[test]
    fn operator_names_are_restricted() {
        assert!(is_valid_operator_name("alice"));
        assert!(is_valid_operator_name("ci.deploy_2-x"));
        assert!(!is_valid_operator_name(""));
        assert!(!is_valid_operator_name("-alice"));
        assert!(!is_valid_operator_name("al ice"));
        assert!(!is_valid_operator_name("al\nice"));
        assert!(!is_valid_operator_name(
            &"a".repeat(MAX_OPERATOR_NAME_LEN + 1)
        ));
    }

    #[test]
    fn production_rules_apply_to_the_key_not_the_name() {
        let strong = "k".repeat(40);
        assert!(ApiKeys::from_csv(&format!("alice:{strong}"), true).is_ok());
        assert!(ApiKeys::from_csv("a-long-operator-name-here-xxxxxxxx:short", true).is_err());
    }

    fn day(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn heads_carry_a_role_and_an_expiry() {
        let head = parse_key_head("alice;role=viewer;expires=2027-03-31").unwrap();
        assert_eq!(head.name, "alice");
        assert_eq!(head.role, OperatorRole::Viewer);
        // Valid through the whole of that day, UTC.
        assert_eq!(head.expires_at, Some(day("2027-04-01T00:00:00Z")));

        let head = parse_key_head(" ci ; expires = 2027-01-01 ; role = dispatcher ").unwrap();
        assert_eq!(head.name, "ci");
        assert_eq!(head.role, OperatorRole::Dispatcher);

        // No role means admin: what every key was before roles existed.
        let head = parse_key_head("bob").unwrap();
        assert_eq!((head.role, head.expires_at), (OperatorRole::Admin, None));
    }

    #[test]
    fn bad_heads_are_errors_not_bare_keys() {
        for head in [
            "alice;role=veiwer",
            "alice;role=",
            "alice;role=admin;role=viewer",
            "alice;expires=2027-13-01",
            "alice;expires=31/03/2027",
            "alice;expires=2027-01-01;expires=2027-02-01",
            "alice;colour=blue",
            "alice;viewer",
            "alice;",
        ] {
            assert!(
                matches!(parse_key_head(head), Err(AppError::Config(_))),
                "{head:?} was accepted"
            );
            // ...and the whole list is refused, rather than the entry being
            // read as a bare admin key.
            assert!(ApiKeys::from_csv(&format!("{head}:a-secret"), false).is_err());
        }
    }

    #[test]
    fn roles_are_ordered() {
        use OperatorRole::*;
        assert!(Admin.allows(Dispatcher) && Admin.allows(Viewer) && Admin.allows(Admin));
        assert!(Dispatcher.allows(Viewer) && !Dispatcher.allows(Admin));
        assert!(!Viewer.allows(Dispatcher) && Viewer.allows(Viewer));
        for role in OperatorRole::ALL {
            assert_eq!(OperatorRole::parse(role.as_str()), Some(role));
            assert_eq!(role.to_string(), role.as_str());
        }
        assert_eq!(OperatorRole::parse("Admin"), None);
    }

    #[test]
    fn identify_reports_role_and_expiry() {
        let keys = ApiKeys::from_csv(
            "ana;role=viewer:k-view, dan;role=dispatcher;expires=2027-01-31:k-disp, old-key",
            false,
        )
        .unwrap();
        let m = keys.identify("k-view").unwrap();
        assert_eq!(
            (m.name, m.role, m.expires_at),
            ("ana", OperatorRole::Viewer, None)
        );
        let m = keys.identify("k-disp").unwrap();
        assert_eq!(m.role, OperatorRole::Dispatcher);
        assert!(!m.is_expired(day("2027-01-31T23:59:59Z")));
        assert!(m.is_expired(day("2027-02-01T00:00:00Z")));
        let m = keys.identify("old-key").unwrap();
        assert_eq!((m.name, m.role), ("operator-3", OperatorRole::Admin));
    }

    #[test]
    fn expired_keys_do_not_verify() {
        let keys = ApiKeys::from_csv("ana;expires=2027-01-31:k1", false).unwrap();
        assert!(keys.verify_at("k1", day("2027-01-31T12:00:00Z")));
        assert!(!keys.verify_at("k1", day("2027-02-01T00:00:01Z")));
    }

    #[test]
    fn one_name_has_one_role() {
        assert!(ApiKeys::from_csv("ana;role=viewer:k1,ana;role=admin:k2", false).is_err());
        assert!(ApiKeys::from_csv("ana;role=viewer:k1,ana;role=viewer:k2", false).is_ok());
        // No role is admin, so it clashes with an explicit viewer too.
        assert!(ApiKeys::from_csv("ana;role=viewer:k1,ana:k2", false).is_err());
    }

    #[test]
    fn lockout_is_the_latest_expiry_of_an_operator() {
        let keys = ApiKeys::from_csv(
            "ana;expires=2027-01-31:a1, ana;expires=2027-06-30:a2,              bob;expires=2027-01-31:b1, bob:b2, carl:c1",
            false,
        )
        .unwrap();
        // bob and carl hold a key that never expires.
        assert_eq!(keys.lockout_times(), [("ana", day("2027-07-01T00:00:00Z"))]);
    }

    #[test]
    fn a_head_is_only_a_head_when_it_starts_with_a_name() {
        assert_eq!(
            split_key_entry("ana;role=viewer:k-1"),
            (Some("ana;role=viewer"), "k-1")
        );
        assert_eq!(
            split_key_entry(";role=viewer:k-1"),
            (None, ";role=viewer:k-1")
        );
    }

    #[test]
    fn ws_tickets_are_long_and_unique() {
        let a = new_ws_ticket();
        let b = new_ws_ticket();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
