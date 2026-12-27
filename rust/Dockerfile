# syntax=docker/dockerfile:1.7
# Build from the repository root (the Web UI in ./static is compiled into the binary):
#   docker build -f rust/Dockerfile -t mock-onvif .

# ── Builder ────────────────────────────────────────────────────────────────
FROM rust:1-slim-bookworm AS builder
WORKDIR /src
COPY rust/Cargo.toml rust/Cargo.lock rust/
COPY rust/src rust/src
COPY static static
# Cache mounts keep the crate registry and build output across builds; the
# binary is copied out because the mount is not part of the layer.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/rust/target \
    cargo build --release --locked --manifest-path rust/Cargo.toml \
 && cp rust/target/release/mock-onvif /mock-onvif

# ── Runtime ────────────────────────────────────────────────────────────────
FROM debian:bookworm-slim AS runtime

#   ffmpeg          → transcode + RTSP push
#   iproute2        → per-camera IPs (`ip addr` / `ip link`)
#   isc-dhcp-client → macvlan DHCP mode only
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg iproute2 isc-dhcp-client \
 && rm -rf /var/lib/apt/lists/*

# Non-root by default. Per-camera IP modes override this with `user: "0"`
# because changing interfaces needs root inside the network namespace.
RUN groupadd --system --gid 10001 mockcam \
 && useradd  --system --uid 10001 --gid mockcam \
            --no-create-home --shell /usr/sbin/nologin mockcam

COPY --from=builder /mock-onvif /usr/local/bin/mock-onvif

WORKDIR /app
RUN mkdir -p data/videos data/snapshots logs/ffmpeg \
 && chown -R mockcam:mockcam data logs
USER mockcam

EXPOSE 9999
EXPOSE 12000-12999

HEALTHCHECK --interval=30s --timeout=10s --start-period=10s --retries=3 \
    CMD ["mock-onvif", "healthcheck"]

CMD ["mock-onvif"]
