FROM debian:trixie-slim AS binaries

ARG TARGETARCH
ARG DEBIAN_FRONTEND=noninteractive
ARG VERA_VERSION=2.6.0

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl python3 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY revera-*-unknown-linux-musl.tar.gz* ./
COPY scripts/install-vera.sh ./

# Both tools come from release archives; no compilation happens in this image.
# install-vera.sh picks the Vera build from uname -m (QEMU reports the target).
RUN set -eu; \
    case "$TARGETARCH" in \
      amd64) arch=x86_64 ;; \
      arm64) arch=aarch64 ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    archive="revera-${arch}-unknown-linux-musl.tar.gz"; \
    sha256sum -c "$archive.sha256"; \
    mkdir -p /out /build/revera; \
    tar -xzf "$archive" -C /build/revera revera; \
    install -m755 /build/revera/revera /out/revera; \
    ./install-vera.sh "$VERA_VERSION" /out

FROM debian:trixie-slim

LABEL org.opencontainers.image.source="https://github.com/VeraTools/revera" \
      org.opencontainers.image.description="Self-hosted Revera pull request reviewer" \
      org.opencontainers.image.licenses="MIT"

ARG DEBIAN_FRONTEND=noninteractive

RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates bubblewrap util-linux tini \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 revera \
    && useradd --uid 10001 --gid revera --home-dir /data --no-create-home --shell /usr/sbin/nologin revera \
    && mkdir -p /data \
    && chown revera:revera /data

COPY --from=binaries /out/revera /out/vera /usr/local/bin/
COPY LICENSE /usr/share/doc/revera/LICENSE

ENV HOME=/data XDG_CACHE_HOME=/data/cache \
    REVERA_DATA_DIR=/data REVERA_LISTEN=0.0.0.0:8080
USER 10001:10001
VOLUME /data
EXPOSE 8080
# tini reaps orphaned descendants (revera would otherwise run as PID 1).
ENTRYPOINT ["tini", "--", "revera", "serve"]
