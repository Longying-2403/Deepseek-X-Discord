# 以仓库根目录为构建上下文。正式部署指定 --target deployment，默认仅构建测试入口。
FROM rust:1.100.1-bookworm AS build
WORKDIR /app
COPY rust/Cargo.toml rust/Cargo.lock ./rust/
COPY rust/src ./rust/src
COPY dsbot/hanzi.py ./dsbot/hanzi.py
ARG CARGO_BUILD_JOBS=2
RUN cargo build --locked --release --jobs "$CARGO_BUILD_JOBS" --manifest-path rust/Cargo.toml --bin dsbot

FROM python:3.12-slim-bookworm AS runtime
WORKDIR /app
ENV DSBOT_TEST_PYTHON=/usr/local/bin/python \
    PYTHONDONTWRITEBYTECODE=1
RUN apt-get update && apt-get install -y --no-install-recommends ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && python -m pip install --no-cache-dir 'Pillow>=10.0' 'pypdf[crypto]>=5.0' 'charset-normalizer>=3.0' 'discord.py[voice]>=2.7,<3'
# 官方镜像删掉了标准库的 .pyc，上面又关掉了运行时写 .pyc。不先编译，每读一个附件都要从头编译一遍，NAS 上多花约 1 秒。
RUN python -m compileall -q -x site-packages "$(python -c 'import sysconfig; print(sysconfig.get_paths()["stdlib"])')" || true
COPY --from=build /app/rust/target/release/dsbot /usr/local/bin/dsbot
COPY dsbot/*.py ./dsbot/
RUN python -m compileall -q dsbot
COPY tools/rust_migration.py ./tools/
RUN chmod 755 /app /app/dsbot /app/dsbot/__pycache__ /usr/local/bin/dsbot \
    && chmod 644 /app/dsbot/*.py /app/dsbot/__pycache__/* /app/tools/rust_migration.py
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/dsbot"]
CMD ["--check"]

# 与旧版一样使用 data 的原属主。配置和数据均由 Compose 挂载。
FROM runtime AS deployment
CMD ["--serve"]

FROM runtime AS test
COPY config.toml ./config.toml
RUN chmod 644 /app/config.toml && install -d -m 700 -o 10001 -g 10001 /app/test-data
USER 10001:10001
VOLUME ["/app/test-data"]
