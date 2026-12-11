//! Which shards this worker holds, and how it comes to hold them.
//!
//! Two modes (see [`ShardMode`]):
//!
//! - **Fixed**: the shards in `FANOUT_WORKER_SHARD_PREFIXES`, claimed once
//!   at startup by [`ShardLease`] and held until the process stops.
//! - **Pool**: the shards in `FANOUT_WORKER_SHARD_POOL`, shared out among the
//!   live members of the pool by [`ShardPool`]. Every member computes the
//!   same assignment ([`domain::assignment`]) from the member list in Redis,
//!   claims the shards that are now its own and hands over the ones that are
//!   not. A lease still decides who holds a shard at any moment, so two
//!   workers never serve the same shard, even while their views differ.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use domain::{assignment, ServerMessage};
use futures_util::StreamExt;
use infra::{ShardRegistry, WorkerPoolRegistry};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::config::ShardMode;
use crate::lease::ShardLease;
use crate::WorkerState;

/// How long a worker waits for a new shard subscription to be live before it
/// claims the shard anyway (and lets the next round try again if it failed).
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The shards this worker holds right now. Only devices of these shards may
/// connect; the set changes as a pool rebalances.
#[derive(Clone, Default)]
pub struct HeldShards {
    inner: Arc<RwLock<HashSet<String>>>,
}

impl HeldShards {
    pub fn new(shards: impl IntoIterator<Item = String>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(shards.into_iter().collect())),
        }
    }

    pub fn contains(&self, shard: &str) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(shard)
    }

    pub fn len(&self) -> usize {
        self.inner.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The held shards, sorted.
    pub fn snapshot(&self) -> Vec<String> {
        let set = self.inner.read().unwrap_or_else(|e| e.into_inner());
        set.iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    fn insert(&self, shard: &str) {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(shard.to_string());
    }

    fn remove(&self, shard: &str) -> bool {
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(shard)
    }
}

/// One NATS subscription task per held shard.
#[derive(Clone, Default)]
pub struct Subscriptions {
    tasks: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
}

impl Subscriptions {
    /// Starts the subscription for `shard` unless it is running. Resolves
    /// once it is live, or after [`SUBSCRIBE_TIMEOUT`].
    pub async fn start(&self, state: &WorkerState, shard: &str) {
        let (tx, rx) = oneshot::channel();
        {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if tasks.contains_key(shard) {
                return;
            }
            let handle = tokio::spawn(crate::subscriber::run_shard(
                state.clone(),
                shard.to_string(),
                Some(tx),
            ));
            tasks.insert(shard.to_string(), handle);
        }
        let _ = tokio::time::timeout(SUBSCRIBE_TIMEOUT, rx).await;
    }

    /// Stops the subscription for `shard`, if there is one.
    pub fn stop(&self, shard: &str) {
        if let Some(task) = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(shard)
        {
            task.abort();
        }
    }

    pub fn stop_all(&self) {
        for (_, task) in self.tasks.lock().unwrap_or_else(|e| e.into_inner()).drain() {
            task.abort();
        }
    }
}

/// How this worker came to hold its shards.
#[derive(Clone)]
pub enum Ownership {
    Fixed(ShardLease),
    Pool(Arc<ShardPool>),
}

impl Ownership {
    pub fn new(
        mode: &ShardMode,
        registry: ShardRegistry,
        pools: WorkerPoolRegistry,
        url: &str,
        ttl_secs: u64,
    ) -> Self {
        match mode {
            ShardMode::Fixed(shards) => Ownership::Fixed(ShardLease::new(
                registry,
                shards.clone(),
                url.to_string(),
                ttl_secs,
            )),
            ShardMode::Pool { name, shards } => Ownership::Pool(Arc::new(ShardPool {
                registry,
                pools,
                name: name.clone(),
                me: url.to_string(),
                shards: shards.clone(),
                ttl_secs,
                healthy: AtomicBool::new(false),
                settled: AtomicBool::new(false),
                members: AtomicUsize::new(0),
                turn: tokio::sync::Mutex::new(false),
            })),
        }
    }

    /// For `/ready`: fixed mode holds every lease; pool mode has a fresh
    /// member list and holds every shard assigned to it.
    pub fn is_healthy(&self) -> bool {
        match self {
            Ownership::Fixed(lease) => lease.is_healthy(),
            Ownership::Pool(pool) => {
                pool.healthy.load(Ordering::Relaxed) && pool.settled.load(Ordering::Relaxed)
            }
        }
    }

    /// At the start of a shutdown, a pool member leaves the pool: its devices
    /// are told their shard moved and the other members take over at once.
    /// Does nothing with fixed shards, whose leases are released by
    /// `release_all` once the refresher has stopped.
    pub async fn leave_pool(&self, state: &WorkerState) {
        if let Ownership::Pool(pool) = self {
            pool.leave(state).await;
        }
    }

    /// Gives every shard up at shutdown, so other workers can take them at
    /// once. A pool member also leaves the pool and tells the others.
    /// Call it after the background tasks are stopped.
    pub async fn release_all(&self, state: &WorkerState) {
        match self {
            Ownership::Fixed(lease) => lease.release_all().await,
            Ownership::Pool(pool) => pool.leave(state).await,
        }
    }
}

/// A worker's membership of a pool, and the loop that keeps the shards it
/// holds in line with the assignment.
pub struct ShardPool {
    registry: ShardRegistry,
    pools: WorkerPoolRegistry,
    name: String,
    /// This worker's public URL: its name in the pool and its lease value.
    me: String,
    shards: Vec<String>,
    ttl_secs: u64,
    healthy: AtomicBool,
    settled: AtomicBool,
    members: AtomicUsize,
    /// Held for each round and for leaving, so they never overlap. True once
    /// the worker has left: no round may run after that, or it would join
    /// the pool again.
    turn: tokio::sync::Mutex<bool>,
}

/// What one rebalancing round did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Round {
    pub members: usize,
    pub claimed: Vec<String>,
    pub released: Vec<String>,
    pub lost: Vec<String>,
    /// Shards assigned to this worker that another worker still holds.
    pub waiting: Vec<String>,
}

impl ShardPool {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    pub fn member_count(&self) -> usize {
        self.members.load(Ordering::Relaxed)
    }

    fn subject(&self) -> String {
        format!("pool.{}.changed", self.name)
    }

    /// Asks the other members to run a round now rather than at their next
    /// tick, so a shard that was just let go is taken over at once.
    async fn nudge(&self, state: &WorkerState) {
        if let Err(e) = state.nats.publish(self.subject(), "".into()).await {
            tracing::debug!(error = ?e, "could not nudge the pool");
        }
    }

    /// One round: renew membership, work out which shards are this
    /// worker's, let go of the others and claim the missing ones.
    pub async fn rebalance(&self, state: &WorkerState) -> Round {
        let left = self.turn.lock().await;
        let mut round = Round::default();
        if *left {
            return round;
        }
        let members = match self
            .pools
            .heartbeat(&self.name, &self.me, self.ttl_secs)
            .await
        {
            Ok(members) => members,
            Err(e) => {
                // Without a member list nothing is moved; the leases below
                // keep what is held for as long as Redis allows.
                tracing::warn!(error = ?e, pool = %self.name, "pool heartbeat failed");
                self.healthy.store(false, Ordering::Relaxed);
                self.renew_held(state, &mut round).await;
                return round;
            }
        };
        round.members = members.len();
        self.members.store(members.len(), Ordering::Relaxed);
        let mine: HashSet<&str> = assignment::shards_for(&self.me, &self.shards, &members)
            .into_iter()
            .collect();

        let mut errors = false;
        for shard in state.held.snapshot() {
            if !mine.contains(shard.as_str()) {
                self.hand_over(state, &shard).await;
                round.released.push(shard);
                continue;
            }
            match self
                .registry
                .claim_shard(&shard, &self.me, self.ttl_secs)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    drop_shard(state, &shard);
                    round.lost.push(shard);
                }
                Err(e) => {
                    errors = true;
                    tracing::warn!(shard = %shard, error = ?e, "could not renew the shard lease");
                }
            }
        }

        let mut wanted: Vec<&str> = mine
            .into_iter()
            .filter(|s| !state.held.contains(s))
            .collect();
        wanted.sort_unstable();
        for shard in wanted {
            // Subscribe first, so no alert is missed between the claim and
            // the first device connecting.
            state.subscriptions.start(state, shard).await;
            match self
                .registry
                .claim_shard(shard, &self.me, self.ttl_secs)
                .await
            {
                Ok(true) => {
                    state.held.insert(shard);
                    round.claimed.push(shard.to_string());
                }
                Ok(false) => {
                    state.subscriptions.stop(shard);
                    round.waiting.push(shard.to_string());
                }
                Err(e) => {
                    state.subscriptions.stop(shard);
                    errors = true;
                    round.waiting.push(shard.to_string());
                    tracing::warn!(shard = %shard, error = ?e, "could not claim the shard lease");
                }
            }
        }

        self.healthy.store(!errors, Ordering::Relaxed);
        self.settled
            .store(round.waiting.is_empty(), Ordering::Relaxed);
        self.record(state, &round);
        if !round.released.is_empty() {
            self.nudge(state).await;
        }
        round
    }

    async fn renew_held(&self, state: &WorkerState, round: &mut Round) {
        for shard in state.held.snapshot() {
            if let Ok(false) = self
                .registry
                .claim_shard(&shard, &self.me, self.ttl_secs)
                .await
            {
                drop_shard(state, &shard);
                round.lost.push(shard);
            }
        }
        self.record(state, round);
    }

    fn record(&self, state: &WorkerState, round: &Round) {
        let m = &state.metrics;
        m.pool_members
            .with(&[&self.name])
            .set(self.member_count() as i64);
        m.pool_shards_held
            .with(&[&self.name])
            .set(state.held.len() as i64);
        m.shard_handoffs.add("claimed", round.claimed.len() as u64);
        m.shard_handoffs
            .add("released", round.released.len() as u64);
        m.shard_handoffs.add("lost", round.lost.len() as u64);
        if !(round.claimed.is_empty() && round.released.is_empty() && round.lost.is_empty()) {
            tracing::info!(
                pool = %self.name,
                members = round.members,
                held = state.held.len(),
                claimed = ?round.claimed,
                released = ?round.released,
                lost = ?round.lost,
                waiting = ?round.waiting,
                "pool rebalanced"
            );
        }
        for shard in &round.lost {
            tracing::error!(shard = %shard, "LOST the lease: another worker holds this shard now");
        }
    }

    /// Lets go of a shard that is now another member's: no new connections,
    /// no more alerts, its devices told to reconnect, then the lease freed.
    async fn hand_over(&self, state: &WorkerState, shard: &str) {
        drop_shard(state, shard);
        if let Err(e) = self.registry.release_shard(shard, &self.me).await {
            tracing::warn!(shard = %shard, error = ?e, "could not release the shard lease; it will expire");
        }
    }

    /// Runs rounds for as long as the process lives: three per lease TTL,
    /// and at once whenever another member joins, leaves or lets a shard go.
    pub fn spawn(self: &Arc<Self>, state: &WorkerState) -> JoinHandle<()> {
        let pool = self.clone();
        let state = state.clone();
        tokio::spawn(async move {
            state
                .metrics
                .pool_shards
                .with(&[&pool.name])
                .set(pool.shards.len() as i64);
            let mut nudges = match state.nats.subscribe(pool.subject()).await {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!(error = ?e, "could not subscribe to pool changes; rebalancing on the timer only");
                    None
                }
            };
            pool.rebalance(&state).await;
            // Joining changes everyone's assignment.
            pool.nudge(&state).await;
            let mut ticker = tokio::time::interval(Duration::from_secs((pool.ttl_secs / 3).max(1)));
            ticker.tick().await;
            loop {
                let nudged = async {
                    match nudges.as_mut() {
                        Some(s) => s.next().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = ticker.tick() => {}
                    msg = nudged => {
                        if msg.is_none() {
                            nudges = None;
                        }
                    }
                }
                pool.rebalance(&state).await;
            }
        })
    }

    async fn leave(&self, state: &WorkerState) {
        let mut left = self.turn.lock().await;
        if *left {
            return;
        }
        *left = true;
        self.healthy.store(false, Ordering::Relaxed);
        if let Err(e) = self.pools.leave(&self.name, &self.me).await {
            tracing::warn!(error = ?e, "could not leave the pool; it will expire");
        }
        for shard in state.held.snapshot() {
            self.hand_over(state, &shard).await;
        }
        self.nudge(state).await;
    }
}

/// Stops serving a shard: new connections are refused (the coordinator's
/// lookup then points at the new holder), its subscription stops and its
/// devices are told the shard moved and are disconnected, so they ask for a
/// new ticket and replay what they missed.
fn drop_shard(state: &WorkerState, shard: &str) {
    state.held.remove(shard);
    state.subscriptions.stop(shard);
    let moved = ServerMessage::ShardMoved {
        shard_prefix: shard.to_string(),
    }
    .to_json();
    let closed = state.registry.close_shard(shard, &moved);
    if closed > 0 {
        tracing::info!(shard = %shard, devices = closed, "shard handed over; its devices were told to reconnect");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_shards_track_membership() {
        let held = HeldShards::new(["tkrw".to_string()]);
        held.insert("tkrt");
        assert!(held.contains("tkrt") && held.contains("tkrw"));
        assert_eq!(held.snapshot(), ["tkrt", "tkrw"]);
        assert!(held.remove("tkrw"));
        assert!(!held.remove("tkrw"));
        assert_eq!(held.len(), 1);
        assert!(!held.is_empty());
    }
}
