# syntax=docker/dockerfile:1.7

# One image holds both binaries; Compose chooses which one runs with `command:`
# (api-coordinator or fanout-worker). A separate target, `loadgen`, holds the
# load generator.
#
# The builder image's Rust version must match rust-toolchain.toml (1.97).

FROM rust:1.97-slim-bookworm AS builder
WORKDIR /app
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/*
COPY . .
# The image already contains the pinned compiler. Without this line rustup
# would read rust-toolchain.toml and download its components again.
RUN rm -f rust-toolchain.toml
# BuildKit cache mounts keep the downloaded crates and the compiled dependencies
# between builds, so a rebuild only recompiles what changed. The mounts are not
# part of the image, so the binaries are copied out inside the same step.
# PULSEGRID_COMMIT ends up in the pulsegrid_build_info metric; CI passes the
# commit being built. A new value recompiles infra and the two services, not the
# dependencies.
ARG PULSEGRID_COMMIT=unknown
ENV PULSEGRID_COMMIT=${PULSEGRID_COMMIT}
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked -p api-coordinator -p fanout-worker \
 && mkdir -p /out \
 && cp target/release/api-coordinator target/release/fanout-worker /out/

# The load generator, for load tests run inside a cluster (the nightly load
# run in .github/workflows/nightly-load.yml). Built only when asked for:
#   docker build --target loadgen -t pulsegrid-loadgen .
# The default image (the last stage) does not contain it.
FROM builder AS loadgen-builder
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked -p loadgen \
 && mkdir -p /out \
 && cp target/release/loadgen /out/

FROM debian:bookworm-slim AS loadgen
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin pulsegrid
COPY --from=loadgen-builder /out/loadgen /usr/local/bin/loadgen
USER pulsegrid
EXPOSE 9600
ENTRYPOINT ["loadgen"]

FROM debian:bookworm-slim
# The base image is rebuilt only now and then, so Debian security fixes that
# were published after that are missing from it, and a cached copy of the
# layer below would keep serving the old packages. The RUN therefore upgrades
# everything, and CI passes a new value for PACKAGES_REFRESH on every run: a
# changed ARG value is part of the layer's cache key, so the layer is rebuilt.
# (Locally the default value is used, so local builds stay cached.)
ARG DEBIAN_FRONTEND=noninteractive
ARG PACKAGES_REFRESH=manual
RUN echo "package refresh: ${PACKAGES_REFRESH}" \
 && apt-get update \
 && apt-get upgrade -y --no-install-recommends \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin pulsegrid
COPY --from=builder /out/api-coordinator /usr/local/bin/api-coordinator
COPY --from=builder /out/fanout-worker /usr/local/bin/fanout-worker
# Neither binary needs root: ports are above 1024 and nothing is written to disk.
USER pulsegrid
EXPOSE 8090 8081
CMD ["api-coordinator"]
