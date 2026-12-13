//! Highly available dependencies for the failover tests: a NATS cluster, a
//! Redis master with a replica watched by Sentinel, and a Postgres primary
//! with a streaming replica behind a switchable endpoint.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use testcontainers::core::{ExecCommand, IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{AbortHandle, JoinHandle};
use uuid::Uuid;

use super::free_host_port;

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", &Uuid::new_v4().simple().to_string()[..12])
}

// ------------------------------------------------------------------- NATS

/// A NATS cluster with JetStream on every server. Clients get every
/// server's address; the servers do not advertise their in-network
/// addresses, which a client outside Docker could not reach.
pub struct NatsCluster {
    nodes: Vec<ContainerAsync<GenericImage>>,
    names: Vec<String>,
    /// `NATS_URL` for the services: every server, comma-separated.
    pub url: String,
}

impl NatsCluster {
    pub async fn start(size: usize) -> Self {
        let network = unique("pg-nats");
        let names: Vec<String> = (0..size).map(|i| format!("{network}-n{i}")).collect();
        let routes = names
            .iter()
            .map(|n| format!("nats://{n}:6222"))
            .collect::<Vec<_>>()
            .join(",");
        let mut nodes = Vec::new();
        let mut urls = Vec::new();
        for name in &names {
            let port = free_host_port();
            let node = GenericImage::new("nats", "2.10.14")
                .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
                .with_mapped_port(port, 4222.tcp())
                .with_network(&network)
                .with_container_name(name)
                .with_cmd([
                    "-js",
                    "-sd",
                    "/tmp/jetstream",
                    "--server_name",
                    name,
                    "--cluster_name",
                    "pulsegrid",
                    "--cluster",
                    "nats://0.0.0.0:6222",
                    "--routes",
                    &routes,
                    "--no_advertise",
                ])
                .start()
                .await
                .expect("start a NATS cluster node (is Docker running?)");
            nodes.push(node);
            urls.push(format!("nats://127.0.0.1:{port}"));
        }
        let cluster = Self {
            nodes,
            names,
            url: urls.join(","),
        };
        cluster.wait_for_jetstream(size).await;
        cluster
    }

    /// The servers find each other and elect a JetStream leader a few
    /// seconds after they start; until then a replicated stream cannot be
    /// made.
    async fn wait_for_jetstream(&self, replicas: usize) {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let attempt = async {
                let client = infra::nats::connect(&self.url).await?;
                infra::nats::ensure_alert_stream(&client, Duration::from_secs(3600), replicas).await
            };
            match tokio::time::timeout(Duration::from_secs(10), attempt).await {
                Ok(Ok(())) => return,
                Ok(Err(e)) => assert!(
                    Instant::now() < deadline,
                    "the NATS cluster never formed: {e}"
                ),
                Err(_) => assert!(
                    Instant::now() < deadline,
                    "the NATS cluster never formed (timed out)"
                ),
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// The alert stream's copies: which server leads it, and how many
    /// servers hold it.
    pub async fn alert_stream_placement(&self) -> (usize, usize) {
        let client = infra::nats::connect(&self.url).await.expect("connect");
        let js = async_nats::jetstream::new(client);
        let mut stream = js
            .get_stream(domain::protocol::ALERT_STREAM_NAME)
            .await
            .expect("the alert stream");
        let info = stream.info().await.expect("stream info");
        let cluster = info.cluster.clone().expect("cluster info");
        let leader = cluster.leader.expect("a stream leader");
        let index = self
            .names
            .iter()
            .position(|n| *n == leader)
            .unwrap_or_else(|| panic!("unknown leader {leader}"));
        (index, cluster.replicas.len() + 1)
    }

    /// Kills one server.
    pub async fn stop_node(&self, index: usize) {
        self.nodes[index].stop().await.expect("stop a NATS node");
    }
}

// ------------------------------------------------------------------ Redis

/// A Redis master, its replica and a Sentinel, as three processes in one
/// container. Each listens on a host port published under the same number,
/// so the address Sentinel hands out (`127.0.0.1:<port>`) works both for
/// Sentinel inside the container and for the services outside it.
pub struct SentinelRedis {
    container: ContainerAsync<GenericImage>,
    pub master_port: u16,
    pub replica_port: u16,
    /// `REDIS_URL` for the services.
    pub url: String,
}

pub const SENTINEL_MASTER: &str = "pulsegrid";

impl SentinelRedis {
    pub async fn start() -> Self {
        let (master, replica, sentinel) = (free_host_port(), free_host_port(), free_host_port());
        let script = format!(
            "redis-server --port {master} --save '' --appendonly no &\n\
             redis-server --port {replica} --save '' --appendonly no --replicaof 127.0.0.1 {master} &\n\
             until redis-cli -p {replica} info replication | grep -q master_link_status:up; do sleep 0.2; done\n\
             printf 'port {sentinel}\\n\
             sentinel monitor {SENTINEL_MASTER} 127.0.0.1 {master} 1\\n\
             sentinel down-after-milliseconds {SENTINEL_MASTER} 2000\\n\
             sentinel failover-timeout {SENTINEL_MASTER} 10000\\n' > /tmp/sentinel.conf\n\
             exec redis-sentinel /tmp/sentinel.conf\n"
        );
        let container = GenericImage::new("redis", "7-alpine")
            // Sentinel has found the replica: a failover has somewhere to go.
            .with_wait_for(WaitFor::message_on_stdout("+slave slave"))
            .with_mapped_port(master, master.tcp())
            .with_mapped_port(replica, replica.tcp())
            .with_mapped_port(sentinel, sentinel.tcp())
            .with_cmd(["sh", "-c", &script])
            .with_startup_timeout(Duration::from_secs(60))
            .start()
            .await
            .expect("start Redis with Sentinel (is Docker running?)");
        Self {
            container,
            master_port: master,
            replica_port: replica,
            url: format!("redis+sentinel://127.0.0.1:{sentinel}/{SENTINEL_MASTER}"),
        }
    }

    async fn cli(&self, port: u16, args: &[&str]) -> String {
        let port = port.to_string();
        let mut cmd = vec!["redis-cli", "-p", port.as_str()];
        cmd.extend_from_slice(args);
        let mut result = self
            .container
            .exec(ExecCommand::new(cmd))
            .await
            .expect("redis-cli");
        let out = result.stdout_to_vec().await.unwrap_or_default();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Kills the master without saving.
    pub async fn kill_master(&self) {
        self.cli(self.master_port, &["SHUTDOWN", "NOSAVE"]).await;
    }

    /// The replica's role: `master` once Sentinel has promoted it.
    pub async fn replica_role(&self) -> String {
        let info = self.cli(self.replica_port, &["INFO", "replication"]).await;
        info.lines()
            .find_map(|l| l.trim().strip_prefix("role:"))
            .unwrap_or_default()
            .to_string()
    }
}

// --------------------------------------------------------------- Postgres

/// A TCP endpoint that forwards to one backend at a time, like the address
/// a failover manager (Patroni with HAProxy, a Kubernetes service of the
/// primary) moves to the new primary. Moving it cuts the connections it
/// carried.
pub struct Endpoint {
    pub port: u16,
    target: Arc<Mutex<u16>>,
    piped: Arc<Mutex<Vec<AbortHandle>>>,
    task: JoinHandle<()>,
}

impl Endpoint {
    pub async fn start(target_port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().unwrap().port();
        let target = Arc::new(Mutex::new(target_port));
        let piped: Arc<Mutex<Vec<AbortHandle>>> = Arc::default();
        let (t, p) = (target.clone(), piped.clone());
        let task = tokio::spawn(async move {
            while let Ok((mut inbound, _)) = listener.accept().await {
                let to = *t.lock().unwrap();
                let pipe = tokio::spawn(async move {
                    if let Ok(mut outbound) = TcpStream::connect(("127.0.0.1", to)).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
                p.lock().unwrap().push(pipe.abort_handle());
            }
        });
        Self {
            port,
            target,
            piped,
            task,
        }
    }

    /// Points the endpoint at another backend and cuts what it carried.
    pub fn move_to(&self, target_port: u16) {
        *self.target.lock().unwrap() = target_port;
        for pipe in self.piped.lock().unwrap().drain(..) {
            pipe.abort();
        }
    }

    pub fn url(&self) -> String {
        format!(
            "postgres://postgres:postgres@127.0.0.1:{}/postgres",
            self.port
        )
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.task.abort();
        for pipe in self.piped.lock().unwrap().drain(..) {
            pipe.abort();
        }
    }
}

/// A Postgres primary and a streaming replica of it.
pub struct PostgresPair {
    primary: ContainerAsync<GenericImage>,
    _replica: ContainerAsync<GenericImage>,
    pub primary_port: u16,
    pub replica_port: u16,
}

fn direct_url(port: u16) -> String {
    format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres")
}

impl PostgresPair {
    pub async fn start() -> Self {
        let network = unique("pg-db");
        let primary_name = format!("{network}-primary");
        let (primary_port, replica_port) = (free_host_port(), free_host_port());

        let primary = GenericImage::new("postgres", "16-alpine")
            .with_wait_for(WaitFor::message_on_stdout(
                "PostgreSQL init process complete",
            ))
            .with_mapped_port(primary_port, 5432.tcp())
            .with_network(&network)
            .with_container_name(&primary_name)
            .with_env_var("POSTGRES_PASSWORD", "postgres")
            .with_copy_to(
                "/docker-entrypoint-initdb.d/10-replication.sh",
                b"echo 'host replication all all trust' >> \"$PGDATA/pg_hba.conf\"\n".to_vec(),
            )
            .start()
            .await
            .expect("start the Postgres primary (is Docker running?)");
        wait_for_sql(&direct_url(primary_port), "the primary").await;

        let script = format!(
            "until su-exec postgres pg_basebackup -h {primary_name} -U postgres -D /tmp/replica -R -X stream -c fast; \
               do rm -rf /tmp/replica; sleep 1; done\n\
             chmod 700 /tmp/replica\n\
             exec su-exec postgres postgres -D /tmp/replica\n"
        );
        let replica = GenericImage::new("postgres", "16-alpine")
            .with_entrypoint("sh")
            .with_wait_for(WaitFor::message_on_stderr(
                "ready to accept read-only connections",
            ))
            .with_mapped_port(replica_port, 5432.tcp())
            .with_network(&network)
            .with_container_name(format!("{network}-replica"))
            .with_cmd(["-c", &script])
            .with_startup_timeout(Duration::from_secs(90))
            .start()
            .await
            .expect("start the Postgres replica");
        wait_for_sql(&direct_url(replica_port), "the replica").await;

        Self {
            primary,
            _replica: replica,
            primary_port,
            replica_port,
        }
    }

    /// Kills the primary.
    pub async fn stop_primary(&self) {
        self.primary.stop().await.expect("stop the primary");
    }

    /// Makes the replica the new primary (what a failover manager does).
    pub async fn promote_replica(&self) {
        let pool = sqlx::PgPool::connect(&direct_url(self.replica_port))
            .await
            .expect("connect to the replica");
        let promoted: bool = sqlx::query_scalar("SELECT pg_promote(true, 30)")
            .fetch_one(&pool)
            .await
            .expect("pg_promote");
        assert!(promoted, "the replica was not promoted");
    }

    /// Whether the replica already has this row (replication is
    /// asynchronous).
    pub async fn replica_has_device(&self, id: Uuid) -> bool {
        let Ok(pool) = sqlx::PgPool::connect(&direct_url(self.replica_port)).await else {
            return false;
        };
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1)")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap_or(false)
    }
}

async fn wait_for_sql(url: &str, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match sqlx::PgPool::connect(url).await {
            Ok(pool) if sqlx::query("SELECT 1").execute(&pool).await.is_ok() => return,
            Ok(_) | Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(500)).await
            }
            Ok(_) => panic!("{what} accepts connections but not queries"),
            Err(e) => panic!("{what} never became ready: {e}"),
        }
    }
}
