FROM public.ecr.aws/docker/library/rust:1.100.1-alpine3.24 AS builder

RUN apk add --no-cache musl-dev openssl-dev openssl-libs-static

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --locked --release

FROM public.ecr.aws/docker/library/alpine:3.25.0

RUN apk add --no-cache ca-certificates tzdata curl

RUN addgroup -g 1000 updater && \
    adduser -u 1000 -G updater -s /bin/sh -D updater

RUN mkdir -p /app/config && \
    chown -R updater:updater /app

COPY --from=builder /app/target/release/docker-compose-updater /usr/local/bin/docker-compose-updater

USER updater
WORKDIR /app
EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8080/updates"]

CMD ["docker-compose-updater", "--config", "/app/config/config.yaml", "start"]
