# syntax=docker/dockerfile:1
# Static-musl build, then a small Alpine runtime with docker CLI + curl so the
# daemon can launch jobs and deliver webhooks. The image is a scheduler/worker
# for ONE host: mount the host Docker socket and the artifact root.
FROM rust:1.85-bookworm AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends musl-tools \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-unknown-linux-musl
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# Cross-compile from glibc to musl so host proc macros are not affected by the
# static flag. The result has no dynamic interpreter.
ENV CC_x86_64_unknown_linux_musl=musl-gcc \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-feature=+crt-static"
RUN cargo build --release --locked --target x86_64-unknown-linux-musl
RUN strip target/x86_64-unknown-linux-musl/release/jqinit \
          target/x86_64-unknown-linux-musl/release/jobqd \
          target/x86_64-unknown-linux-musl/release/jobqtop

FROM alpine:3.20
RUN apk add --no-cache ca-certificates curl docker-cli tzdata \
    && addgroup -g 10001 jobque \
    && adduser -D -H -u 10001 -G jobque jobque \
    && mkdir -p /var/lib/jobque /srv/jobque /etc/jobque/defs \
    && chown -R jobque:jobque /var/lib/jobque /srv/jobque /etc/jobque
COPY --from=build /src/target/x86_64-unknown-linux-musl/release/jqinit \
                 /src/target/x86_64-unknown-linux-musl/release/jobqd \
                 /src/target/x86_64-unknown-linux-musl/release/jobqtop /usr/local/bin/
COPY packaging/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod 755 /usr/local/bin/docker-entrypoint.sh
USER jobque
ENV JOBQUE_DB=/var/lib/jobque/jobque.db \
    JOBQUE_SOCKET=/var/lib/jobque/jobqd.sock \
    JOBQUE_ROOT=/srv/jobque \
    JOBQUE_CATALOG=/etc/jobque/defs \
    JOBQUE_HTTP=0.0.0.0:8765 \
    JOBQUE_TOKENS=/etc/jobque/tokens.json
EXPOSE 8765
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
