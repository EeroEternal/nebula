FROM rust:1.76 as builder
WORKDIR /src
COPY . .
RUN cargo build -p bff --release

FROM debian:bookworm-slim
WORKDIR /app
COPY --from=builder /src/target/release/bff /app/bff
EXPOSE 18090
ENTRYPOINT ["/app/bff"]
