FROM rust:1.76 as builder
WORKDIR /src
COPY . .
RUN cargo build -p router --release

FROM debian:bookworm-slim
WORKDIR /app
COPY --from=builder /src/target/release/router /app/router
EXPOSE 18081
ENTRYPOINT ["/app/router"]
