# 第一步编译，第二步只装编译好的程序。读附件、点歌和备份都在这一个程序里，不需要 Python 和 ffmpeg。
FROM rust:1.100.1-bookworm AS build
WORKDIR /app
# 语音编码用的 Opus 要在这里编译
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
COPY rust/Cargo.toml rust/Cargo.lock ./rust/
COPY rust/src ./rust/src
# 同时编译几个。NAS 内存小，开多了会不够用
ARG CARGO_BUILD_JOBS=2
RUN cargo build --locked --release --jobs "$CARGO_BUILD_JOBS" --manifest-path rust/Cargo.toml --bin dsbot

FROM debian:bookworm-slim AS runtime
WORKDIR /app
COPY --from=build /app/rust/target/release/dsbot /usr/local/bin/dsbot
# 读附件和点歌的子进程换成 nobody 用户，也要能运行它
RUN chmod 755 /app /usr/local/bin/dsbot
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/dsbot"]

# 开发用（--target test）：自带默认配置，用普通用户运行，数据放在 /app/test-data
FROM runtime AS test
COPY config.toml ./config.toml
RUN chmod 644 /app/config.toml && install -d -m 700 -o 10001 -g 10001 /app/test-data
USER 10001:10001
VOLUME ["/app/test-data"]
CMD ["--check"]

# 正式用，默认构建这个。配置和数据由 docker-compose.yml 挂进来
FROM runtime AS deployment
CMD ["--serve"]
