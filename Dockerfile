FROM rust:1.95-bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY vendor ./vendor
COPY src ./src
COPY ui ./ui
COPY docs ./docs
COPY assets ./assets

RUN cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /app/target/release/hkgeotiles /usr/local/bin/hkgeotiles

EXPOSE 8080
CMD ["hkgeotiles", "serve", "--no-browser"]
