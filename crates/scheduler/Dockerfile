FROM rust:1.76 as builder
WORKDIR /src
COPY . .
RUN cargo build -p scheduler --release

FROM debian:bookworm-slim
WORKDIR /app
COPY --from=builder /src/target/release/scheduler /app/scheduler
ENTRYPOINT ["/app/scheduler"]
