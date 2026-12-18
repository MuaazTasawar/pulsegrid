//! PulseGrid load generator.
//!
//! - `loadgen [options]` (or `loadgen run`): one machine registers devices,
//!   sends alerts and measures their delivery.
//! - `loadgen agent`: waits for a conductor, then does its share of a run.
//! - `loadgen conduct --agent URL ...`: runs one test across several agents
//!   at once and merges their results.
//!
//! Needs `RATE_LIMIT_DISABLED=true` on the coordinator (and the workers'
//! connect rate limit raised), or registration and connects are throttled.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use loadgen::agent::Agent;
use loadgen::conductor::Conductor;
use loadgen::keys::find_operator_key;
use loadgen::report::Combined;
use loadgen::run::{prepare, Spec, Target};

#[derive(Parser, Debug)]
#[command(
    name = "loadgen",
    about = "Delivery-latency load generator for PulseGrid",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// One machine on its own (the default).
    Run(RunArgs),
    /// Serve a conductor: do this machine's share of a multi-machine run.
    Agent(AgentArgs),
    /// Run one test across several agents and merge the results.
    Conduct(ConductArgs),
}

#[derive(Args, Debug)]
struct TargetArgs {
    /// Base URL of the api-coordinator.
    #[arg(long, default_value = "http://localhost:8090")]
    coordinator: String,
    /// Operator API key. Default: OPERATOR_API_KEYS from the environment or ./.env.
    #[arg(long)]
    operator_key: Option<String>,
    /// Enrolment key the devices register with, for a coordinator that
    /// needs one (DEVICE_ENROLMENT=key).
    #[arg(long, env = "PULSEGRID_ENROLMENT_KEY", hide_env_values = true)]
    enrolment_key: Option<String>,
}

impl TargetArgs {
    fn target(self) -> Result<Target> {
        Ok(Target {
            coordinator: self.coordinator,
            operator_key: find_operator_key(self.operator_key)?,
            enrolment_key: self.enrolment_key.filter(|k| !k.trim().is_empty()),
        })
    }
}

#[derive(Args, Debug)]
struct RunArgs {
    #[command(flatten)]
    target: TargetArgs,
    #[command(flatten)]
    spec: Spec,
    /// Print one JSON object on stdout instead of the text report.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug)]
struct AgentArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Address to listen on for the conductor.
    #[arg(long, default_value = "0.0.0.0:9600")]
    listen: SocketAddr,
    /// Shared secret the conductor must send (at least 16 characters).
    /// Default: LOADGEN_TOKEN from the environment.
    #[arg(long, env = "LOADGEN_TOKEN", hide_env_values = true)]
    token: String,
    /// This machine's name in the reports. Default: the host name.
    #[arg(long)]
    name: Option<String>,
}

#[derive(Args, Debug)]
struct ConductArgs {
    /// An agent's address, e.g. http://10.0.0.5:9600. Repeat for each.
    #[arg(long = "agent", required = true)]
    agents: Vec<String>,
    /// The agents' shared secret. Default: LOADGEN_TOKEN from the environment.
    #[arg(long, env = "LOADGEN_TOKEN", hide_env_values = true)]
    token: String,
    /// Longest wait for every agent to connect its devices.
    #[arg(long, default_value_t = 900)]
    prepare_timeout_secs: u64,
    /// What every agent does (the counts are per agent).
    #[command(flatten)]
    spec: Spec,
    /// Print one JSON object on stdout instead of the text report.
    #[arg(long)]
    json: bool,
}

fn host_name() -> String {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|h| !h.is_empty()))
        .unwrap_or_else(|| "agent".to_owned())
}

fn finish(combined: &Combined, spec: &Spec, json: bool) -> Result<()> {
    if json {
        let report = combined.to_json(spec.warmup_alerts, spec.interval_ms);
        println!("{}", serde_json::to_string(&report)?);
    } else {
        combined.print();
    }
    if combined.unique_deliveries == 0 {
        bail!("no measured delivery arrived");
    }
    Ok(())
}

async fn run_alone(args: RunArgs) -> Result<()> {
    let target = args.target.target()?;
    let prepared = prepare(args.spec.clone(), target, "local".to_owned()).await?;
    let report = prepared.fire().await?;
    finish(&Combined::merge(vec![report]), &args.spec, args.json)
}

async fn serve_agent(args: AgentArgs) -> Result<()> {
    let name = args.name.unwrap_or_else(host_name);
    let agent = Agent::new(args.target.target()?, args.token, name.clone())?;
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("listening on {}", args.listen))?;
    eprintln!("loadgen agent {name} listening on {}", args.listen);
    axum::serve(listener, agent.router()).await?;
    Ok(())
}

async fn conduct(args: ConductArgs) -> Result<()> {
    let conductor = Conductor::new(args.agents, args.token)?;
    let combined = conductor
        .run(&args.spec, Duration::from_secs(args.prepare_timeout_secs))
        .await?;
    finish(&combined, &args.spec, args.json)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => run_alone(cli.run).await,
        Some(Command::Run(args)) => run_alone(args).await,
        Some(Command::Agent(args)) => serve_agent(args).await,
        Some(Command::Conduct(args)) => conduct(args).await,
    }
}
