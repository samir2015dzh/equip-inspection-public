# 设备点检原型镜像（#18 Rust 重写）：单二进制 equip-inspection，采集端、主系统、摆渡、种子共用一个镜像，
# 由 docker-compose.yml 指定各服务的子命令。两段构建：rust 官方镜像编译 → debian slim 只放二进制与样例。
# Python 参照实现的镜像见 Dockerfile.python（封存，只供对照行为）。

FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
# 依赖与编译缓存挂 BuildKit 缓存（重复构建只编改动的部分）；产物拷出缓存目录再进下一段
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ei-app -p ei-smoke \
    && cp target/release/equip-inspection target/release/ei-smoke /usr/local/bin/

FROM debian:bookworm-slim
# 冒烟程序经网关走 https（演示自签证书）用的是 rustls 内置根证书，不依赖系统 CA；这里只装时区数据以外的最小运行环境
RUN useradd --create-home --uid 10001 app \
    && mkdir -p /data/main /data/collector /bus /backup /app \
    && chown -R app:app /data /bus /backup /app
COPY --from=build /usr/local/bin/equip-inspection /usr/local/bin/ei-smoke /usr/local/bin/
COPY sample /app/sample
WORKDIR /app
# 不以 root 运行；数据、摆渡与备份目录预先建好并归属运行用户，命名卷首次挂载时继承这个属主。
# 班次判定用代码里的显式厂区时区（+08:00），与容器时区无关。
USER app
ENV SAMPLE_DIR=/app/sample
CMD ["equip-inspection"]
