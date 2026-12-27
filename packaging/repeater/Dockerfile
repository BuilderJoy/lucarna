# Multi-stage build for Lucarna's blind single-port repeater (`lucarna --repeater`).
# Build from the repository root:
#   docker build -t lucarna-repeater -f packaging/repeater/Dockerfile .
# Run:
#   docker run -d --name lucarna-repeater --restart unless-stopped -p 443:4443 lucarna-repeater

FROM rust:1-bookworm AS builder
WORKDIR /src

# Install native build dependencies required by eframe/winit crates in the shared Cargo.toml.
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libx11-dev \
    libxcb-render0-dev \
    libxcb-shape0-dev \
    libxcb-xfixes0-dev \
    libxkbcommon-dev \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY assets ./assets
COPY src ./src

RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin lucarna

COPY --from=builder /src/target/release/lucarna /usr/local/bin/lucarna

# A non-root user cannot bind 443, so the container listens on 4443; publish it as 443 on the host.
USER lucarna
EXPOSE 4443

ENTRYPOINT ["/usr/local/bin/lucarna", "--repeater"]
CMD ["--listen", "0.0.0.0:4443", "--max-sessions", "500", "--max-waiting", "2000", "--max-per-ip", "16", "--rate-limit", "20", "--wait-ttl", "900", "--stats-interval", "300"]
