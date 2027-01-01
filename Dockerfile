# syntax=docker/dockerfile:1

ARG RUST_VERSION=1.80.1

FROM rust:${RUST_VERSION}-bookworm AS builder
WORKDIR /src

# Cargo.lock makes dependency resolution reproducible. No credentials or
# runtime data are copied into this stage.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release --bin openresponsor

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 openresponsor \
    && useradd --system --uid 10001 --gid openresponsor \
        --home-dir /var/lib/openresponsor --no-create-home openresponsor \
    && mkdir -p /var/lib/openresponsor \
    && chown -R openresponsor:openresponsor /var/lib/openresponsor

COPY --from=builder /src/target/release/openresponsor /usr/local/bin/openresponsor

ENV OPENRESPONSOR_DATA_DIR=/var/lib/openresponsor \
    OPENRESPONSOR_LISTEN=127.0.0.1:8787 \
    OPENRESPONSOR_ALLOW_REMOTE=false

WORKDIR /var/lib/openresponsor
VOLUME ["/var/lib/openresponsor"]
EXPOSE 8787
STOPSIGNAL SIGTERM

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --fail --silent --show-error http://127.0.0.1:8787/healthz || exit 1

USER openresponsor:openresponsor
ENTRYPOINT ["/usr/local/bin/openresponsor"]
CMD ["serve"]
