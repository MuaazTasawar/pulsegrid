//! `loadgen conduct`: runs one test across several agents.
//!
//! 1. Sends the same [`Spec`] to every agent; each registers and connects its
//!    devices and waits for their replay.
//! 2. Once all are ready, tells them all to start at once.
//! 3. Waits for every report and puts them together ([`Combined::merge`]).
//!
//! If any agent fails before the start, the others are reset (their devices
//! deleted) and the run is abandoned: a run with a missing machine would
//! report a different load than the one asked for.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures_util::future::join_all;
use serde_json::Value;

use crate::agent::TOKEN_HEADER;
use crate::report::{Combined, MachineReport};
use crate::run::Spec;

pub struct Conductor {
    agents: Vec<String>,
    token: String,
    http: reqwest::Client,
    /// How often the agents are asked how far they are.
    pub poll: Duration,
}

impl Conductor {
    pub fn new(agents: Vec<String>, token: String) -> Result<Self> {
        if agents.is_empty() {
            bail!("name at least one agent (--agent http://host:9600)");
        }
        let mut agents: Vec<String> = agents
            .into_iter()
            .map(|a| a.trim_end_matches('/').to_owned())
            .collect();
        let count = agents.len();
        agents.sort();
        agents.dedup();
        if agents.len() != count {
            bail!("an agent is named twice");
        }
        Ok(Self {
            agents,
            token,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()?,
            poll: Duration::from_secs(1),
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        agent: &str,
        path: &str,
        body: Option<&Spec>,
    ) -> Result<(u16, Value)> {
        let mut request = self
            .http
            .request(method, format!("{agent}{path}"))
            .header(TOKEN_HEADER, &self.token);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("{agent}{path}"))?;
        let status = response.status().as_u16();
        let value = response.json().await.unwrap_or(Value::Null);
        Ok((status, value))
    }

    async fn on_all(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Spec>,
    ) -> Vec<Result<(u16, Value)>> {
        join_all(
            self.agents
                .iter()
                .map(|a| self.call(method.clone(), a, path, body)),
        )
        .await
    }

    /// Waits until every agent is in `want`; fails if one fails or the
    /// time runs out.
    async fn wait_for(&self, want: &str, within: Duration) -> Result<Vec<Value>> {
        let deadline = Instant::now() + within;
        loop {
            let statuses = self.on_all(reqwest::Method::GET, "/status", None).await;
            let mut values = Vec::new();
            let mut waiting = Vec::new();
            for (agent, s) in self.agents.iter().zip(statuses) {
                let (_, value) = s?;
                match value["state"].as_str() {
                    Some(state) if state == want => {}
                    Some("failed") => bail!(
                        "{agent} failed: {}",
                        value["error"].as_str().unwrap_or("no reason given")
                    ),
                    Some(state) => waiting.push(format!("{agent} {state}")),
                    None => bail!("{agent} answered /status with {value}"),
                }
                values.push(value);
            }
            if waiting.is_empty() {
                return Ok(values);
            }
            if Instant::now() >= deadline {
                bail!("gave up waiting for {want}: {}", waiting.join(", "));
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    async fn reset_all(&self) {
        for r in self.on_all(reqwest::Method::POST, "/reset", None).await {
            if let Err(e) = r {
                eprintln!("   could not reset an agent: {e:#}");
            }
        }
    }

    /// Runs `spec` on every agent at once and returns the merged result.
    /// `prepare_within` bounds registration, connection and replay.
    pub async fn run(&self, spec: &Spec, prepare_within: Duration) -> Result<Combined> {
        spec.check()?;
        eprintln!(
            "-> asking {} agents to prepare {} devices each",
            self.agents.len(),
            spec.devices
        );
        for (agent, r) in self.agents.iter().zip(
            self.on_all(reqwest::Method::POST, "/runs", Some(spec))
                .await,
        ) {
            let (status, value) = r?;
            if status != 202 {
                self.reset_all().await;
                bail!("{agent} refused the run ({status}): {value}");
            }
        }
        let ready = match self.wait_for("ready", prepare_within).await {
            Ok(ready) => ready,
            Err(e) => {
                self.reset_all().await;
                return Err(e);
            }
        };
        for (agent, status) in self.agents.iter().zip(&ready) {
            eprintln!(
                "   {agent}: {} devices connected",
                status["devices_connected"]
            );
        }

        eprintln!("-> starting every agent");
        for (agent, r) in self
            .agents
            .iter()
            .zip(self.on_all(reqwest::Method::POST, "/start", None).await)
        {
            let (status, value) = r?;
            if status != 202 {
                bail!("{agent} did not start ({status}): {value}");
            }
        }
        // Sending, then draining; a generous bound.
        let firing = Duration::from_millis(
            (spec.warmup_alerts + spec.alerts) as u64 * spec.interval_ms.max(1),
        ) + Duration::from_secs(spec.drain_secs + 120);
        self.wait_for("done", firing).await?;

        let mut reports = Vec::new();
        for (agent, r) in self
            .agents
            .iter()
            .zip(self.on_all(reqwest::Method::GET, "/report", None).await)
        {
            let (status, value) = r?;
            if status != 200 {
                bail!("{agent} has no report ({status}): {value}");
            }
            let mut report: MachineReport = serde_json::from_value(value)
                .with_context(|| format!("reading the report of {agent}"))?;
            if report.name.is_empty() {
                report.name = agent.clone();
            }
            reports.push(report);
        }
        Ok(Combined::merge(reports))
    }
}
