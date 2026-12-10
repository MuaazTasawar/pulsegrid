# 0010. Three fixed operator roles and key expiry, in the key list

[← All decisions](README.md)

**Status:** Accepted

## Context

With [named keys](0008-named-operator-keys-and-audit-trail.md) every operator could do everything: a key handed to someone who only watches the dashboard could also send alerts to every phone in a city, and revoke or delete devices. A key also lived until someone remembered to remove it, so a key given to a contractor or a script for a week stayed valid for years.

## Decision

- Each `OPERATOR_API_KEYS` entry may carry attributes between the name and the key: `name[;role=R][;expires=YYYY-MM-DD]:key`.
- There are **three fixed roles**, each including the ones before it: **viewer** (alerts, the dashboard stream and devices, worker presence), **dispatcher** (also `POST /alerts`), **admin** (also revoke, delete, and the audit trail). A route group declares the least role it needs; a key below it gets `403`.
- **No role means admin**, which is what every key was before, so existing lists keep working unchanged. One name has one role, so the audit trail cannot show the same person at two levels.
- `expires` is a **date**, and the key works through the end of that day in UTC. An expired key gets `401`, the same answer as an unknown key, so a leaked old key tells its finder nothing.
- A misspelt role, an unknown attribute or a bad date **stops the service from starting**. Silently falling back to a bare key would turn a typo into an admin key.
- Refusals of **known** operators (expired, or role too low) are written to the audit trail as `access.denied`, with the role. Unknown keys are not recorded: there is no one to attribute them to, and the rate limit already throttles guessing.
- The coordinator exports, per operator, the moment their **last** key expires. Alerts fire 14 days before and once it has passed. Rotating a key does not fire them, because the newer key's expiry is the one that counts.

## Consequences

- A watcher or a load-testing script can get a key that cannot change anything, and a temporary key ends by itself.
- The matching is unchanged: every key is still compared in constant time, and expiry and role are checked only after the match.
- Roles are coarse. There is no per-route or per-area permission, and no way to give one person dispatch rights for one region only.
- Keys are still static configuration: a new key, a new role or a new expiry needs a restart.

## Alternatives

- **A separate roles variable** (`OPERATOR_ROLES=alice:admin,...`): keeps the key list as it was, but splits one operator's configuration across two places that can disagree.
- **RFC 3339 timestamps for expiry:** finer, but a timestamp contains `:`, which already separates the name from the key. A day is precise enough for key hygiene.
- **Expired keys answer with a distinct message:** friendlier to the operator, but it confirms to whoever holds a leaked key that it was once real. The startup log, the alert and the audit entry tell the operator instead.
- **Single sign-on with fine-grained permissions:** still the long-term answer for the dashboard, and still on the roadmap.
