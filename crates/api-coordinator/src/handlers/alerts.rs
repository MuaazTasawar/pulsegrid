use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use chrono::Utc;
use domain::alert::expiry_after;
use domain::{Alert, AlertId, AlertSeverity, Location, Polygon};
use infra::db::{AlertChanges, AlertRecord};
use serde::Deserialize;
use uuid::Uuid;
use validator::Validate;

use crate::errors::ApiError;
use crate::extractors::operator_auth::Operator;
use crate::services::alert_dispatch_service::{AlertDetails, LifecycleResult};
use crate::services::audit_service::AuditAction;
use crate::AppState;
use domain::AppError;

/// The area is either a circle (`lat`, `lon`, `radius_meters`) or a
/// `polygon`, a list of `[lat, lon]` corners; never both.
#[derive(Debug, Deserialize, Validate)]
pub struct DispatchAlertRequest {
    #[validate(range(min = -90.0, max = 90.0))]
    pub lat: Option<f64>,
    #[validate(range(min = -180.0, max = 180.0))]
    pub lon: Option<f64>,
    #[validate(range(min = 1.0, max = 500000.0))]
    pub radius_meters: Option<f64>,
    /// Checked while the request is read: see `domain::polygon`.
    pub polygon: Option<Polygon>,
    /// `"info"`, `"warning"` or `"critical"`.
    pub severity: AlertSeverity,
    #[validate(length(min = 1, max = 200))]
    pub title: String,
    #[validate(length(min = 1, max = 2000))]
    pub message: String,
    /// How long the alert applies. Left out: until it is cancelled.
    pub expires_in_seconds: Option<i64>,
}

impl DispatchAlertRequest {
    fn into_alert(self) -> Result<Alert, AppError> {
        match (self.polygon, self.lat, self.lon, self.radius_meters) {
            (Some(polygon), None, None, None) => {
                Alert::with_polygon(polygon, self.severity, self.title, self.message)
            }
            (None, Some(lat), Some(lon), Some(radius)) => Alert::new(
                Location::new(lat, lon)?,
                radius,
                self.severity,
                self.title,
                self.message,
            ),
            (Some(_), ..) => Err(AppError::Validation(
                "give either polygon or lat, lon and radius_meters, not both".into(),
            )),
            _ => Err(AppError::Validation(
                "give the area: lat, lon and radius_meters, or polygon".into(),
            )),
        }
    }
}

fn status_and_outcome(partial: bool) -> (StatusCode, &'static str) {
    if partial {
        (StatusCode::MULTI_STATUS, "partial")
    } else {
        (StatusCode::OK, "ok")
    }
}

/// `POST /alerts` (operators). Answers 200 when every shard was published,
/// 207 when some failed (see `failed_shards`).
pub async fn dispatch_alert(
    State(state): State<AppState>,
    operator: Operator,
    Json(payload): Json<DispatchAlertRequest>,
) -> Result<impl IntoResponse, ApiError> {
    payload
        .validate()
        .map_err(|e| AppError::Validation(e.to_string()))?;

    let expires_in_seconds = payload.expires_in_seconds;
    let mut alert = payload.into_alert()?;
    if let Some(seconds) = expires_in_seconds {
        alert = alert.expiring_in(seconds)?;
    }
    let result = state.alert_dispatch_service.dispatch(alert).await?;

    let (status, outcome) = status_and_outcome(result.is_partial());
    state
        .audit
        .record(
            &operator,
            AuditAction::AlertDispatch,
            &result.alert_id,
            outcome,
        )
        .await;

    Ok((status, Json(result)))
}

/// What to change; at least one field. Unknown fields are refused, so that
/// an attempt to move an alert (`lat`, `radius_meters`) is not silently
/// ignored.
#[derive(Debug, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct UpdateAlertRequest {
    pub severity: Option<AlertSeverity>,
    #[validate(length(min = 1, max = 200))]
    pub title: Option<String>,
    #[validate(length(min = 1, max = 2000))]
    pub message: Option<String>,
    /// Counted from now, not from when the alert was sent.
    pub expires_in_seconds: Option<i64>,
}

impl UpdateAlertRequest {
    fn into_changes(self) -> Result<AlertChanges, AppError> {
        self.validate()
            .map_err(|e| AppError::Validation(e.to_string()))?;
        if self.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return Err(AppError::Validation("alert title cannot be empty".into()));
        }
        let changes = AlertChanges {
            severity: self.severity,
            title: self.title,
            message: self.message,
            expires_at: self
                .expires_in_seconds
                .map(|s| expiry_after(Utc::now(), s))
                .transpose()?,
        };
        if changes.severity.is_none()
            && changes.title.is_none()
            && changes.message.is_none()
            && changes.expires_at.is_none()
        {
            return Err(AppError::Validation(
                "nothing to change: give severity, title, message or expires_in_seconds".into(),
            ));
        }
        Ok(changes)
    }
}

#[derive(Debug, Default, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
pub struct CancelAlertRequest {
    /// Shown to the devices.
    #[validate(length(min = 1, max = 500))]
    pub reason: Option<String>,
}

async fn finish_change(
    state: &AppState,
    operator: &Operator,
    action: AuditAction,
    result: LifecycleResult,
) -> (StatusCode, Json<LifecycleResult>) {
    let (status, outcome) = status_and_outcome(result.is_partial());
    state
        .audit
        .record(operator, action, &result.alert_id, outcome)
        .await;
    (status, Json(result))
}

/// `PATCH /alerts/{id}` (operators): changes an alert that still applies and
/// sends the new revision to the devices in its circle. 409 once the alert
/// was cancelled or has expired.
pub async fn update_alert(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    operator: Operator,
    Json(payload): Json<UpdateAlertRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let result = state
        .alert_dispatch_service
        .update(AlertId(id), payload.into_changes()?)
        .await?;
    Ok(finish_change(&state, &operator, AuditAction::AlertUpdate, result).await)
}

/// `POST /alerts/{id}/cancel` (operators), with an optional body. Safe to
/// repeat: the first cancellation stands and is published again.
pub async fn cancel_alert(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    operator: Operator,
    payload: Option<Json<CancelAlertRequest>>,
) -> Result<impl IntoResponse, ApiError> {
    let payload = payload.map(|Json(p)| p).unwrap_or_default();
    payload
        .validate()
        .map_err(|e| AppError::Validation(e.to_string()))?;
    let result = state
        .alert_dispatch_service
        .cancel(AlertId(id), payload.reason.as_deref())
        .await?;
    Ok(finish_change(&state, &operator, AuditAction::AlertCancel, result).await)
}

#[derive(Debug, Deserialize)]
pub struct ListAlertsQuery {
    pub limit: Option<i64>,
}

/// Default 20, at most 100, at least 1.
pub fn clamp_limit(limit: Option<i64>) -> i64 {
    limit.unwrap_or(20).clamp(1, 100)
}

/// `GET /alerts?limit=N` (operators): newest alerts first.
pub async fn list_alerts(
    State(state): State<AppState>,
    Query(query): Query<ListAlertsQuery>,
) -> Result<Json<Vec<AlertRecord>>, ApiError> {
    let alerts = state
        .alert_dispatch_service
        .recent(clamp_limit(query.limit))
        .await?;
    Ok(Json(alerts))
}

/// `GET /alerts/{id}` (operators): the alert, which shards it was published
/// to, and what the workers actually delivered to live sockets.
pub async fn get_alert(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<AlertDetails>, ApiError> {
    let details = state
        .alert_dispatch_service
        .alert_details(AlertId(id))
        .await?;
    Ok(Json(details))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_limit_is_clamped() {
        assert_eq!(clamp_limit(None), 20);
        assert_eq!(clamp_limit(Some(5)), 5);
        assert_eq!(clamp_limit(Some(0)), 1);
        assert_eq!(clamp_limit(Some(-3)), 1);
        assert_eq!(clamp_limit(Some(10_000)), 100);
    }

    #[test]
    fn severity_is_lowercase_in_requests() {
        let ok: Result<DispatchAlertRequest, _> = serde_json::from_str(
            r#"{"lat":1,"lon":2,"radius_meters":100,"severity":"critical","title":"t","message":"m"}"#,
        );
        assert!(ok.is_ok());
        let upper: Result<DispatchAlertRequest, _> = serde_json::from_str(
            r#"{"lat":1,"lon":2,"radius_meters":100,"severity":"Critical","title":"t","message":"m"}"#,
        );
        assert!(upper.is_err());
    }

    fn area(json: &str) -> Result<Alert, String> {
        let body = format!(r#"{{{json},"severity":"info","title":"t","message":"m"}}"#);
        serde_json::from_str::<DispatchAlertRequest>(&body)
            .map_err(|e| e.to_string())?
            .into_alert()
            .map_err(|e| e.to_string())
    }

    #[test]
    fn the_area_is_a_circle_or_a_polygon() {
        let circle = area(r#""lat":24.86,"lon":67.0,"radius_meters":1000"#).unwrap();
        assert!(circle.polygon.is_none());
        let square = r#""polygon":[[24.81,66.95],[24.81,67.05],[24.91,67.05],[24.91,66.95]]"#;
        let polygon = area(square).unwrap();
        assert_eq!(polygon.polygon.unwrap().vertices().len(), 4);
        for bad in [
            r#""lat":24.86,"lon":67.0"#.to_string(),
            r#""radius_meters":1000"#.to_string(),
            format!(r#"{square},"lat":24.86,"lon":67.0,"radius_meters":1000"#),
            format!(r#"{square},"radius_meters":1000"#),
            r#""polygon":[[0,0],[1,1],[1,0],[0,1]]"#.to_string(),
            r#""polygon":[[0,0],[1,1]]"#.to_string(),
            r#""severity":"info""#.replace("severity", "x"),
        ] {
            assert!(area(&bad).is_err(), "{bad}");
        }
    }

    fn changes(json: &str) -> Result<AlertChanges, String> {
        serde_json::from_str::<UpdateAlertRequest>(json)
            .map_err(|e| e.to_string())?
            .into_changes()
            .map_err(|e| e.to_string())
    }

    #[test]
    fn an_update_names_what_it_changes_and_cannot_move_the_alert() {
        let ok = changes(r#"{"severity":"info","expires_in_seconds":60}"#).unwrap();
        assert_eq!(ok.severity, Some(AlertSeverity::Info));
        assert!(ok.expires_at.unwrap() > Utc::now());
        assert!(ok.title.is_none() && ok.message.is_none());
        for bad in [
            "{}",
            r#"{"title":""}"#,
            r#"{"title":"  "}"#,
            r#"{"message":""}"#,
            r#"{"expires_in_seconds":0}"#,
            r#"{"expires_in_seconds":2592001}"#,
            r#"{"title":"t","radius_meters":10}"#,
        ] {
            assert!(changes(bad).is_err(), "{bad}");
        }
    }
}
