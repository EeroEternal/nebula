FROM rust:1.93.1-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends protobuf-compiler && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN --network=none --mount=from=deps,target=/deps,readonly \
    --mount=type=cache,id=nebula-cli-release,target=/src/target \
    cargo --config /deps/config.toml build --frozen --release --bin nebula && cp target/release/nebula /nebula

FROM scratch AS cli-binary
COPY --from=builder /nebula /nebula

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl libstdc++6 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /nebula /usr/local/bin/nebula
RUN ln -s /usr/local/bin/nebula /usr/local/bin/vllm
USER 65532:65532
RUN nebula up --help >/dev/null && vllm --version >/dev/null
EXPOSE 8081
ENTRYPOINT ["nebula"]
CMD ["up"]
