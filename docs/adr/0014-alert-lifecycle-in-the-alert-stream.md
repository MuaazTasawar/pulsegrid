# 0014. Updates and cancellations travel the same way as alerts

[← All decisions](README.md)

**Status:** Accepted

## Context

An alert could be sent but not corrected or called off. A wrong or outdated warning stayed on people's screens, and a device that reconnected within the hour was even sent it again. The news that an alert changed must reach the devices that have it, including those that are offline when it happens, and must not confuse devices and workers of an older version during a rolling deploy.

## Decision

- **An update is the same alert published again** with the same `id`, a higher `revision` and an `updated_at`, to the same subjects. Devices keep the highest revision they have seen. The area cannot change: a different area has other shards and other devices, so it needs a cancellation and a new alert.
- **A cancellation is a small message, `alert_cancelled`, on the same subjects.** Workers send it to every device connected in the shard, not only to those inside the circle, because a device may have received the alert and moved since. A device that does not know the id ignores it.
- **Both are stored in the `ALERTS` stream like an alert**, so replay covers devices that were away. Replay sends only what still applies: the newest revision of each alert, nothing that has expired, and for a cancelled alert only the cancellation.
- **Expiry is a time in the alert** (`expires_at`). Devices stop showing the alert at that moment by themselves; nothing is sent when it passes.
- **Postgres decides.** An update is one statement that applies only while the alert is neither cancelled nor expired, and it assigns the revision. So two updates at once get two revisions, and none can follow a cancellation. Anything else is a `409`.
- **A change that did not reach every shard answers `207`**, as for an alert. The same request can be sent again: cancelling twice keeps the first time and reason and publishes them again.

## Consequences

- Nothing new to run, and no new subscription in the worker. The order of events within a shard is the order in the stream.
- The new JSON fields are left out when they are not used, so an ordinary alert looks exactly as it did before. An older device that removes duplicates by `id` ignores updates. An older worker passes updates on and counts a cancellation as an invalid message.
- A device that received an alert and then moved to a shard the alert did not target does not hear of the cancellation. Neither does a device that is away for longer than the stream keeps messages (`ALERT_STREAM_MAX_AGE_SECS`). Giving alerts an expiry limits both cases.
- An update and a cancellation made at the same moment can arrive in either order. Devices must ignore an alert they know was cancelled.
- Expiry depends on the device's clock.

## Alternatives

- **A separate subject or stream for changes:** two sources to read and put in order on every replay, for no gain.
- **Per-device messages to those that received the alert:** exact, but nothing records which device received which alert, and recording it would cost a write per delivery.
- **Deleting the alert from the stream:** stops replay of it, but tells nobody who already has it.
