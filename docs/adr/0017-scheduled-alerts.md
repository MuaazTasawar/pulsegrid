# 0017. Scheduled alerts

[← All decisions](README.md)

**Status:** Accepted

## Context

Many warnings are known ahead of time: a planned water or power cut, a road closure, a storm forecast for tomorrow morning, a drill. Without scheduling, an operator has to be at the dashboard at the right moment, or an outside cron job has to hold an operator key and call `POST /alerts`. Both fail quietly: nobody notices the missed alert until people complain. The coordinator is stateless and runs as several replicas, so any of them may be down at the moment an alert is due, and none of them may send it twice.

## Decision

- **`POST /alerts` takes `send_at`**, at most 30 days ahead. The alert is stored in `alerts` with the shards its area reaches in `pending_shards`; nothing is published, and the answer is `202`.
- **Every coordinator polls Postgres once a second** for due rows and claims them with `UPDATE ... WHERE id IN (SELECT ... FOR UPDATE SKIP LOCKED)`. A row is taken by one coordinator; the others skip it without waiting. There is no leader to elect and no extra service.
- **The claim marks the alert sent and holds it for a minute.** `sent_at` is set and `retry_at` moves a minute ahead. If the coordinator stops while publishing, another one takes the row once that minute is over. Devices de-duplicate by `id`, so a repeat is harmless; a lost alert is not.
- **Failed shards are tried again** every 5 seconds, with the alert as it is then (an update may have come in), until every shard has it, or it is cancelled or expires. An immediate alert's `207` still leaves the retry to the operator, as before.
- **Before it is due, an alert is changed in place.** No device has it, so `PATCH` overwrites it at revision 1 and can move `send_at` (the expiry moves with it), and a cancellation is not published. The row lock orders a change against the claim: the scheduler sends either the old content or the new.
- **The send time becomes `created_at`.** That is what devices see and what an expiry counts from. Replay reads the stream from the time an alert was *stored*, so an alert sent a little after its `created_at` (after a retry, say) is still replayed to devices whose cursor is past it.

## Consequences

- An alert goes out up to about a second after its time, more while Postgres or NATS is down. During a Postgres outage no scheduled alert is sent at all; they go out when it is back, unless they expired in the meantime.
- Polling costs one indexed query per coordinator per second. The partial index on `retry_at` holds only rows with work left, so it stays small.
- A cancellation that arrives while a coordinator is publishing the alert can reach a device just before the alert itself does. Devices then show an alert that was cancelled. The window is the time one publish takes, a few milliseconds, as for an immediate alert cancelled right after it was sent.
- A coordinator of the previous version neither sends scheduled alerts nor knows their status: it shows them as active, and a `PATCH` through it would send one early. Upgrade every coordinator before scheduling alerts.

## Alternatives

- **A timer in the coordinator that took the request**: simple, but the alert is lost if that replica restarts, which happens on every deploy.
- **Holding the message in NATS until it is due**: it would tie the feature to a NATS server version that supports delayed messages, and changing or cancelling an alert before it is due would need a second mechanism anyway. Postgres already holds the alert and its status.
- **A separate scheduler service with a leader lease**: one more component to deploy and monitor, for what `SKIP LOCKED` already gives.
- **An external cron job calling the API**: needs a key with the dispatcher role outside the system, and its failures are invisible to PulseGrid's metrics and alerts.
