# syntax=docker/dockerfile:1
#
# printlab builds into ONE binary: the page, the script and the stylesheet are
# embedded with include_str!, so the runtime image carries no assets, no
# node_modules, and no build tooling.

FROM rust:1-slim-bookworm AS builder
WORKDIR /src

# Manifests first: this layer only rebuilds when a Cargo.toml changes, which is
# the difference between a 10-second rebuild and a 4-minute one.
COPY Cargo.toml Cargo.lock ./
COPY crates/pl-causal/Cargo.toml crates/pl-causal/
COPY crates/pl-config/Cargo.toml crates/pl-config/
COPY crates/pl-diagnose/Cargo.toml crates/pl-diagnose/
COPY crates/pl-gcode/Cargo.toml crates/pl-gcode/
COPY crates/pl-ledger/Cargo.toml crates/pl-ledger/
COPY crates/pl-llm/Cargo.toml crates/pl-llm/
COPY crates/pl-loop/Cargo.toml crates/pl-loop/
COPY crates/pl-measure/Cargo.toml crates/pl-measure/
COPY crates/pl-moonraker/Cargo.toml crates/pl-moonraker/
COPY crates/pl-orca/Cargo.toml crates/pl-orca/
COPY crates/pl-patterns/Cargo.toml crates/pl-patterns/
COPY crates/pl-printers/Cargo.toml crates/pl-printers/
COPY crates/pl-web/Cargo.toml crates/pl-web/
COPY crates/printlab/Cargo.toml crates/printlab/

# Stub sources so the dependency graph resolves, then fetch. The real code
# arrives with the next COPY, and `touch` makes it newer than these stubs:
# `COPY` preserves mtimes, so without it cargo considers the stub build fresh,
# "succeeds" in one second, and the image ships a `printlab` that is literally
# `fn main() {}` — exits 0, prints nothing, and only fails at the health check.
RUN mkdir -p /tmp/stub/src && printf 'fn main() {}\n' > /tmp/stub/src/main.rs \
    && for d in crates/*/; do mkdir -p "$d/src" && : > "$d/src/lib.rs"; done \
    && mkdir -p crates/printlab/src crates/pl-web/static \
    && cp /tmp/stub/src/main.rs crates/printlab/src/main.rs \
    && : > crates/pl-web/static/index.html \
    && cargo fetch --locked

COPY crates crates
RUN find crates -type f -exec touch {} +

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin printlab \
    && ./target/release/printlab help | grep -q COMMANDS \
    && cp /src/target/release/printlab /printlab

FROM debian:bookworm-slim AS runtime
# ca-certificates, for an https model endpoint. The printers are plain http on
# the LAN. No curl: `printlab ping` is the health check, and it already lives in
# the binary.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && useradd --system --create-home --uid 10001 printlab

COPY --from=builder /printlab /usr/local/bin/printlab
RUN mkdir -p /app/data /config \
    && chown -R printlab:printlab /app /config
WORKDIR /app

USER printlab
ENV PRINTLAB_BIND=0.0.0.0:8130 \
    RUST_LOG=info \
    PRINTLAB_RECORD=/app/data/diagnoses.jsonl
EXPOSE 8130
VOLUME ["/app/data"]

# Ask the listening socket rather than the process table: bound-but-hung is the
# failure worth catching.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["printlab", "ping", "http://127.0.0.1:8130/healthz"]

ENTRYPOINT ["printlab"]
CMD ["serve"]
