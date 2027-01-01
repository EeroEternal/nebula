FROM debian:bookworm-slim
ARG NEBULA_REV
ARG XENGINE_REV
ARG XENGINE_DIGEST
ARG XENGINE_VERSION=1.7.9
LABEL org.opencontainers.image.title="Nebula + XEngine for ZW810E" \
      org.opencontainers.image.revision="${NEBULA_REV}" \
      org.opencontainers.image.version="3.0.0" \
      xengine.revision="${XENGINE_REV}" xengine.version="${XENGINE_VERSION}" \
      xengine.backend="sail" xengine.source_digest="${XENGINE_DIGEST}" \
      nebula.runtime="licensed SAIL 2.2.1 /usr volume"
COPY --from=gateway /nebula /opt/nebula/bin/nebula
RUN ln -s /opt/nebula/bin/nebula /opt/nebula/bin/vllm
COPY deploy/vllm_shim /opt/nebula/vllm_shim
COPY --from=xe /opt/xengine /opt/xengine
COPY --from=xe /etc/xengine /etc/xengine
COPY LICENSE /opt/nebula/LICENSE
COPY deploy/zw810e/start deploy/zw810e/health.py /opt/nebula/
ENV LD_LIBRARY_PATH=/usr/local/lib PATH="/opt/nebula/bin:/opt/xengine/bin:${PATH}" \
    XENGINE_BACKEND=sail XENGINE_WORKER_ROOT=/opt/xengine/worker \
    WORLD_SIZE=8 MODEL_UID=qwen4-35b-a3b \
    PYTHONUNBUFFERED=1 PYTHONDONTWRITEBYTECODE=1 \
    TRITON_CACHE_DIR=/cache/triton XDG_CACHE_HOME=/cache HF_HOME=/cache/hf TORCH_EXTENSIONS_DIR=/cache/torch \
    XENGINE_SAIL_AR_ALGO=ring4_icn XENGINE_SAIL_AR_BLOCKS=64 XENGINE_SAIL_AR_THREADS=512 \
    NCCL_IB_DISABLE=1 NCCL_SOCKET_IFNAME=lo
RUN --network=none nebula version && nebula up --help | grep -q -- '--launch-xengine' && \
    xe-server serve --help >/dev/null && cd /opt/xengine/worker/third_party && sha256sum -c evokernels.sha256
RUN mkdir -p /etc/alternatives && ln -s /usr/bin/gcc /etc/alternatives/cc && ln -s /usr/bin/g++ /etc/alternatives/c++
WORKDIR /opt/nebula
EXPOSE 8081
STOPSIGNAL SIGINT
HEALTHCHECK --interval=15s --timeout=6s --start-period=30m --retries=3 CMD ["/usr/local/bin/python3", "/opt/nebula/health.py"]
ENTRYPOINT ["/bin/bash", "/opt/nebula/start"]
CMD ["serve"]
