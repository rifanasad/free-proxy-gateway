# Build stage. rustls everywhere, so no OpenSSL in the builder.
FROM rust:1-bookworm AS build

WORKDIR /src

# The committed lockfile pins every dependency, so the image builds the same
# bytes as CI. `--locked` fails the build instead of silently re-resolving.
COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked

# Runtime stage.
FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/target/release/free-proxy-gateway /usr/local/bin/free-proxy-gateway

# Loopback by default would make the container useless, so bind inside the
# container and let the operator publish the ports.
ENV FPG_BIND=0.0.0.0:8787 \
    FPG_CONNECT_BIND=0.0.0.0:8788 \
    FPG_LOG=info

EXPOSE 8787 8788

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["curl", "-fsS", "-o", "/dev/null", "http://127.0.0.1:8787/healthz"]

ENTRYPOINT ["/usr/local/bin/free-proxy-gateway"]
