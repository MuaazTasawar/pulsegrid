use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use domain::AppError;
use infra::db::{AuditFilter, OperatorAction};
use infra::enrolment::EnrolmentKey;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::errors::ApiError;
use crate::extractors::operator_auth::Operator;
use crate::services::audit_service::AuditAction;
use crate::services::enrolment_service::KeyRequest;
use crate::AppState;

/// `POST /admin/devices/{id}/revoke` (operators): the device's token stops
/// working at once and any live socket is closed. The device record stays.
pub async fn revoke_device(
    State(state): State<AppState>,
    operator: Operator,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    state
        .device_service
        .check_scope(id, &operator.scope)
        .await?;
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
    state
        .device_service
        .check_scope(id, &operator.scope)
        .await?;
    state.device_service.delete(id).await?;
    state.metrics.devices_deleted.inc();
    state
        .audit
        .record(&operator, AuditAction::DeviceDelete, &id.to_string(), "ok")
        .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateEnrolmentKeyRequest {
    /// What the key is for, e.g. the team or batch of devices it goes to.
    pub name: String,
    /// The key stops working this long after it is made. Default: never.
    pub expires_in_seconds: Option<i64>,
    /// How many devices may register with it. Default: no limit.
    pub max_devices: Option<i32>,
    /// The organisation its devices will belong to. An admin of one can
    /// leave it out; an admin of the deployment who does makes a key for
    /// devices of no organisation.
    pub org: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreatedEnrolmentKey {
    /// The key. It is shown only in this answer and cannot be read back.
    pub key: String,
    #[serde(flatten)]
    pub record: EnrolmentKey,
}

/// `POST /admin/enrolment-keys` (admins): makes an enrolment key.
pub async fn create_enrolment_key(
    State(state): State<AppState>,
    operator: Operator,
    Json(body): Json<CreateEnrolmentKeyRequest>,
) -> Result<(StatusCode, Json<CreatedEnrolmentKey>), ApiError> {
    let org = operator.scope.owner_for(body.org.as_deref())?;
    let (record, key) = state
        .enrolment
        .create(&KeyRequest {
            name: &body.name,
            expires_in_seconds: body.expires_in_seconds,
            max_devices: body.max_devices,
            created_by: &operator.name,
            org: org.as_deref(),
        })
        .await?;
    state
        .audit
        .record(
            &operator,
            AuditAction::EnrolmentKeyCreate,
            &record.id.to_string(),
            "ok",
        )
        .await;
    Ok((
        StatusCode::CREATED,
        Json(CreatedEnrolmentKey { key, record }),
    ))
}

/// `GET /admin/enrolment-keys` (admins): every key the admin may see, newest first, without
/// the keys themselves.
pub async fn list_enrolment_keys(
    State(state): State<AppState>,
    operator: Operator,
) -> Result<Json<Vec<EnrolmentKey>>, ApiError> {
    Ok(Json(state.enrolment.list(&operator.scope).await?))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevokeEnrolmentKeyRequest {
    /// Also revoke every device that registered with the key, e.g. when the
    /// key leaked and was used to register devices that should not exist.
    #[serde(default)]
    pub revoke_devices: bool,
}

#[derive(Debug, Serialize)]
pub struct RevokedEnrolmentKey {
    #[serde(flatten)]
    pub record: EnrolmentKey,
    /// Devices revoked by this call (0 unless `revoke_devices` was asked for).
    pub devices_revoked: usize,
}

/// `POST /admin/enrolment-keys/{id}/revoke` (admins): no device can register
/// with the key any more. Devices that already did keep working unless the
/// body asks for `"revoke_devices": true`. Revoking again is harmless.
pub async fn revoke_enrolment_key(
    State(state): State<AppState>,
    operator: Operator,
    Path(id): Path<Uuid>,
    body: Option<Json<RevokeEnrolmentKeyRequest>>,
) -> Result<Json<RevokedEnrolmentKey>, ApiError> {
    let with_devices = body.is_some_and(|Json(b)| b.revoke_devices);
    let revocation = state
        .enrolment
        .revoke(id, with_devices, &operator.scope)
        .await?;
    let devices = revocation.devices_revoked;
    let failed = state.device_service.finish_revocations(&devices).await;
    state.metrics.admin_revocations.add(devices.len() as u64);
    let outcome = if failed == 0 { "ok" } else { "partial" };
    state
        .audit
        .record(
            &operator,
            AuditAction::EnrolmentKeyRevoke,
            &id.to_string(),
            outcome,
        )
        .await;
    Ok(Json(RevokedEnrolmentKey {
        record: revocation.key,
        devices_revoked: devices.len(),
    }))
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
            org: None,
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

/// `GET /admin/audit` (admins): the audit trail, newest first; for an admin
/// of an organisation, what its own operators did. Filters:
/// `operator`, `action`, `target`; paging: `limit` and `before`.
pub async fn list_audit(
    State(state): State<AppState>,
    operator: Operator,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Vec<OperatorAction>>, ApiError> {
    let mut filter = query.into_filter()?;
    filter.org = operator.scope.org_name().map(str::to_owned);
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
