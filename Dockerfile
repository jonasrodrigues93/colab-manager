# syntax=docker/dockerfile:1

# ---- build ----------------------------------------------------------------
FROM rust:1.100.1-slim-trixie AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config libdbus-1-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked --bin colab-managerd --bin cm \
 && install -D -m 0755 target/release/colab-managerd /out/colab-managerd \
 && install -D -m 0755 target/release/cm /out/cm \
 && /out/colab-managerd --bundle-assets

# ---- runtime --------------------------------------------------------------
FROM python:3.13-slim-trixie
ARG COLAB_CLI_VERSION=0.8.1
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      openssh-client libdbus-1-3 ca-certificates tini \
 && rm -rf /var/lib/apt/lists/* \
 && python -m venv /opt/colab \
 && /opt/colab/bin/pip install --no-cache-dir "google-colab-cli==${COLAB_CLI_VERSION}" \
 && useradd --uid 1000 --create-home --home-dir /data cm \
 && install -d -o cm -g cm /app

# Binaries plus the web assets bundled at build time (/app/assets).
COPY --from=build --chown=cm:cm /out/ /app/

ENV HOME=/data \
    PATH=/app:/opt/colab/bin:$PATH \
    COLAB_BIN=/opt/colab/bin/colab \
    CM_HOST=0.0.0.0 \
    CM_PORT=3840 \
    CM_PORT_RANGE=18000-18019

USER cm
WORKDIR /data
VOLUME ["/data"]
EXPOSE 3840 18000-18019

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD ["python", "-c", "import urllib.request,sys; sys.exit(0 if urllib.request.urlopen('http://127.0.0.1:3840/api/v1/health', timeout=3).status == 200 else 1)"]

ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["colab-managerd"]
