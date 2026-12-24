# syntax=docker/dockerfile:1

# 依赖层只跟随 Cargo.toml / Cargo.lock. 业务源码变更时这一层命中缓存.
# 运行阶段只拷贝 release 二进制, 不携带编译缓存, 也不改 release profile.
FROM rust:1.100-bookworm AS deps
WORKDIR /src
ENV CARGO_INCREMENTAL=0
COPY Cargo.toml Cargo.lock ./
COPY aidb-io ./aidb-io
RUN mkdir src \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf '\n' > src/lib.rs
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo build --release

FROM deps AS build
COPY build.rs ./
COPY src ./src
# 依赖层产物比源码新时, cargo 会把占位 crate 当成已完成. 先刷新 mtime 再编真实源码.
# registry 缓存在构建器本地, 不进入最终镜像, 也不改变 release 产物.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    touch build.rs && find src -type f -exec touch {} + \
    && cargo build --release

FROM debian:bookworm-slim AS runtime
ARG AIKV_GIT_SHA1=00000000
ARG AIDB_GIT_SHA1=00000000
LABEL org.wiqun.aikv.rev="${AIKV_GIT_SHA1}" org.wiqun.aidb.rev="${AIDB_GIT_SHA1}"
RUN useradd --uid 10001 --no-create-home --shell /usr/sbin/nologin aikv \
    && mkdir -p /var/lib/aikv \
    && chown aikv:aikv /var/lib/aikv
COPY --from=build /src/target/release/aikv /usr/local/bin/aikv
COPY <<'EOF' /usr/local/bin/docker-entrypoint
#!/bin/sh
set -eu
if [ "$(id -u)" -eq 0 ]; then
    mkdir -p /var/lib/aikv
    aikv_uid="$(id -u aikv)"
    owner="$(stat -c %u /var/lib/aikv)"
    if [ "$owner" != "$aikv_uid" ]; then
        chown aikv:aikv /var/lib/aikv
    fi
    exec runuser -u aikv -- /usr/local/bin/aikv "$@"
fi
exec /usr/local/bin/aikv "$@"
EOF
RUN chmod 755 /usr/local/bin/docker-entrypoint /usr/local/bin/aikv
ENV _RJEM_MALLOC_CONF="thp:never,narenas:4,dirty_decay_ms:500,muzzy_decay_ms:0,background_thread:true"
EXPOSE 6379 16379
ENTRYPOINT ["/usr/local/bin/docker-entrypoint"]
HEALTHCHECK --interval=5s --timeout=3s --start-period=15s --retries=12 \
    CMD bash -c 'echo > /dev/tcp/127.0.0.1/6379'
