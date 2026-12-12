use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use domain::AppError;
use infra::db::{AuditFilter, OperatorAction};
use serde::Deserialize;
use uuid::Uuid;

use crate::errors::ApiError;
use crate::extractors::operator_auth::Operator;
use crate::services::audit_service::AuditAction;
use crate::AppState;

/// `POST /admin/devices/{id}/revoke` (operators): the device's token stops
/// working at once and any live socket is closed. The device record stays.
pub async fn revoke_device(
    State(state): State<AppState>,
    operator: Operator,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state.device_service.revoke(id).await?;
    state.metrics.admin_revocations.inc();
    state
        .audit
        .record(&operator, AuditAction::DeviceRevoke, &id.to_string(), "ok")
        .await;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /admin/devices/{id}` (operators): deregister a device.
pub async fn delete_device(
    State(state): State<AppState>,
    operator: Operator,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state.device_service.delete(id).await?;
    state.metrics.devices_deleted.inc();
    state
        .audit
        .record(&operator, AuditAction::DeviceDelete, &id.to_string(), "ok")
        .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize)]
pub struct AuditQuery {
    pub operator: Option<String>,
    pub action: Option<String>,
    pub target: Option<String>,
    /// Page backwards: the smallest `id` of the previous page.
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

/// Default 50, at most 200, at least 1.
pub fn clamp_audit_limit(limit: Option<i64>) -> i64 {
    limit.unwrap_or(50).clamp(1, 200)
}

impl AuditQuery {
    /// Checks the query and turns it into a repository filter. An unknown
    /// action is an error rather than an empty page, so a typo is noticed.
    pub fn into_filter(self) -> Result<AuditFilter, AppError> {
        if let Some(action) = self.action.as_deref() {
            if AuditAction::parse(action).is_none() {
                let known: Vec<_> = AuditAction::ALL.iter().map(|a| a.as_str()).collect();
                return Err(AppError::Validation(format!(
                    "unknown action {action:?}; expected one of {}",
                    known.join(", ")
                )));
            }
        }
        if let Some(name) = self.operator.as_deref() {
            if !is_valid_operator_filter(name) {
                return Err(AppError::Validation(format!(
                    "{name:?} is not a valid operator name"
                )));
            }
        }
        if matches!(self.before, Some(b) if b < 1) {
            return Err(AppError::Validation("before must be at least 1".into()));
        }
        Ok(AuditFilter {
            operator: self.operator,
            action: self.action,
            target: self.target.filter(|t| !t.is_empty()),
            before_id: self.before,
            limit: clamp_audit_limit(self.limit),
        })
    }
}

/// A key's operator name, or a signed-in person's `sso:<name>` (which no
/// key name can be, since key names cannot contain `:`).
fn is_valid_operator_filter(name: &str) -> bool {
    match name.strip_prefix("sso:") {
        Some(person) => {
            !person.is_empty()
                && name.chars().count() <= 64
                && !person.chars().any(char::is_control)
        }
        None => domain::auth::is_valid_operator_name(name),
    }
}

/// `GET /admin/audit` (operators): the audit trail, newest first. Filters:
/// `operator`, `action`, `target`; paging: `limit` and `before`.
pub async fn list_audit(
    State(state): State<AppState>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Vec<OperatorAction>>, ApiError> {
    let filter = query.into_filter()?;
    Ok(Json(state.audit.list(&filter).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_limit_is_clamped() {
        assert_eq!(clamp_audit_limit(None), 50);
        assert_eq!(clamp_audit_limit(Some(10)), 10);
        assert_eq!(clamp_audit_limit(Some(0)), 1);
        assert_eq!(clamp_audit_limit(Some(9_999)), 200);
    }

    #[test]
    fn audit_queries_are_checked() {
        let ok = AuditQuery {
            operator: Some("alice".into()),
            action: Some("device.revoke".into()),
            target: Some(String::new()),
            before: Some(10),
            limit: None,
        }
        .into_filter()
        .unwrap();
        assert_eq!(ok.operator.as_deref(), Some("alice"));
        assert_eq!(ok.target, None, "an empty target means no filter");
        assert_eq!(ok.before_id, Some(10));
        assert_eq!(ok.limit, 50);

        let bad_action = AuditQuery {
            action: Some("device.explode".into()),
            ..Default::default()
        };
        assert!(bad_action.into_filter().is_err());

        let bad_name = AuditQuery {
            operator: Some("not a name".into()),
            ..Default::default()
        };
        assert!(bad_name.into_filter().is_err());

        for (name, ok) in [
            ("sso:ayesha", true),
            ("sso:a@example.com", true),
            ("sso:", false),
            ("sso:bad\nname", false),
            ("other:x", false),
        ] {
            let q = AuditQuery {
                operator: Some(name.into()),
                ..Default::default()
            };
            assert_eq!(q.into_filter().is_ok(), ok, "{name:?}");
        }
        let long = format!("sso:{}", "x".repeat(61));
        let q = AuditQuery {
            operator: Some(long),
            ..Default::default()
        };
        assert!(q.into_filter().is_err());

        let bad_before = AuditQuery {
            before: Some(0),
            ..Default::default()
        };
        assert!(bad_before.into_filter().is_err());
    }
}
