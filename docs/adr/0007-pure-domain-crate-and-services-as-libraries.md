# 0007. A pure `domain` crate, and services built as libraries

[← All decisions](README.md)

**Status:** Accepted

## Context

The coordinator and the worker must agree exactly on several formats: token claims, NATS subjects, the alert payload, control messages and the WebSocket protocol. If each side has its own copy, they drift. The routing and geometry code is also the part most worth testing thoroughly, and it should be testable without Postgres, Redis or NATS.

## Decision

- The **`domain` crate** holds all of that and has no I/O framework dependencies: geometry and routing, alerts, tokens and operator keys, and the wire protocol.
- `infra` holds the adapters for Postgres, Redis and NATS.
- `api-coordinator` and `fanout-worker` are **libraries with a thin `main`**: the binary only reads configuration and calls the library.

## Consequences

- Issuer and verifier, and publisher and subscriber, use one implementation and cannot diverge.
- The property tests and fuzz targets exercise the real routing, protocol and token code directly ([Testing](../testing.md)).
- The end-to-end tests start the real coordinator and worker inside the test process, against containers, without building or launching binaries.
- The crates expose a somewhat larger public API than binaries alone would, and there is a little more indirection.
