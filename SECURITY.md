# Security policy

PulseGrid is a portfolio project maintained by one person. It is not a production emergency-alert system, but security problems are taken seriously and fixed on `main`.

## Supported versions

Only the latest `main` is supported. Container images are published as `ghcr.io/muaaztasawar/pulsegrid:sha-<commit>` and `:latest`; fixes go into a new image, not into old tags.

## Reporting a vulnerability

Please **do not open a public issue**. Report it privately through the repository's **Security** tab → **Report a vulnerability** (GitHub private vulnerability reporting).

A useful report includes:

- what is affected (endpoint, message type, script or deployment file) and the commit you tested;
- steps to reproduce, or a proof of concept;
- what an attacker gains.

Reports are handled on a best-effort basis. You will get an answer in the advisory thread, and the fix is credited to you in the advisory unless you prefer otherwise.

## Scope

In scope:

- the coordinator and the worker: authentication of devices and operators, tickets, revocation, rate limiting, input handling, the WebSocket protocol;
- the dashboard (it handles an operator key);
- the Dockerfile, the Compose files and the scripts in `deploy/`.

Out of scope:

- the limitations already documented in [Security](docs/security.md#what-is-not-covered), such as a leaked enrolment key registering devices until it is revoked, unless you find a way to go beyond what is described there;
- denial of service by sheer volume against a deployment without the rate limits;
- vulnerabilities in dependencies that do not affect PulseGrid (report those upstream).

## What is already in place

- [Security model](docs/security.md): device tokens, one-time WebSocket tickets, constant-time operator key checks, revocation, audit trail, rate limits, production-mode checks.
- Automated checks on every change ([CI and containers](docs/ci-and-containers.md)): `cargo audit` against the RustSec database (also weekly), a Trivy scan of the image before it is published, fuzzing of every parser of outside input, and Dependabot updates for the CI actions, which are pinned to commit SHAs.
