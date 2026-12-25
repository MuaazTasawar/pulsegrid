use std::sync::Arc;

use domain::AppError;
use infra::db::{AuditFilter, AuditRepository, NewOperatorAction, OperatorAction};

use crate::extractors::operator_auth::Operator;
use crate::metrics::Metrics;

/// The privileged changes that are written to the audit trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditAction {
    AlertDispatch,
    AlertUpdate,
    AlertCancel,
    DeviceRevoke,
    DeviceDelete,
    /// A known operator was refused: an expired key, or a role too low.
    AccessDenied,
    /// Someone signed in to the dashboard through the identity provider.
    SessionStart,
    /// Someone signed out of the dashboard.
    SessionEnd,
    /// An admin ended every dashboard session.
    SessionsRevoke,
    /// An admin made an enrolment key.
    EnrolmentKeyCreate,
    /// An admin revoked an enrolment key (and maybe its devices).
    EnrolmentKeyRevoke,
}

impl AuditAction {
    pub const ALL: [AuditAction; 11] = [
        AuditAction::AlertDispatch,
        AuditAction::AlertUpdate,
        AuditAction::AlertCancel,
        AuditAction::DeviceRevoke,
        AuditAction::DeviceDelete,
        AuditAction::AccessDenied,
        AuditAction::SessionStart,
        AuditAction::SessionEnd,
        AuditAction::SessionsRevoke,
        AuditAction::EnrolmentKeyCreate,
        AuditAction::EnrolmentKeyRevoke,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AuditAction::AlertDispatch => "alert.dispatch",
            AuditAction::AlertUpdate => "alert.update",
            AuditAction::AlertCancel => "alert.cancel",
            AuditAction::DeviceRevoke => "device.revoke",
            AuditAction::DeviceDelete => "device.delete",
            AuditAction::AccessDenied => "access.denied",
            AuditAction::SessionStart => "session.start",
            AuditAction::SessionEnd => "session.end",
            AuditAction::SessionsRevoke => "sessions.revoke",
            AuditAction::EnrolmentKeyCreate => "enrolment_key.create",
            AuditAction::EnrolmentKeyRevoke => "enrolment_key.revoke",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.as_str() == s)
    }
}

/// Records who did what, and reads it back for `GET /admin/audit`.
#[derive(Clone)]
pub struct AuditService {
    repo: AuditRepository,
    metrics: Arc<Metrics>,
}

impl AuditService {
    pub fn new(repo: AuditRepository, metrics: Arc<Metrics>) -> Self {
        Self { repo, metrics }
    }

    /// Records an action that has already happened (or a refusal).
    /// `outcome` is `ok`, `partial`, `scheduled`, `expired` or `forbidden`. The action is never
    /// undone because the record could not be written: the change is real,
    /// so the caller still gets its answer. Instead the failure is logged at
    /// ERROR with every detail (so the log still has the record) and counted
    /// in `pulsegrid_audit_write_failures_total`, which is worth alerting on.
    pub async fn record(
        &self,
        operator: &Operator,
        action: AuditAction,
        target: &str,
        outcome: &str,
    ) {
        let entry = NewOperatorAction {
            operator: &operator.name,
            role: Some(operator.role.as_str()),
            action: action.as_str(),
            target,
            outcome,
            request_id: operator.request_id.as_deref(),
            org: operator.scope.org_name(),
        };
        match self.repo.record(&entry).await {
            Ok(()) => {
                self.metrics.audit_entries_written.inc();
                tracing::info!(
                    operator = %operator.name,
                    role = %operator.role,
                    action = action.as_str(),
                    target,
                    outcome,
                    "operator action"
                );
            }
            Err(e) => {
                self.metrics.audit_write_failures.inc();
                tracing::error!(
                    operator = %operator.name,
                    role = %operator.role,
                    action = action.as_str(),
                    target,
                    outcome,
                    error = ?e,
                    "operator action NOT written to the audit trail"
                );
            }
        }
    }

    pub async fn list(&self, filter: &AuditFilter) -> Result<Vec<OperatorAction>, AppError> {
        self.repo.list(filter).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_names_round_trip() {
        for action in AuditAction::ALL {
            assert_eq!(AuditAction::parse(action.as_str()), Some(action));
        }
        assert_eq!(AuditAction::parse("alert.delete"), None);
        assert_eq!(AuditAction::parse(""), None);
    }

    #[test]
    fn action_names_fit_the_column() {
        // operator_actions.action is VARCHAR(32).
        for action in AuditAction::ALL {
            assert!(action.as_str().len() <= 32);
        }
    }
}
