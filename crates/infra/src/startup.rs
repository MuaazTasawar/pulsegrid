//! Waiting for Postgres, Redis and NATS when a service starts.
//!
//! Services and their dependencies are often started together (a new
//! cluster, a rebooted server). A service that exits because Redis is two
//! seconds late is restarted with a growing back-off, and looks broken while
//! nothing is. So each dependency is tried again until it answers or
//! `STARTUP_WAIT_SECS` is over. Only "not reachable yet" is waited for: a
//! refused password or an invalid setting does not get better with time and
//! fails at once.

use std::future::Future;
use std::time::Duration;

use async_nats::ConnectErrorKind;
use domain::AppError;
use sqlx::PgPool;
use tokio::time::Instant;

use crate::{db, nats, redis};

/// `STARTUP_WAIT_SECS` when it is not set. Below the two minutes the Helm
/// chart's startup probes allow.
pub const DEFAULT_WAIT_SECS: u64 = 60;
/// The largest accepted `STARTUP_WAIT_SECS`.
pub const MAX_WAIT_SECS: u64 = 3_600;

const FIRST_PAUSE: Duration = Duration::from_millis(250);
const LONGEST_PAUSE: Duration = Duration::from_secs(2);
/// How long one try may take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a try failed.
#[derive(Debug)]
pub enum Failure {
    /// The dependency does not answer, or not yet: worth another try.
    NotReady(AppError),
    /// Trying again cannot help (a refused login, an invalid URL).
    Fatal(AppError),
}

/// The time a starting service gives its dependencies, all together.
#[derive(Debug, Clone, Copy)]
pub struct StartupWait {
    budget: Duration,
    deadline: Instant,
}

impl StartupWait {
    /// The clock starts now. Zero means one try and no waiting.
    pub fn new(budget: Duration) -> Self {
        Self {
            budget,
            deadline: Instant::now() + budget,
        }
    }

    /// Runs `attempt` until it succeeds, fails for good, or the time is over.
    pub async fn until_ready<T, F, Fut>(&self, name: &str, mut attempt: F) -> Result<T, AppError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Failure>>,
    {
        let mut pause = FIRST_PAUSE;
        let mut waited = false;
        loop {
            let error = match attempt().await {
                Ok(value) => {
                    if waited {
                        tracing::info!(dependency = name, "the dependency is up; carrying on");
                    }
                    return Ok(value);
                }
                Err(Failure::Fatal(e)) => return Err(e),
                Err(Failure::NotReady(e)) => e,
            };
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(AppError::ServiceUnavailable(format!(
                    "{name} was not ready within {} s of starting: {error}",
                    self.budget.as_secs()
                )));
            }
            tracing::warn!(
                dependency = name,
                error = %error,
                seconds_left = left.as_secs(),
                "waiting for a dependency"
            );
            waited = true;
            tokio::time::sleep(pause.min(left)).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    /// Connects to Postgres (see [`db::connect`]).
    pub async fn postgres(&self, database_url: &str) -> Result<PgPool, AppError> {
        self.until_ready("postgres", || async {
            db::connect(database_url).await.map_err(|e| match e {
                AppError::ServiceUnavailable(_) => Failure::NotReady(e),
                _ => Failure::Fatal(e),
            })
        })
        .await
    }

    /// Builds the Redis pool and waits until the server answers.
    pub async fn redis(&self, redis_url: &str) -> Result<redis::Pool, AppError> {
        let pool = redis::build_pool(redis_url)?;
        self.until_ready("redis", || redis::startup_ping(&pool, ATTEMPT_TIMEOUT))
            .await?;
        Ok(pool)
    }

    /// Connects to NATS and makes sure the alert stream exists. A cluster
    /// answers before JetStream has elected its leader, so any stream error
    /// is tried again; its cause is in the log.
    pub async fn nats(
        &self,
        nats_url: &str,
        max_age: Duration,
        replicas: usize,
    ) -> Result<nats::Client, AppError> {
        let servers = nats::server_addrs(nats_url)?;
        let client = self
            .until_ready("nats", || async {
                async_nats::connect(servers.clone()).await.map_err(|e| {
                    let error = AppError::Messaging(e.to_string());
                    if nats_may_come_up(e.kind()) {
                        Failure::NotReady(error)
                    } else {
                        Failure::Fatal(error)
                    }
                })
            })
            .await?;
        self.until_ready("nats jetstream", || async {
            nats::ensure_alert_stream(&client, max_age, replicas)
                .await
                .map_err(Failure::NotReady)
        })
        .await?;
        Ok(client)
    }
}

fn nats_may_come_up(kind: ConnectErrorKind) -> bool {
    matches!(
        kind,
        ConnectErrorKind::Dns
            | ConnectErrorKind::TimedOut
            | ConnectErrorKind::Io
            | ConnectErrorKind::MaxReconnects
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn not_ready() -> Failure {
        Failure::NotReady(AppError::ServiceUnavailable("connection refused".into()))
    }

    #[tokio::test]
    async fn a_dependency_that_comes_up_late_is_waited_for() {
        let tries = Cell::new(0);
        let wait = StartupWait::new(Duration::from_secs(10));
        let value = wait
            .until_ready("redis", || async {
                tries.set(tries.get() + 1);
                if tries.get() < 3 {
                    Err(not_ready())
                } else {
                    Ok(7)
                }
            })
            .await
            .expect("the third try works");
        assert_eq!((value, tries.get()), (7, 3));
    }

    #[tokio::test]
    async fn a_failure_that_waiting_cannot_fix_is_not_tried_again() {
        let tries = Cell::new(0);
        let wait = StartupWait::new(Duration::from_secs(10));
        let result: Result<(), _> = wait
            .until_ready("redis", || async {
                tries.set(tries.get() + 1);
                Err(Failure::Fatal(AppError::Config("wrong password".into())))
            })
            .await;
        assert!(matches!(result, Err(AppError::Config(_))));
        assert_eq!(tries.get(), 1);
    }

    #[tokio::test]
    async fn waiting_ends_and_the_error_names_the_dependency_and_the_cause() {
        let wait = StartupWait::new(Duration::from_millis(600));
        let result: Result<(), _> = wait
            .until_ready("redis", || async { Err(not_ready()) })
            .await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains("redis"), "{message}");
        assert!(message.contains("connection refused"), "{message}");
    }

    #[tokio::test]
    async fn zero_means_one_try() {
        let tries = Cell::new(0);
        let wait = StartupWait::new(Duration::ZERO);
        let result: Result<(), _> = wait
            .until_ready("nats", || async {
                tries.set(tries.get() + 1);
                Err(not_ready())
            })
            .await;
        assert!(result.is_err());
        assert_eq!(tries.get(), 1);
    }

    #[test]
    fn a_refused_nats_login_is_not_waited_for() {
        assert!(nats_may_come_up(ConnectErrorKind::Io));
        assert!(nats_may_come_up(ConnectErrorKind::Dns));
        assert!(!nats_may_come_up(ConnectErrorKind::AuthorizationViolation));
        assert!(!nats_may_come_up(ConnectErrorKind::Authentication));
        assert!(!nats_may_come_up(ConnectErrorKind::ServerParse));
    }
}
