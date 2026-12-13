# syntax=docker/dockerfile:1

ARG RUST_VERSION=1.100.1

# ---- toolchain (always runs natively on the build machine) -----------------
# Rust is cross-compiled for the target platform instead of being built under
# QEMU emulation, which is several times slower for arm64.
FROM --platform=$BUILDPLATFORM rust:${RUST_VERSION}-slim-trixie AS chef
RUN cargo install cargo-chef --locked
WORKDIR /src

# ---- dependency recipe -----------------------------------------------------
FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# ---- build -----------------------------------------------------------------
FROM chef AS build
ARG TARGETARCH
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) echo x86_64-unknown-linux-gnu > /rust-target; deb=amd64 ;; \
      arm64) echo aarch64-unknown-linux-gnu > /rust-target; deb=arm64 ;; \
      *) echo "unsupported TARGETARCH=$TARGETARCH" >&2; exit 1 ;; \
    esac; \
    dpkg --add-architecture "$deb"; \
    apt-get update; \
    pkgs="pkg-config libdbus-1-dev:$deb"; \
    [ "$TARGETARCH" = arm64 ] && pkgs="$pkgs gcc-aarch64-linux-gnu libc6-dev-arm64-cross"; \
    apt-get install -y --no-install-recommends $pkgs; \
    rm -rf /var/lib/apt/lists/*; \
    rustup target add "$(cat /rust-target)"
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar \
    PKG_CONFIG_ALLOW_CROSS=1 \
    PKG_CONFIG_PATH_aarch64_unknown_linux_gnu=/usr/lib/aarch64-linux-gnu/pkgconfig \
    PKG_CONFIG_PATH_x86_64_unknown_linux_gnu=/usr/lib/x86_64-linux-gnu/pkgconfig

# Dependencies only: this layer is reused until Cargo.toml / Cargo.lock change.
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --target "$(cat /rust-target)" --recipe-path recipe.json

COPY . .
RUN T="$(cat /rust-target)" \
 && cargo build --release --locked --target "$T" --bin colab-managerd --bin cm \
 && install -D -m 0755 "target/$T/release/colab-managerd" /out/colab-managerd \
 && install -D -m 0755 "target/$T/release/cm" /out/cm

# ---- runtime ---------------------------------------------------------------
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

COPY --from=build --chown=cm:cm /out/ /app/

# Bundle the web assets next to the binary. The bundler reads the crate
# sources the binary was built from, so mount them from the build stage.
RUN --mount=type=bind,from=build,source=/usr/local/cargo/registry,target=/usr/local/cargo/registry \
    --mount=type=bind,from=build,source=/src,target=/src \
    /app/colab-managerd --bundle-assets \
 && chown -R cm:cm /app/assets

ENV HOME=/data \
    PATH=/app:/opt/colab/bin:$PATH \
    COLAB_BIN=/opt/colab/bin/colab \
    CM_HOST=0.0.0.0 \
    CM_PORT=3840 \
    CM_PORT_RANGE=18000-18019 \
    CM_SECRETS_BACKEND=sqlite

USER cm
WORKDIR /data
VOLUME ["/data"]
EXPOSE 3840 18000-18019

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD ["python", "-c", "import urllib.request,sys; sys.exit(0 if urllib.request.urlopen('http://127.0.0.1:3840/api/v1/health', timeout=3).status == 200 else 1)"]

ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["colab-managerd"]
