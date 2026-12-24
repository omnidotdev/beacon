# syntax=docker/dockerfile:1

# sqlx 0.9 needs rustc 1.94+; bookworm matches the runtime image below
FROM rust:1.99-slim-bookworm AS builder

WORKDIR /app

# Install build dependencies
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    libasound2-dev \
    curl \
    git \
    && rm -rf /var/lib/apt/lists/*

# Copy manifests first for layer caching (Cargo.lock pins the git dependencies,
# agent-core included)
COPY Cargo.toml Cargo.lock ./

# Create dummy src to build dependencies
RUN mkdir src && echo "fn main() {}" > src/main.rs && echo "pub fn dummy() {}" > src/lib.rs
RUN cargo build --release || true
RUN rm -rf src target/release/deps/beacon* target/release/.fingerprint/beacon*

# Copy source and personas (needed at compile time for include_str!)
COPY src ./src
COPY personas ./personas
RUN touch src/lib.rs && cargo build --release

# Runtime
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y \
    ca-certificates \
    libasound2 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/beacon /usr/local/bin/beacon

# Copy personas (must be in build context)
COPY personas /etc/beacon/personas

ENV RUST_LOG=info
ENV BEACON_PERSONAS_DIR=/etc/beacon/personas
ENV BEACON_DISABLE_VOICE=true
# Listen on every interface: publishing the port is the choice to expose it
ENV BEACON_API_HOST=0.0.0.0

EXPOSE 18789 18790

CMD ["beacon"]
