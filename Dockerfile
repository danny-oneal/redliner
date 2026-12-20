# syntax=docker/dockerfile:1
# Multi-stage build for the `redliner` CLI, with `redliner-import` alongside
# (docker run --entrypoint redliner-import <image> openapi <spec-url>).
# cargo-chef caches dependency compilation; the runtime is a distroless,
# nonroot image (glibc + CA certs, no shell or package manager).
#
# The default target builds from source. release.yml publishes the `release`
# target instead, which packages the binaries it has already built.

FROM gcr.io/distroless/cc-debian12:nonroot AS runtime
# Default CWD so a relative report.dir (default "reports") resolves under the
# writable /tmp (emptyDir in the Job) instead of the read-only root.
WORKDIR /tmp
# `docker stop` and a deleted pod stop a run like Ctrl-C does: no new requests,
# then the partial summary. As PID 1, redliner would ignore the default SIGTERM.
STOPSIGNAL SIGINT
ENTRYPOINT ["/usr/local/bin/redliner"]

# Build context: <os>/<arch>/{redliner,redliner-import} per platform.
FROM runtime AS release
ARG TARGETPLATFORM
COPY ${TARGETPLATFORM}/redliner ${TARGETPLATFORM}/redliner-import /usr/local/bin/

FROM rust:1.99-slim-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
# Compile dependencies as a cached layer, keyed only on recipe.json.
RUN cargo chef cook --release --recipe-path recipe.json
# Now the real sources; only this layer rebuilds on a code change.
COPY . .
RUN cargo build --release -p redliner -p redliner-import --locked

FROM runtime
COPY --from=builder /app/target/release/redliner /app/target/release/redliner-import /usr/local/bin/
