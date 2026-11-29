# Hardened runtime example:
#   docker run --read-only --cap-drop=ALL --cap-add=NET_BIND_SERVICE \
#     --security-opt=no-new-privileges:true --memory=512m --pids-limit=256 \
#     -v /etc/skymux:/etc/skymux:ro -p 443:443 skymux-relay \
#     --listen 0.0.0.0:443 --ca-cert /etc/skymux/ca.crt \
#     --cert /etc/skymux/relay.crt --key /etc/skymux/relay.key
FROM rust:1.86-slim AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates
RUN cargo build --release --bin skymux && strip /src/target/release/skymux

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder --chmod=0555 /src/target/release/skymux /usr/local/bin/skymux
ENV SKYMUX_ZERO_KNOWLEDGE=true
USER 65532:65532
EXPOSE 443
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/skymux", "relay", "--zero-knowledge"]
