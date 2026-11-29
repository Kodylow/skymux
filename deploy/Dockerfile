FROM rust:1.86-slim AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates
RUN cargo build --release --bin skymux

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/skymux /usr/local/bin/skymux
USER 65532:65532
EXPOSE 443
ENTRYPOINT ["/usr/local/bin/skymux", "relay"]
