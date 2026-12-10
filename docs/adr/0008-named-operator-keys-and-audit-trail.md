# 0008. Named operator keys and an audit trail of privileged actions

[← All decisions](README.md)

**Status:** Accepted; extended by [0010](0010-operator-roles-and-key-expiry.md), which adds roles and expiry

## Context

Dispatching an alert, revoking a device and deleting one are privileged. With one shared operator key there is no way to say who did what, and changing the key means every operator is locked out at once. A full identity system (login, single sign-on, roles) is a large piece of work for a system that is operated by a few people.

## Decision

- `OPERATOR_API_KEYS` holds **named keys** (`name:key`). An entry without a name is called `operator-N`. Two keys may share a name, which is how a key is rotated without a gap: add the new key under the same name, move clients over, remove the old one.
- A key is matched in **constant time**, and the comparison runs over every configured key without stopping early, so timing reveals neither whether a key matched nor which one.
- Every alert dispatch, revocation and deletion is written to the **`operator_actions`** table with the operator's name, the target, the outcome and the request id, and can be read through `GET /admin/audit`. The operator's name is on every log line of the request. Old entries are removed after `AUDIT_RETENTION_DAYS` (default 730).
- A failed audit write is logged and counted in a metric, but does not undo or fail the action itself.

## Consequences

- Every change can be traced to a named operator, and a key can be rotated without downtime.
- The names are only as trustworthy as whoever hands out the keys: there is no login, no roles and no expiry, and reads are not audited.
- Keys are static secrets in the environment, so adding or removing one needs a restart.
- Because a failed audit write does not block the action, an alert can go out with no audit entry; the metric shows when that happens.

## Alternatives

- **Single sign-on with roles:** the right long-term answer and on the roadmap, but much larger.
- **Failing the action when the audit write fails:** a stronger guarantee for the trail, but an emergency alert could then be blocked by an audit-table problem.
