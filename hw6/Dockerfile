FROM rust:1.95-slim-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake build-essential zlib1g-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY schemas schemas
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/app/target cargo build --locked -j4 && cp target/debug/smart-warehouse /tmp/smart-warehouse
FROM debian:bookworm-slim
COPY --from=build /tmp/smart-warehouse /usr/local/bin/
USER 10001
ENTRYPOINT ["smart-warehouse"]
