//! Which worker of a pool should hold which shard.
//!
//! Every worker computes the assignment on its own from the same member list
//! (read from Redis), so they agree without talking to each other. The
//! method is rendezvous hashing: each shard goes to the member with the
//! highest score for the pair (member, shard). It has the two properties a
//! rebalance needs:
//!
//! - when a member joins, the only shards that move are the ones that move
//!   to it; when one leaves, only its own shards move;
//! - shards spread evenly over the members, with no table to keep in step.
//!
//! The leases in Redis still decide who holds a shard at any moment; the
//! assignment only says who should try to.

use crate::errors::AppError;
use crate::geo::SHARD_PREFIX_LENGTH;

/// The characters a geohash may contain.
pub const GEOHASH_ALPHABET: &str = "0123456789bcdefghjkmnpqrstuvwxyz";

/// The most shards one pool may serve. Each held shard is one NATS
/// subscription on its worker.
pub const MAX_POOL_SHARDS: usize = 1024;

/// A stable 64-bit score for (member, shard). FNV-1a over both, then a
/// splitmix64 finaliser so nearby inputs give unrelated scores. It must never
/// change between versions: workers on different versions would disagree.
pub fn score(member: &str, shard: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in member.bytes().chain([0u8]).chain(shard.bytes()) {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// The member that should hold `shard`, or None when there are no members.
/// Ties (practically impossible) go to the smaller member name, so every
/// worker breaks them the same way.
pub fn owner_of<'a>(shard: &str, members: &'a [String]) -> Option<&'a str> {
    members
        .iter()
        .map(|m| (score(m, shard), m.as_str()))
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(a.1)))
        .map(|(_, m)| m)
}

/// The shards of `pool` that `member` should hold, in pool order.
pub fn shards_for<'a>(member: &str, pool: &'a [String], members: &[String]) -> Vec<&'a str> {
    pool.iter()
        .filter(|shard| owner_of(shard, members) == Some(member))
        .map(String::as_str)
        .collect()
}

/// Parses `FANOUT_WORKER_SHARD_POOL`: comma-separated geohash prefixes of 1
/// to 4 characters. A 4-character entry is one shard; a shorter one stands
/// for every shard under it (`tkr` is the 32 shards `tkr0` to `tkrz`).
/// The result is sorted and has no duplicates.
pub fn expand_pool(raw: &str) -> Result<Vec<String>, AppError> {
    let mut out: Vec<String> = Vec::new();
    for item in raw.split(',') {
        let prefix = item.trim().to_ascii_lowercase();
        if prefix.is_empty() {
            continue;
        }
        if prefix.len() > SHARD_PREFIX_LENGTH
            || !prefix.chars().all(|c| GEOHASH_ALPHABET.contains(c))
        {
            return Err(AppError::Config(format!(
                "'{}' is not a valid shard pool entry: expected 1 to {SHARD_PREFIX_LENGTH} geohash \
                 characters (0-9 and b-z without a, i, l, o)",
                item.trim()
            )));
        }
        let missing = SHARD_PREFIX_LENGTH - prefix.len();
        let count = 32usize.pow(missing as u32);
        if out.len() + count > MAX_POOL_SHARDS {
            return Err(AppError::Config(format!(
                "the shard pool would have more than {MAX_POOL_SHARDS} shards; \
                 use longer prefixes"
            )));
        }
        let mut level = vec![prefix];
        for _ in 0..missing {
            level = level
                .iter()
                .flat_map(|p| GEOHASH_ALPHABET.chars().map(move |c| format!("{p}{c}")))
                .collect();
        }
        out.extend(level);
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err(AppError::Config(
            "FANOUT_WORKER_SHARD_POOL must list at least one prefix".into(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("ws://worker-{i}:8081")).collect()
    }

    #[test]
    fn scores_are_fixed_forever() {
        // Workers of different versions must agree, so these never change.
        assert_eq!(score("a", "tkrt"), score("a", "tkrt"));
        assert_ne!(score("a", "tkrt"), score("b", "tkrt"));
        assert_ne!(score("a", "tkrt"), score("a", "tkrw"));
        assert_ne!(score("ab", "c"), score("a", "bc"));
        assert_eq!(score("ws://worker-0:8081", "tkrt"), 0x11b0_6a27_341f_02b2);
    }

    #[test]
    fn no_members_means_no_owner() {
        assert_eq!(owner_of("tkrt", &[]), None);
        assert!(shards_for("a", &["tkrt".into()], &[]).is_empty());
    }

    #[test]
    fn every_shard_has_exactly_one_owner() {
        let pool = expand_pool("tkr").unwrap();
        let members = names(3);
        let mut total = 0;
        for m in &members {
            total += shards_for(m, &pool, &members).len();
        }
        assert_eq!(total, pool.len());
    }

    #[test]
    fn shards_spread_evenly() {
        let pool = expand_pool("tk").unwrap(); // 1024 shards
        let members = names(4);
        for m in &members {
            let n = shards_for(m, &pool, &members).len();
            // 256 each on average; allow generous slack.
            assert!((200..=312).contains(&n), "{m} got {n} of {}", pool.len());
        }
    }

    #[test]
    fn a_new_member_only_takes_shards_and_never_shuffles_others() {
        let pool = expand_pool("tkr,tks").unwrap();
        let before = names(3);
        let mut after = before.clone();
        after.push("ws://worker-new:8081".into());
        for shard in &pool {
            let old = owner_of(shard, &before).unwrap();
            let new = owner_of(shard, &after).unwrap();
            assert!(
                new == old || new == "ws://worker-new:8081",
                "{shard} moved {old} -> {new}"
            );
        }
    }

    #[test]
    fn pools_expand_and_are_checked() {
        assert_eq!(expand_pool("tkrt, TKRW,tkrt").unwrap(), ["tkrt", "tkrw"]);
        let three = expand_pool("tkr").unwrap();
        assert_eq!(three.len(), 32);
        assert_eq!(three.first().unwrap(), "tkr0");
        assert_eq!(three.last().unwrap(), "tkrz");
        assert_eq!(expand_pool("tk").unwrap().len(), 1024);
        assert!(expand_pool("t").is_err()); // 32768 shards: too many
        assert!(expand_pool("tk,tj").is_err());
        assert!(expand_pool("tkra").is_err()); // 'a' is not geohash
        assert!(expand_pool("tkrtt").is_err());
        assert!(expand_pool(" , ").is_err());
    }
}
