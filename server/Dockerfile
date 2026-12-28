FROM rust:1.88-slim-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd -m -s /usr/sbin/nologin -u 10001 appuser && mkdir -p /data && chown appuser:appuser /data
COPY --from=builder /app/target/release/violetterm-server /usr/local/bin/violetterm-server
USER appuser
ENV LISTEN_ADDR=0.0.0.0:8787 DB_PATH=/data/sync.db
VOLUME ["/data"]
EXPOSE 8787
CMD ["violetterm-server"]
