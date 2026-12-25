# 0021. Several organisations on one deployment

[← All decisions](README.md)

**Status:** Accepted

## Context

A deployment had one owner. Every operator saw every alert and every device, and every alert went to every device in its area. Two city authorities, or a company and its contractor, that wanted to share the servers had to trust each other with everything, or run two deployments.

## Decision

- **An organisation is a name**, such as `acme`: 1 to 32 lower-case letters, digits and `-`. There is no list of them to manage. It is given to an operator in `OPERATOR_API_KEYS` (`ann;org=acme:<key>`), and what that operator makes belongs to it.
- **A device belongs to the organisation of the enrolment key it registered with.** It cannot choose or change it. A device that registered without a key, or with a key of no organisation, belongs to none.
- **An alert of an organisation reaches only its devices.** An alert of no organisation reaches every device, also those of organisations: a deployment run by a national service can warn everyone.
- **An operator without an organisation runs the whole deployment**, as every operator did before. They see everything and may make alerts and enrolment keys for any organisation by naming it (`"org": "acme"`).
- **An operator of an organisation sees and changes only what belongs to it**: alerts, devices, enrolment keys, the live stream and its operators' entries in the audit trail. Anything else is answered `404`, as if it did not exist. What concerns everyone (ending all dashboard sessions, asking a worker who holds a device) is `403`.
- **The worker decides who gets an alert** from the device's record in Redis, which the coordinator writes, never from what the device says. Alerts of all organisations share the subjects and the stream of a shard.
- **A replay filters by organisation while it reads.** It keeps the newest 500 alerts of a shard, and these are the newest 500 *for this device*, so one organisation that sends a lot cannot push out what another's devices missed.

## Consequences

- **Upgrade everything before the first `org=`.** A worker of the version before does not know organisations and would deliver an organisation's alert to every device in the area. The version before also refuses to start with `org=` in its keys, which guards against forgetting this.
- Devices and alerts from before belong to no organisation. [Security](../security.md#several-organisations) says how to hand existing devices to one.
- Organisations share the machines. The limits on requests are per address, not per organisation, so one that sends very many alerts slows the others down.
- `/metrics` counts everything together, and must not be shown to operators of an organisation.
- People who sign in to the dashboard through the identity provider are operators of the whole deployment for now.

## Alternatives

- **A deployment for each organisation**: the strongest separation, and still the right choice where one is required by contract. But each needs its own database, Redis and NATS, and nobody can warn everyone.
- **A subject for each organisation and shard** (`alerts.geo.<org>.<shard>`): workers would subscribe to each organisation in each shard, and an alert for everyone would have to be published to all of them.
- **Row-level security in Postgres**: guards against a forgotten condition in a query, but not in Redis, NATS or the worker, where the delivery is decided. It can be added later.
- **A table of organisations with an API to manage them**: more to run and to secure, for something that so far is only a name.
