# zx-agent 与 zx-im，加上 bash、kubectl、curl、jq 与 tini，供本部署的 Pod 使用。
# 构建上下文是仓库根目录（README.md 的“部署”）。

# 与发布工作流用的工具链相同（.github/workflows/release.yml）。
FROM rust:1.88-slim-bookworm AS build
WORKDIR /src
# 只复制构建要读的，这样改了别处时这一层仍用缓存。
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked

FROM debian:bookworm-slim
# kubectl 与它访问的集群相差不超过一个次版本。
ARG KUBECTL_VERSION=v1.36.1
# 由 BuildKit 设为正在构建的平台，如 amd64 或 arm64。
ARG TARGETARCH
# tini 是常驻 Pod 的 PID 1：回收孤儿进程，转发 SIGTERM。tzdata 供常驻任务按时区到点。
RUN apt-get update \
 && apt-get install -y --no-install-recommends bash ca-certificates curl jq tini tzdata \
 && rm -rf /var/lib/apt/lists/*
# 用与程序一起发布的校验和核对，做法同 Kubernetes 的安装指南。
RUN curl -fsSLo /usr/local/bin/kubectl "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/${TARGETARCH}/kubectl" \
 && echo "$(curl -fsSL "https://dl.k8s.io/release/${KUBECTL_VERSION}/bin/linux/${TARGETARCH}/kubectl.sha256")  /usr/local/bin/kubectl" \
    | sha256sum --check \
 && chmod 0755 /usr/local/bin/kubectl
COPY --from=build /src/target/release/zx-agent /usr/local/bin/zx-agent
COPY --from=build /src/target/release/zx-im /usr/local/bin/zx-im
# 固定的非 root 用户，清单里也用它的 ID。它的家目录 /data 里有 zx-agent 的主目录
# （/data/.zx-agent），Pod 的会话卷也挂在这里；在这里创建并归它所有，没有挂卷时也能写。
RUN groupadd --gid 10001 zx \
 && useradd --uid 10001 --gid 10001 --home-dir /data --no-create-home --shell /bin/bash zx \
 && mkdir /data \
 && chown 10001:10001 /data
USER 10001:10001
WORKDIR /data
