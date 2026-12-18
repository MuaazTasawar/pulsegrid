# 0015. Enrolment keys for device registration

[← All decisions](README.md)

**Status:** Accepted

## Context

Anyone who could reach the coordinator could register devices, limited only by the per-address rate limit. A stranger could fill the database with fake devices, which then show up in alert counts and on the dashboard. Registration has to be limited to the devices an organisation actually hands out, without making each device carry its own pre-made identity, and without breaking development and load tests that register thousands of devices.

## Decision

- **An admin makes an enrolment key per batch of devices** (`POST /admin/enrolment-keys`) and the device sends it in `X-Enrolment-Key` when it registers. The key is `pgek_` and 32 random bytes, a prefix that makes it easy to spot in a leak and for secret scanners to find.
- **Only a SHA-256 hash is stored.** The key appears in the answer that makes it and nowhere else. A fast hash is enough because the key is random and long, so it cannot be guessed, and the lookup stays one indexed query.
- **A key can expire, can be limited to a number of devices, and can be revoked.** The device is inserted in the same transaction that counts it against the key, under the key's row lock, so the limit holds exactly when many devices register at once. Deleting a device does not give its place back, so the limit is on registrations made.
- **Revoking a key stops new registrations only**, unless the admin asks for `revoke_devices`: then the devices that used the key are revoked in the same transaction and told, as for a single revocation. A leaked key can be cleaned up in one call.
- **`DEVICE_ENROLMENT` chooses**: `key` (the default in production) or `open` (the default otherwise). In open mode a key that is sent is still checked and counted, so devices can be moved to keys before the mode changes.
- **A refusal is `401` and does not say why**: missing, unknown, revoked, expired and used up look the same, and a malformed key is refused without asking the database. A metric counts refusals as `missing` or `invalid`.
- Making and revoking keys is written to the audit trail.

## Consequences

- One more table and a column on `devices` (migration 0007), and one more query per registration.
- An existing production deployment that upgrades needs either a key for new devices or `DEVICE_ENROLMENT=open`. Devices registered before keep working.
- A key is shared by every device of its batch, so one copy is enough to register devices until it is revoked, expires or runs out. Limits and expiry keep that window small.
- Keys are managed through the API; the dashboard has no page for them yet.

## Alternatives

- **One pre-made identity per device** (a device certificate or a token per unit): the strongest option, but it needs a factory or provisioning step for every device, which this project has no way to run.
- **Keys in the configuration**, like operator keys: changing one would need a restart, and there would be nowhere to count registrations.
- **A slow password hash** (Argon2) for the key: the key is random, so it only adds work to every registration.
- **Closing registration entirely** and registering devices through an admin call: every install would need an operator.
