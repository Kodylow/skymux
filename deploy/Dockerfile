# SkyMux relay with automatic HTTPS, in one container.
#
#   docker build -f deploy/Dockerfile -t skymux-relay .
#   docker build -f deploy/Dockerfile -t skymux-relay:express --target express .
#
# The second also loads Express pages, and has the browser that runs the scripts of some of them.
# deploy/install.sh runs this for you. To run it by hand, see deploy/compose.yaml.
# With arguments, the container runs that skymux command alone, without HTTPS in front.

FROM rust:1.97-alpine3.23 AS relay
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# relay-image.yml sets this to dev on pull requests, which only test that the image builds and starts.
ARG PROFILE=release
RUN cargo build --profile "$PROFILE" --locked --bin skymux \
    && install -s -m 0755 target/*/skymux /skymux

# The official binary may bind low ports through a file capability, and Linux refuses to start it
# once that capability is dropped. This image uses high ports, so a plain copy sheds it.
FROM caddy:2.11-alpine AS caddy
RUN cat /usr/bin/caddy > /caddy && chmod 0755 /caddy

# Debian, because Alpine has no package for the headless shell, and a full Chromium does not work.
FROM debian:trixie-slim AS express
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates chromium-headless-shell curl fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 65532 -g 65532 -m 0700 /data
COPY --from=relay /skymux /usr/local/bin/skymux
COPY --from=caddy /caddy /usr/local/bin/caddy
COPY --chmod=0755 deploy/image/ /usr/local/bin/
VOLUME /data
ENV XDG_DATA_HOME=/data XDG_CONFIG_HOME=/data \
    SKYMUX_EXPRESS_PAGES=true SKYMUX_EXPRESS_BROWSER=/usr/lib/chromium/chromium-headless-shell
USER 65532:65532
EXPOSE 8080 8443
HEALTHCHECK --interval=30s --timeout=6s --start-period=120s --start-interval=2s CMD ["healthy"]
ENTRYPOINT ["relay-start"]

FROM alpine:3.23
RUN apk add --no-cache ca-certificates curl \
    && install -d -o 65532 -g 65532 -m 0700 /data
COPY --from=relay /skymux /usr/local/bin/skymux
COPY --from=caddy /caddy /usr/local/bin/caddy
COPY --chmod=0755 deploy/image/ /usr/local/bin/

# Tokens and certificates live here, so replacing the container keeps every pairing.
VOLUME /data
ENV XDG_DATA_HOME=/data XDG_CONFIG_HOME=/data
USER 65532:65532
EXPOSE 8080 8443
HEALTHCHECK --interval=30s --timeout=6s --start-period=120s --start-interval=2s CMD ["healthy"]
ENTRYPOINT ["relay-start"]
