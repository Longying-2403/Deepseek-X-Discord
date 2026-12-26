# 第一步编译 Rust 主程序，第二步装上读 PDF、Office 文档和点歌要用的 Python 和 ffmpeg。
FROM rust:1.100.1-bookworm AS build
WORKDIR /app
COPY rust/Cargo.toml rust/Cargo.lock ./rust/
COPY rust/src ./rust/src
# 同时编译几个。NAS 内存小，开多了会不够用
ARG CARGO_BUILD_JOBS=2
RUN cargo build --locked --release --jobs "$CARGO_BUILD_JOBS" --manifest-path rust/Cargo.toml --bin dsbot

FROM python:3.12-slim-bookworm AS runtime
WORKDIR /app
ENV DSBOT_PYTHON=/usr/local/bin/python \
    PYTHONDONTWRITEBYTECODE=1
RUN apt-get update && apt-get install -y --no-install-recommends ffmpeg \
    && rm -rf /var/lib/apt/lists/*
COPY requirements.txt .
RUN python -m pip install --no-cache-dir -r requirements.txt
# 官方镜像删掉了标准库的 .pyc，上面又关掉了运行时写 .pyc。不先编译，每读一份文档都要从头编译一遍，NAS 上多花约 1 秒。
RUN python -m compileall -q -x site-packages "$(python -c 'import sysconfig; print(sysconfig.get_paths()["stdlib"])')" || true
COPY --from=build /app/rust/target/release/dsbot /usr/local/bin/dsbot
COPY dsbot/*.py ./dsbot/
RUN python -m compileall -q dsbot
COPY tools/snapshot.py ./tools/
RUN chmod 755 /app /app/dsbot /app/dsbot/__pycache__ /usr/local/bin/dsbot \
    && chmod 644 /app/dsbot/*.py /app/dsbot/__pycache__/* /app/tools/snapshot.py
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
