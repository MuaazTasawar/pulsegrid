# Contributing to PulseGrid

Thanks for taking the time. This page covers setting up, the checks every change must pass, and the conventions the code follows. The design is explained in [`docs/`](docs/README.md); read the [architecture](docs/architecture.md) and the [decision records](docs/adr/README.md) before changing how the parts fit together.

## Set up

You need:

- **Rust**: `rustup` installs the pinned version (`rust-toolchain.toml`, currently 1.97) the first time you build.
- **Docker** with Compose v2, for the databases and the integration tests.
- **PowerShell** for the scripts in `scripts/` (Windows PowerShell 5.1 or PowerShell 7).

```powershell
docker compose up -d postgres redis nats
.\scripts\gen-secrets.ps1                     # creates .env with real secrets
cargo run -p api-coordinator                  # terminal 1
cargo run -p fanout-worker                    # terminal 2
.\scripts\smoke.ps1                           # end-to-end check against the running services
```

The [README](README.md#getting-started) has the same steps for Linux and macOS.

## Checks a change must pass

CI runs these on every push and pull request ([CI and containers](docs/ci-and-containers.md)); run them locally first:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --exclude integration-tests          # unit and property tests
cargo test -p integration-tests                             # needs Docker
```

If you changed a parser of outside input (client frames, alert payloads, control messages, tokens, operator keys, coordinates), also fuzz the matching target for a few minutes; see [Testing](docs/testing.md#property-tests-and-fuzzing). The `fuzz` crate is outside the workspace and formatted separately: `cargo +nightly-2026-09-01 fmt --manifest-path fuzz/Cargo.toml`.

## Where code goes

| Change | Place |
|---|---|
| Geometry, routing, the wire protocol, tokens, operator keys | `crates/domain`: no I/O, so it can be unit-, property- and fuzz-tested directly |
| Postgres, Redis or NATS access | `crates/infra` |
| An HTTP endpoint | `crates/api-coordinator`: the route in `routes/`, the handler in `handlers/`, the logic in `services/` |
| Anything about sockets, fan-out or replay | `crates/fanout-worker` |
| A test that needs real Postgres, Redis or NATS, or both services | `tests/` (the `integration-tests` crate) |

## Conventions

- **Tests come with the change.** A bug fix gets a test that failed before it. A new rule about inputs is a good property test (`crates/*/tests/properties.rs`).
- **Database changes are new migration files.** Add `migrations/NNNN_<what>.sql` with the next number. Never edit a migration that has been released; the coordinator applies them at startup and records which ones ran.
- **A new setting** is read in the service's `config.rs`, validated there (production mode must refuse unsafe values), added to `.env.example` and `.env.docker.example`, and documented in [Configuration](docs/configuration.md).
- **A new endpoint** is documented in the [API reference](docs/api.md). If it is privileged, it sits behind the operator key, is listed in `tests/security_test.rs`, and records an audit entry if it changes anything.
- **Errors** returned to clients stay generic for 5xx; the detail goes to the log.
- **Keep the docs true.** If a change alters behavior described in `docs/`, update the page in the same change. A decision that shapes the system gets a [decision record](docs/adr/README.md).
- **Dependencies** go in `[workspace.dependencies]` in the root `Cargo.toml` and are used with `.workspace = true`. Add one only when it earns its place.
- **Upgrading Rust** is a deliberate change: `rust-toolchain.toml`, the `toolchain:` lines in `.github/workflows/ci.yml` and the image tag in the `Dockerfile` move together.
- **Commit messages** start with a short summary of what changed and why; mention the area when it helps (`worker: ...`, `ci: ...`).

## Reporting a security problem

Please do not open a public issue. Follow the [security policy](SECURITY.md): report it privately through the repository's **Security** tab (**Report a vulnerability**).

## Licence

By contributing you agree that your contribution is licensed under the [MIT License](LICENSE), like the rest of the project.
