FROM rust:1.76 AS builder
WORKDIR /src
COPY . .
RUN cargo build -p meta --release --bin metad

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /src/target/release/metad /app/metad
EXPOSE 2380
HEALTHCHECK --interval=5s --timeout=5s --retries=10 CMD curl -fsS http://127.0.0.1:2380/healthz || exit 1
ENTRYPOINT ["/app/metad"]
