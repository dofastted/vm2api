# Control plane. Only source is in git: the console, kin-api-kernel, kin-redact,
# and kin-scheduler build here; the slot payloads come from deploy/payload.json.
# Multi-arch OCI index digest (linux/amd64 + linux/arm64), verified against Docker Hub.
ARG RUST_IMAGE=rust:1.98-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e

FROM --platform=$BUILDPLATFORM node:24-bookworm-slim AS web
RUN npm install -g pnpm@10
WORKDIR /src/web
COPY web/package.json web/pnpm-lock.yaml ./
RUN pnpm install --frozen-lockfile
COPY web/ ./
COPY config/capacity-defaults.json /src/config/capacity-defaults.json
RUN pnpm build && node scripts/compress-dist.mjs

FROM --platform=$BUILDPLATFORM golang:1.26-bookworm AS helpers
ENV CGO_ENABLED=0 GOOS=linux GOARCH=amd64
WORKDIR /src
COPY legacy/go/api-kernel/go.mod legacy/go/api-kernel/go.sum ./legacy/go/api-kernel/
COPY legacy/go/redact/go.mod legacy/go/redact/go.sum ./legacy/go/redact/
RUN cd legacy/go/api-kernel && go mod download && cd ../redact && go mod download
COPY legacy/go/api-kernel/ ./legacy/go/api-kernel/
COPY legacy/go/redact/ ./legacy/go/redact/
RUN cd legacy/go/api-kernel && go build -buildvcs=false -trimpath -o /out/kin-api-kernel ./cmd/kin-api-kernel \
  && cd ../redact && go build -buildvcs=false -trimpath -ldflags="-s -w" -o /out/kin-redact ./cmd/kin-redact

FROM --platform=linux/amd64 ${RUST_IMAGE} AS scheduler
RUN apt-get update \
  && apt-get install -y --no-install-recommends musl-tools \
  && rm -rf /var/lib/apt/lists/* \
  && rustup target add --toolchain "${RUST_VERSION}" x86_64-unknown-linux-musl
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml mise.toml ./
COPY crates/ ./crates/
COPY config/capacity-defaults.json ./config/capacity-defaults.json
COPY config/claude-code-spec.json ./config/claude-code-spec.json
COPY migrations/ ./migrations/
COPY config/codex-kernel-updates.json ./config/codex-kernel-updates.json
RUN RUSTUP_TOOLCHAIN="${RUST_VERSION}" cargo build --release --locked --bin kin-scheduler --bin kin-gateway \
  && CC_x86_64_unknown_linux_musl=musl-gcc \
     RUSTFLAGS="-C target-feature=+crt-static" \
     RUSTUP_TOOLCHAIN="${RUST_VERSION}" \
     cargo build --release --locked --target x86_64-unknown-linux-musl --bin kin-proxy \
  && mkdir -p /out \
  && cp target/release/kin-scheduler /out/kin-scheduler \
  && cp target/release/kin-gateway /out/kin-gateway \
  && cp target/x86_64-unknown-linux-musl/release/kin-proxy /out/kin-proxy

FROM --platform=$BUILDPLATFORM node:24-bookworm-slim AS payload
WORKDIR /src
COPY package.json package-lock.json ./
RUN npm ci --omit=dev --ignore-scripts --no-audit --no-fund
COPY legacy/node/src ./legacy/node/src
COPY config ./config
COPY deploy/payload.json deploy/payload.json
COPY scripts/fetch-payload.mjs scripts/fetch-payload.mjs
COPY scripts/panel-upgrade.sh scripts/panel-upgrade.sh
RUN node scripts/fetch-payload.mjs --dest /payload --skip-os --crag-arch all

FROM node:24-bookworm-slim
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates iptables iproute2 python3 postgresql-client tzdata \
  && rm -rf /var/lib/apt/lists/*
COPY --from=docker:27-cli /usr/local/bin/docker /usr/local/bin/docker
WORKDIR /opt/vm2api
COPY package.json package-lock.json ./
RUN npm ci --omit=dev
COPY legacy/node/src ./legacy/node/src
COPY legacy/scripts ./legacy/scripts
COPY crates/control-plane/vm2-slot/data/slotdrv/*-seccomp.json ./crates/control-plane/vm2-slot/data/slotdrv/
COPY config/ /opt/vm2api/config/
COPY migrations/ /opt/vm2api/migrations/
COPY scripts ./scripts
COPY VERSION CHANGELOG.md ./
COPY deploy/payload.json ./deploy/payload.json
COPY docker/kin-os ./docker/kin-os
COPY docker/kin-kvm ./docker/kin-kvm
COPY --from=web /src/web/dist ./web/dist
COPY --from=payload /payload/bin/ /opt/vm2api/image-bin/
COPY --from=helpers /out/ /opt/vm2api/image-bin/
COPY --from=scheduler /out/kin-scheduler /opt/vm2api/image-bin/kin-scheduler
COPY --from=scheduler /out/kin-gateway /opt/vm2api/image-bin/kin-gateway
COPY --from=scheduler /out/kin-proxy /opt/vm2api/image-bin/kin-proxy
COPY share/wrap-cli /opt/vm2api/image-wrap-cli
COPY --from=payload /payload/share/wrap-cli/ /opt/vm2api/image-wrap-cli/
COPY --from=payload /payload/share/crag/ /opt/vm2api/image-crag/
COPY scripts/docker-entrypoint.sh /usr/local/bin/vm2api-entrypoint
RUN chmod 755 /usr/local/bin/vm2api-entrypoint /opt/vm2api/image-bin/* \
  && /opt/vm2api/image-bin/kin-proxy --version \
  && rm -f /opt/vm2api/legacy/node/src/lib/oauth/auth.js \
  && cp -a /opt/vm2api/config /opt/vm2api/image-config \
  && mkdir -p /opt/vm2api/src/lib/db/pg \
  && ln -s /opt/vm2api/migrations /opt/vm2api/src/lib/db/pg/pg-migrations \
  && mkdir -p /opt/vm2api/vms /opt/vm2api/data /opt/vm2api/bin /opt/vm2api/share
ENV NODE_ENV=production \
    HOST=0.0.0.0 \
    PORT=8787 \
    KIN_PROJECT_ROOT=/opt/vm2api \
    KIN_DATA_DIR=/opt/vm2api/data \
    KIN_KERNEL_BIN=/opt/vm2api/bin/kin-kernel \
    KIN_WORKER_BIN=/opt/vm2api/bin/kin-worker \
    KIN_CODEX_KERNEL_BIN=/opt/vm2api/bin/kin-codex-kernel \
    KIN_OAUTH_AUTH_BIN=/opt/vm2api/bin/kin-oauth-auth \
    KIN_COMPUTER_BIN=/opt/vm2api/bin/kin-computer \
    KIN_API_KERNEL_BIN=/opt/vm2api/bin/kin-api-kernel \
    KIN_REDACT_BIN=/opt/vm2api/bin/kin-redact \
    KIN_SCHEDULER_BIN=/opt/vm2api/bin/kin-scheduler \
    KIN_GATEWAY_BIN=/opt/vm2api/bin/kin-gateway
EXPOSE 8787
ENTRYPOINT ["/usr/local/bin/vm2api-entrypoint"]
