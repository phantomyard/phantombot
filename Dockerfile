# syntax=docker/dockerfile:1.7
#
# Builds and tests the engine in a container, without a local Rust toolchain.
# See docker-compose.yml for the commands. Release files are built by
# .github/workflows/engine-files.yml, not here.

FROM rust:1-bookworm
RUN rustup component add clippy rustfmt
# Any user may write the build cache (docker-compose.yml runs as the host user).
RUN mkdir -p /cache/target /cache/cargo && chmod -R 0777 /cache
# The toolchain stays in /usr/local; only downloads and builds go to the cache.
ENV CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target
WORKDIR /repo/app
