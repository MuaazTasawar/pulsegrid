use domain::auth::ApiKeys;
use domain::geo::SHARD_PREFIX_LENGTH;
use domain::AppError;
use uuid::Uuid;

/// The characters a geohash may contain.
const GEOHASH_ALPHABET: &str = "0123456789bcdefghjkmnpqrstuvwxyz";

/// Which shards a worker serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShardMode {
    /// `FANOUT_WORKER_SHARD_PREFIXES`: exactly these shards, claimed at
    /// startup, all or nothing. The worker refuses to start if another
    /// worker holds one of them.
    Fixed(Vec<String>),
    /// `FANOUT_WORKER_SHARD_POOL`: the shards of a pool of workers, shared
    /// out among the live members and rebalanced when one joins or leaves.
    Pool { name: String, shards: Vec<String> },
}

impl ShardMode {
    /// Every shard this worker may ever serve.
    pub fn shards(&self) -> &[String] {
        match self {
            ShardMode::Fixed(shards) | ShardMode::Pool { shards, .. } => shards,
        }
    }

    /// The pool's name, in pool mode.
    pub fn pool_name(&self) -> Option<&str> {
        match self {
            ShardMode::Fixed(_) => None,
            ShardMode::Pool { name, .. } => Some(name),
        }
    }
}

/// True for a pool name: lowercase letters, digits and `-`, 1 to 32
/// characters. It is part of Redis keys and NATS subjects.
pub fn is_valid_pool_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A rate limit: `per_sec` requests per second per client with room for
/// `burst` at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub per_sec: u32,
    pub burst: u32,
}

#[derive(Clone)]
pub struct Config {
    pub production: bool,
    pub redis_url: String,
    pub nats_url: String,
    pub port: u16,
    /// Which shards this worker serves. Only devices located in a shard it
    /// holds at the moment may connect.
    pub shards: ShardMode,
    /// The WebSocket address clients use to reach THIS worker. It is stored
    /// in the shard registry so the coordinator can tell clients where to go,
    /// and in pool mode it is also the worker's name in the pool, so it must
    /// be different for every worker. `{hostname}` in `WORKER_PUBLIC_URL` is
    /// replaced with `HOSTNAME` (the pod name in Kubernetes).
    pub public_url: String,
    /// How long the shard lease lasts without being refreshed.
    pub lease_ttl_secs: u64,
    /// Limit on new WebSocket connections per client address.
    pub connect_limit: Limit,
    pub rate_limit_disabled: bool,
    pub trust_proxy_headers: bool,
    /// Keys for the worker's operator endpoints (`/admin/...`).
    pub operator_keys: ApiKeys,
    pub log_json: bool,
    /// Must match the coordinator's setting (both create the stream).
    pub alert_stream_max_age_secs: u64,
    /// `NATS_STREAM_REPLICAS`: how many NATS servers keep the alert stream.
    pub nats_stream_replicas: usize,
    /// `STARTUP_WAIT_SECS`: how long to wait at startup for dependencies that
    /// are not reachable yet. 0 tries each of them once.
    pub startup_wait_secs: u64,
    /// At most this many missed alerts are replayed to a reconnecting device.
    pub replay_max_alerts: usize,
    /// Identifies this process in the presence records and in telemetry.
    pub instance_id: String,
}

fn cfg_err(msg: impl Into<String>) -> AppError {
    AppError::Config(msg.into())
}

/// Settings that can be given as a file instead of a value: set
/// `NAME_FILE=/run/secrets/name` and the file's content is used as `NAME`.
/// A file does not show up in `docker inspect` or in the process environment,
/// which is why Docker secrets use this form.
const SECRET_NAMES: &[&str] = &["REDIS_URL", "NATS_URL", "OPERATOR_API_KEYS"];

fn read_secret_file(path: &str) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}

/// Resolves the `NAME_FILE` settings of `SECRET_NAMES`: each non-empty
/// `NAME_FILE` is read and its trimmed content becomes the value of `NAME`.
/// Setting both `NAME` and `NAME_FILE` is an error, so a stale plain value can
/// never silently win over the file (or the other way round). Errors name the
/// variable and the path, never the content.
fn secrets_from_files(
    get: &dyn Fn(&str) -> Option<String>,
    read: &dyn Fn(&str) -> std::io::Result<String>,
) -> Result<std::collections::HashMap<String, String>, AppError> {
    let mut found = std::collections::HashMap::new();
    for name in SECRET_NAMES {
        let file_var = format!("{name}_FILE");
        let Some(path) = get(&file_var).filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        if get(name).is_some_and(|v| !v.trim().is_empty()) {
            return Err(cfg_err(format!(
                "set either {name} or {file_var}, not both"
            )));
        }
        let path = path.trim();
        let content =
            read(path).map_err(|e| cfg_err(format!("{file_var}: cannot read '{path}': {e}")))?;
        let value = content.trim_start_matches('\u{feff}').trim().to_string();
        if value.is_empty() {
            return Err(cfg_err(format!("{file_var}: '{path}' is empty")));
        }
        found.insert(name.to_string(), value);
    }
    Ok(found)
}

fn required(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Result<String, AppError> {
    get(name)
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| cfg_err(format!("{name} not set")))
}

fn parse_or<T: std::str::FromStr>(
    get: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: T,
) -> Result<T, AppError> {
    match get(name).filter(|v| !v.trim().is_empty()) {
        None => Ok(default),
        Some(raw) => raw
            .trim()
            .parse::<T>()
            .map_err(|_| cfg_err(format!("{name} has an invalid value: '{raw}'"))),
    }
}

fn parse_bool(
    get: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: bool,
) -> Result<bool, AppError> {
    match get(name).filter(|v| !v.trim().is_empty()) {
        None => Ok(default),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" => Ok(false),
            _ => Err(cfg_err(format!(
                "{name} must be true or false, got '{raw}'"
            ))),
        },
    }
}

/// Parses `tkrt,tkrw,...` into validated, deduplicated geohash prefixes.
pub fn parse_prefixes(raw: &str) -> Result<Vec<String>, AppError> {
    let mut out: Vec<String> = Vec::new();
    for item in raw.split(',') {
        let prefix = item.trim().to_ascii_lowercase();
        if prefix.is_empty() {
            continue;
        }
        if prefix.len() != SHARD_PREFIX_LENGTH
            || !prefix.chars().all(|c| GEOHASH_ALPHABET.contains(c))
        {
            return Err(cfg_err(format!(
                "'{item}' is not a valid shard prefix: expected {SHARD_PREFIX_LENGTH} geohash \
                 characters (0-9 and b-z without a, i, l, o)"
            )));
        }
        if !out.contains(&prefix) {
            out.push(prefix);
        }
    }
    if out.is_empty() {
        return Err(cfg_err(
            "FANOUT_WORKER_SHARD_PREFIXES must list at least one prefix",
        ));
    }
    Ok(out)
}

impl Config {
    pub fn from_env() -> Result<Self, AppError> {
        dotenvy::dotenv().ok(); // fine if .env is absent, e.g. in prod with real env vars
        let env = |name: &str| std::env::var(name).ok();
        // NAME_FILE settings (Docker secrets) are read first; see SECRET_NAMES.
        let files = secrets_from_files(&env, &read_secret_file)?;
        Self::from_lookup(&|name| files.get(name).cloned().or_else(|| env(name)))
    }

    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self, AppError> {
        let production = match get("PULSEGRID_ENV")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            None | Some("") | Some("dev") | Some("development") => false,
            Some("prod") | Some("production") => true,
            Some(other) => {
                return Err(cfg_err(format!(
                    "PULSEGRID_ENV must be 'dev' or 'production', got '{other}'"
                )))
            }
        };

        let port = parse_or(get, "FANOUT_WORKER_PORT", 8081u16)?;
        let fixed = get("FANOUT_WORKER_SHARD_PREFIXES").filter(|v| !v.trim().is_empty());
        let pool = get("FANOUT_WORKER_SHARD_POOL").filter(|v| !v.trim().is_empty());
        let shards = match (fixed, pool) {
            (Some(fixed), None) => ShardMode::Fixed(parse_prefixes(&fixed)?),
            (None, Some(pool)) => {
                let name = get("FANOUT_WORKER_POOL_NAME")
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "default".to_string());
                if !is_valid_pool_name(&name) {
                    return Err(cfg_err(format!(
                        "FANOUT_WORKER_POOL_NAME must be 1-32 lowercase letters, digits or -, \
                         got '{name}'"
                    )));
                }
                ShardMode::Pool {
                    name,
                    shards: domain::assignment::expand_pool(&pool)?,
                }
            }
            (Some(_), Some(_)) => {
                return Err(cfg_err(
                    "set either FANOUT_WORKER_SHARD_PREFIXES (fixed shards) or \
                     FANOUT_WORKER_SHARD_POOL (shared shards), not both",
                ))
            }
            (None, None) => {
                return Err(cfg_err(
                    "FANOUT_WORKER_SHARD_PREFIXES or FANOUT_WORKER_SHARD_POOL not set",
                ))
            }
        };

        let public_url = get("WORKER_PUBLIC_URL")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| format!("ws://localhost:{port}"));
        let mut public_url = public_url.trim().trim_end_matches('/').to_string();
        if public_url.contains("{hostname}") {
            let host = get("HOSTNAME")
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| {
                    !h.is_empty()
                        && h.chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
                })
                .ok_or_else(|| {
                    cfg_err("WORKER_PUBLIC_URL uses {hostname}, but HOSTNAME is not set or is not a host name")
                })?;
            public_url = public_url.replace("{hostname}", &host);
        }
        if !(public_url.starts_with("ws://") || public_url.starts_with("wss://")) {
            return Err(cfg_err(format!(
                "WORKER_PUBLIC_URL must start with ws:// or wss://, got '{public_url}'"
            )));
        }

        let lease_ttl_secs = parse_or(get, "SHARD_LEASE_TTL_SECS", 30u64)?;
        if lease_ttl_secs < 3 {
            return Err(cfg_err("SHARD_LEASE_TTL_SECS must be at least 3"));
        }

        let per_sec = parse_or(get, "WS_CONNECT_RATE_PER_SEC", 50u32)?;
        let burst = parse_or(get, "WS_CONNECT_BURST", 100u32)?;
        if !(1..=10_000).contains(&per_sec) || burst == 0 {
            return Err(cfg_err(
                "WS_CONNECT_RATE_PER_SEC must be 1-10000 and WS_CONNECT_BURST at least 1",
            ));
        }

        let operator_keys =
            ApiKeys::from_csv(&get("OPERATOR_API_KEYS").unwrap_or_default(), production)?;

        let log_json = match get("LOG_FORMAT")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            None | Some("") | Some("pretty") => false,
            Some("json") => true,
            Some(other) => {
                return Err(cfg_err(format!(
                    "LOG_FORMAT must be 'pretty' or 'json', got '{other}'"
                )))
            }
        };

        let alert_stream_max_age_secs = parse_or(get, "ALERT_STREAM_MAX_AGE_SECS", 3600u64)?;
        if alert_stream_max_age_secs == 0 {
            return Err(cfg_err("ALERT_STREAM_MAX_AGE_SECS must be at least 1"));
        }
        let nats_stream_replicas = parse_or(get, "NATS_STREAM_REPLICAS", 1usize)?;
        if !(1..=infra::nats::MAX_STREAM_REPLICAS).contains(&nats_stream_replicas) {
            return Err(cfg_err("NATS_STREAM_REPLICAS must be between 1 and 5"));
        }
        let startup_wait_secs =
            parse_or(get, "STARTUP_WAIT_SECS", infra::startup::DEFAULT_WAIT_SECS)?;
        if startup_wait_secs > infra::startup::MAX_WAIT_SECS {
            return Err(cfg_err("STARTUP_WAIT_SECS must be at most 3600"));
        }
        let replay_max_alerts = parse_or(get, "REPLAY_MAX_ALERTS", 50usize)?;
        if !(1..=500).contains(&replay_max_alerts) {
            return Err(cfg_err("REPLAY_MAX_ALERTS must be between 1 and 500"));
        }

        Ok(Self {
            production,
            redis_url: required(get, "REDIS_URL")?,
            nats_url: required(get, "NATS_URL")?,
            port,
            shards,
            public_url,
            lease_ttl_secs,
            connect_limit: Limit { per_sec, burst },
            rate_limit_disabled: parse_bool(get, "RATE_LIMIT_DISABLED", false)?,
            trust_proxy_headers: parse_bool(get, "TRUST_PROXY_HEADERS", false)?,
            operator_keys,
            log_json,
            alert_stream_max_age_secs,
            nats_stream_replicas,
            startup_wait_secs,
            replay_max_alerts,
            instance_id: Uuid::new_v4().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("REDIS_URL", "redis://h"),
            ("NATS_URL", "nats://h"),
            ("FANOUT_WORKER_SHARD_PREFIXES", "tkrt,tkrw"),
        ])
    }

    fn load(vars: &HashMap<&str, &str>) -> Result<Config, AppError> {
        Config::from_lookup(&|k| vars.get(k).map(|v| v.to_string()))
    }

    #[test]
    fn defaults() {
        let c = load(&base()).unwrap();
        assert_eq!(c.port, 8081);
        assert_eq!(
            c.shards,
            ShardMode::Fixed(vec!["tkrt".into(), "tkrw".into()])
        );
        assert_eq!(c.public_url, "ws://localhost:8081");
        assert_eq!(c.lease_ttl_secs, 30);
        assert_eq!(
            c.connect_limit,
            Limit {
                per_sec: 50,
                burst: 100
            }
        );
        assert!(!c.rate_limit_disabled && !c.production && !c.log_json);
        assert_eq!(c.replay_max_alerts, 50);
        assert!(c.operator_keys.is_empty());
        assert!(!c.instance_id.is_empty());
    }

    #[test]
    fn prefixes_are_validated_normalised_and_deduplicated() {
        assert_eq!(
            parse_prefixes(" TKRT , tkrw,tkrt ,, ").unwrap(),
            ["tkrt", "tkrw"]
        );
        for bad in [
            "", " , ", "tkr", "tkrtt", "tkra", "tkr!", "tkri", "tkrl", "tkro",
        ] {
            assert!(parse_prefixes(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn public_url_is_checked_and_trimmed() {
        let mut v = base();
        v.insert("WORKER_PUBLIC_URL", "wss://ws.example.com/");
        assert_eq!(load(&v).unwrap().public_url, "wss://ws.example.com");
        v.insert("WORKER_PUBLIC_URL", "http://nope");
        assert!(load(&v).is_err());
        let mut p = base();
        p.insert("FANOUT_WORKER_PORT", "9100");
        assert_eq!(load(&p).unwrap().public_url, "ws://localhost:9100");
    }

    #[test]
    fn invalid_values_are_rejected() {
        for (key, value) in [
            ("FANOUT_WORKER_PORT", "70000"),
            ("SHARD_LEASE_TTL_SECS", "2"),
            ("WS_CONNECT_RATE_PER_SEC", "0"),
            ("WS_CONNECT_BURST", "0"),
            ("REPLAY_MAX_ALERTS", "0"),
            ("REPLAY_MAX_ALERTS", "501"),
            ("PULSEGRID_ENV", "qa"),
            ("LOG_FORMAT", "xml"),
            ("RATE_LIMIT_DISABLED", "perhaps"),
            ("ALERT_STREAM_MAX_AGE_SECS", "0"),
            ("NATS_STREAM_REPLICAS", "0"),
            ("NATS_STREAM_REPLICAS", "6"),
            ("STARTUP_WAIT_SECS", "3601"),
            ("STARTUP_WAIT_SECS", "-1"),
        ] {
            let mut v = base();
            v.insert(key, value);
            assert!(load(&v).is_err(), "{key}={value} should be rejected");
        }
        for name in ["REDIS_URL", "NATS_URL", "FANOUT_WORKER_SHARD_PREFIXES"] {
            let mut v = base();
            v.remove(name);
            assert!(load(&v).err().unwrap().to_string().contains(name));
        }
    }

    #[test]
    fn a_pool_is_an_alternative_to_fixed_shards() {
        let mut v = base();
        v.remove("FANOUT_WORKER_SHARD_PREFIXES");
        v.insert("FANOUT_WORKER_SHARD_POOL", "tkr, tkst");
        let c = load(&v).unwrap();
        assert_eq!(c.shards.pool_name(), Some("default"));
        assert_eq!(c.shards.shards().len(), 33);

        v.insert("FANOUT_WORKER_POOL_NAME", "karachi-1");
        assert_eq!(load(&v).unwrap().shards.pool_name(), Some("karachi-1"));
        let long = "x".repeat(33);
        for bad in ["Karachi", "a b", long.as_str()] {
            v.insert("FANOUT_WORKER_POOL_NAME", bad);
            assert!(load(&v).is_err(), "{bad:?}");
        }
        v.remove("FANOUT_WORKER_POOL_NAME");

        v.insert("FANOUT_WORKER_SHARD_PREFIXES", "tkrt");
        assert!(load(&v).err().unwrap().to_string().contains("not both"));
        v.remove("FANOUT_WORKER_SHARD_PREFIXES");
        v.insert("FANOUT_WORKER_SHARD_POOL", "tkra");
        assert!(load(&v).is_err());
    }

    #[test]
    fn the_public_url_may_name_the_host() {
        let mut v = base();
        v.insert("WORKER_PUBLIC_URL", "ws://{hostname}.pg-workers:8081");
        assert!(load(&v).is_err(), "HOSTNAME is required then");
        v.insert("HOSTNAME", "PG-Pool-2");
        assert_eq!(
            load(&v).unwrap().public_url,
            "ws://pg-pool-2.pg-workers:8081"
        );
        v.insert("HOSTNAME", "bad/host");
        assert!(load(&v).is_err());
    }

    #[test]
    fn production_needs_a_strong_operator_key() {
        let mut v = base();
        v.insert("PULSEGRID_ENV", "production");
        assert!(load(&v).is_err());
        let key = "k".repeat(40);
        v.insert("OPERATOR_API_KEYS", &key);
        let c = load(&v).unwrap();
        assert!(c.production && c.operator_keys.verify(&key));
    }

    fn file_secrets(
        vars: &HashMap<&str, &str>,
        contents: &HashMap<&str, &str>,
    ) -> Result<HashMap<String, String>, AppError> {
        secrets_from_files(&|k| vars.get(k).map(|v| v.to_string()), &|path| {
            contents
                .get(path)
                .map(|c| c.to_string())
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
        })
    }

    #[test]
    fn a_secret_file_is_read_trimmed_and_used_as_the_value() {
        let mut v = base();
        v.remove("OPERATOR_API_KEYS");
        v.insert("OPERATOR_API_KEYS_FILE", "/run/secrets/s");
        let contents = HashMap::from([("/run/secrets/s", "\u{feff}  file-operator-key\r\n")]);
        let found = file_secrets(&v, &contents).unwrap();
        assert_eq!(
            found.get("OPERATOR_API_KEYS").map(String::as_str),
            Some("file-operator-key")
        );
        let c = Config::from_lookup(&|k| {
            found
                .get(k)
                .cloned()
                .or_else(|| v.get(k).map(|x| x.to_string()))
        })
        .unwrap();
        assert!(c.operator_keys.verify("file-operator-key"));
    }

    #[test]
    fn both_a_value_and_a_file_is_refused() {
        let mut v = base();
        v.insert("OPERATOR_API_KEYS", "plain");
        v.insert("OPERATOR_API_KEYS_FILE", "/run/secrets/s");
        let contents = HashMap::from([("/run/secrets/s", "from-file")]);
        let err = file_secrets(&v, &contents).unwrap_err().to_string();
        assert!(err.contains("OPERATOR_API_KEYS"), "{err}");
        assert!(err.contains("not both"), "{err}");
    }

    #[test]
    fn an_unreadable_or_empty_file_is_reported_by_name() {
        let mut v = base();
        v.remove("OPERATOR_API_KEYS");
        v.insert("OPERATOR_API_KEYS_FILE", "/run/secrets/missing");
        let err = file_secrets(&v, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("OPERATOR_API_KEYS_FILE"), "{err}");
        assert!(err.contains("/run/secrets/missing"), "{err}");

        v.insert("OPERATOR_API_KEYS_FILE", "/run/secrets/blank");
        let contents = HashMap::from([("/run/secrets/blank", " \r\n")]);
        let err = file_secrets(&v, &contents).unwrap_err().to_string();
        assert!(err.contains("is empty"), "{err}");
    }

    #[test]
    fn an_empty_file_variable_and_unrelated_names_are_ignored() {
        let mut v = base();
        v.insert("OPERATOR_API_KEYS_FILE", "  ");
        v.insert("FANOUT_WORKER_PORT_FILE", "/run/secrets/s");
        let contents = HashMap::from([("/run/secrets/s", "x")]);
        assert!(file_secrets(&v, &contents).unwrap().is_empty());
    }
}
