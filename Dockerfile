# cargo-chef so a dependency-only layer survives source edits. Without it
# every push recompiles sqlx, axum and rrule from scratch -- minutes a time.
# `-bookworm`, not the bare `latest-rust-1`, and this is load-bearing. That
# tag is rolling: it moved to a trixie base (glibc 2.38) while the runtime
# stage below stayed on bookworm-slim (glibc 2.36). The build keeps
# succeeding; the binary then dies at startup with
#   libc.so.6: version `GLIBC_2.38' not found
# which is why one caldav replica sat in CrashLoopBackOff on an image whose
# sibling, built before the tag moved, ran fine. Pin the Debian base so the
# builder and the runtime cannot drift apart; the Rust version stays rolling.
FROM lukemathwalker/cargo-chef:latest-rust-1-bookworm AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --bin caldav-rs

# Debian rather than distroless or alpine: sqlx links against the system TLS
# stack, and musl's allocator is markedly slower under the connection churn a
# DAV server produces.
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/caldav-rs /usr/local/bin/caldav-rs
# Not root. Nothing here needs it and a CalDAV server is reachable from the
# internet by design.
RUN useradd --system --uid 10001 caldav
USER 10001
EXPOSE 8099
ENTRYPOINT ["/usr/local/bin/caldav-rs"]
