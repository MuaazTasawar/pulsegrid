//! `loadgen agent`: runs on each load machine and does its part of a run when
//! the conductor asks.
//!
//! | Request | Does |
//! |---|---|
//! | `POST /runs` (a [`Spec`]) | Starts preparing: register and connect the devices. `409` if busy |
//! | `GET /status` | `{"state": "idle" | "preparing" | "ready" | "running" | "done" | "failed", ...}` |
//! | `POST /start` | Fires the prepared run. `409` unless ready |
//! | `GET /report` | The [`MachineReport`] once done. `409` otherwise |
//! | `POST /reset` | Drops a prepared, finished or failed run (deleting prepared devices). `409` while running |
//!
//! Every request needs `X-Loadgen-Token`. The coordinator and the operator
//! key are the agent's own settings: a conductor chooses how much load, never
//! where it goes.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

use crate::report::MachineReport;
use crate::run::{prepare, Prepared, Spec, Target};

pub const TOKEN_HEADER: &str = "x-loadgen-token";
/// The shortest token an agent accepts.
pub const MIN_TOKEN_LEN: usize = 16;

enum Phase {
    Idle,
    Preparing,
    Ready(Box<Prepared>),
    Running,
    Done(Box<MachineReport>),
    Failed(String),
}

impl Phase {
    fn name(&self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Preparing => "preparing",
            Phase::Ready(_) => "ready",
            Phase::Running => "running",
            Phase::Done(_) => "done",
            Phase::Failed(_) => "failed",
        }
    }
}

#[derive(Clone)]
pub struct Agent {
    target: Target,
    token: Arc<String>,
    name: Arc<String>,
    phase: Arc<Mutex<Phase>>,
}

impl Agent {
    /// `name` labels this machine in reports (default: its host name).
    pub fn new(target: Target, token: String, name: String) -> anyhow::Result<Self> {
        if token.len() < MIN_TOKEN_LEN {
            anyhow::bail!("the agent token must be at least {MIN_TOKEN_LEN} characters");
        }
        Ok(Self {
            target,
            token: Arc::new(token),
            name: Arc::new(name),
            phase: Arc::new(Mutex::new(Phase::Idle)),
        })
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/runs", post(start_run))
            .route("/status", get(status))
            .route("/start", post(fire))
            .route("/report", get(report))
            .route("/reset", post(reset))
            .layer(middleware::from_fn_with_state(self.clone(), check_token))
            .with_state(self)
    }
}

async fn check_token(State(agent): State<Agent>, request: Request, next: Next) -> Response {
    let given = request
        .headers()
        .get(TOKEN_HEADER)
        .map(|v| v.as_bytes())
        .unwrap_or_default();
    if bool::from(given.ct_eq(agent.token.as_bytes())) {
        next.run(request).await
    } else {
        refuse(StatusCode::UNAUTHORIZED, "missing or wrong X-Loadgen-Token")
    }
}

fn refuse(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn busy(phase: &Phase) -> Response {
    refuse(
        StatusCode::CONFLICT,
        format!("the agent is {}", phase.name()),
    )
}

async fn start_run(State(agent): State<Agent>, Json(spec): Json<Spec>) -> Response {
    if let Err(e) = spec.check() {
        return refuse(StatusCode::BAD_REQUEST, format!("{e:#}"));
    }
    let mut phase = agent.phase.lock().await;
    if !matches!(*phase, Phase::Idle | Phase::Done(_) | Phase::Failed(_)) {
        return busy(&phase);
    }
    *phase = Phase::Preparing;
    drop(phase);
    let a = agent.clone();
    tokio::spawn(async move {
        let result = prepare(spec, a.target.clone(), a.name.to_string()).await;
        let mut phase = a.phase.lock().await;
        *phase = match result {
            Ok(prepared) => Phase::Ready(Box::new(prepared)),
            Err(e) => Phase::Failed(format!("{e:#}")),
        };
    });
    (StatusCode::ACCEPTED, Json(json!({ "state": "preparing" }))).into_response()
}

async fn status(State(agent): State<Agent>) -> Response {
    let phase = agent.phase.lock().await;
    let mut body = json!({ "state": phase.name(), "name": agent.name.as_str() });
    match &*phase {
        Phase::Ready(p) => body["devices_connected"] = json!(p.devices_connected()),
        Phase::Failed(e) => body["error"] = json!(e),
        _ => {}
    }
    Json(body).into_response()
}

async fn fire(State(agent): State<Agent>) -> Response {
    let mut phase = agent.phase.lock().await;
    let prepared = match std::mem::replace(&mut *phase, Phase::Running) {
        Phase::Ready(p) => p,
        other => {
            let response = busy(&other);
            *phase = other;
            return response;
        }
    };
    drop(phase);
    let a = agent.clone();
    tokio::spawn(async move {
        let result = prepared.fire().await;
        let mut phase = a.phase.lock().await;
        *phase = match result {
            Ok(report) => Phase::Done(Box::new(report)),
            Err(e) => Phase::Failed(format!("{e:#}")),
        };
    });
    (StatusCode::ACCEPTED, Json(json!({ "state": "running" }))).into_response()
}

async fn report(State(agent): State<Agent>) -> Response {
    let phase = agent.phase.lock().await;
    match &*phase {
        Phase::Done(report) => Json(report.as_ref()).into_response(),
        other => busy(other),
    }
}

async fn reset(State(agent): State<Agent>) -> Response {
    let mut phase = agent.phase.lock().await;
    match std::mem::replace(&mut *phase, Phase::Idle) {
        Phase::Ready(mut prepared) => {
            drop(phase);
            prepared.delete_devices().await;
        }
        p @ (Phase::Preparing | Phase::Running) => {
            let response = busy(&p);
            *phase = p;
            return response;
        }
        _ => {}
    }
    Json(json!({ "state": "idle" })).into_response()
}
