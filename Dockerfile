# Control plane. Only source is in git: the console, kin-gateway and kin-proxy build here;
# the slot payloads come from deploy/payload.json. Node is used to build, never at runtime.
# Multi-arch OCI index digest (linux/amd64 + linux/arm64), verified against Docker Hub.
ARG RUNTIME_IMAGE=debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
ARG RUST_IMAGE=rust:1.98-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e

FROM --platform=$BUILDPLATFORM node:24-bookworm-slim AS web
RUN npm install -g pnpm@10
WORKDIR /src/web
COPY web/package.json web/pnpm-lock.yaml ./
RUN pnpm install --frozen-lockfile
COPY web/ ./
COPY config/capacity-defaults.json /src/config/capacity-defaults.json
RUN pnpm build && node scripts/compress-dist.mjs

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
ARG REQUIRE_SAFE_JEV_BUILTIN_KEY=0
RUN --mount=type=secret,id=safe_jev_builtin_api_key,required=false \
  set -eu; \
  SAFE_JEV_BUILTIN_API_KEY=""; \
  if [ -f /run/secrets/safe_jev_builtin_api_key ]; then \
    SAFE_JEV_BUILTIN_API_KEY="$(tr -d '\r\n' < /run/secrets/safe_jev_builtin_api_key)"; \
  fi; \
  if [ "${REQUIRE_SAFE_JEV_BUILTIN_KEY}" = "1" ] && [ -z "$(printf '%s' "${SAFE_JEV_BUILTIN_API_KEY}" | tr -d '[:space:]')" ]; then \
    echo "ERROR: SAFE_JEV_BUILTIN_API_KEY secret mount is missing or empty" >&2; \
    exit 1; \
  fi; \
  SAFE_JEV_BUILTIN_API_KEY="${SAFE_JEV_BUILTIN_API_KEY}" \
    RUSTUP_TOOLCHAIN="${RUST_VERSION}" cargo build --release --locked --bin kin-gateway \
  && CC_x86_64_unknown_linux_musl=musl-gcc \
     RUSTFLAGS="-C target-feature=+crt-static" \
     RUSTUP_TOOLCHAIN="${RUST_VERSION}" \
     cargo build --release --locked --target x86_64-unknown-linux-musl --bin kin-proxy \
  && mkdir -p /out \
  && cp target/release/kin-gateway /out/kin-gateway \
  && cp target/x86_64-unknown-linux-musl/release/kin-proxy /out/kin-proxy

FROM --platform=$BUILDPLATFORM node:24-bookworm-slim AS payload
WORKDIR /src
COPY deploy/payload.json deploy/payload.json
COPY scripts/fetch-payload.mjs scripts/fetch-payload.mjs
COPY scripts/lib/crag-package.mjs scripts/lib/crag-package.mjs
RUN node scripts/fetch-payload.mjs --dest /payload --skip-os --crag-arch all

# Only the amd64 control image ships this patched wrap CLI. Keep the fetched
# release intact for manifest verification and the independent ARM64 build.
FROM --platform=linux/amd64 node:24-bookworm AS wrap-reader
WORKDIR /build
ADD --checksum=sha256:402162aad30af47e60dbd767fb2e64ca394ace9727ba1f40283641f1d1b91657 https://github.com/upx/upx/releases/download/v5.2.1/upx-5.2.1-amd64_linux.tar.xz upx.tar.xz
RUN tar -xJf upx.tar.xz --strip-components=1 upx-5.2.1-amd64_linux/upx
COPY deploy/patch-wrap-reader.mjs deploy/read-ndjson.js ./
COPY --from=payload /payload/share/wrap-cli/ /wrap/
RUN ./upx -d /wrap/cli-node && node patch-wrap-reader.mjs /wrap/cli-node \
    && ./upx -5 /wrap/cli-node && ./upx -t /wrap/cli-node

FROM ${RUNTIME_IMAGE}
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates iptables iproute2 python3 python3-numpy postgresql-client tzdata \
  && rm -rf /var/lib/apt/lists/*
COPY --from=docker:27-cli /usr/local/bin/docker /usr/local/bin/docker
WORKDIR /opt/vm2api
COPY package.json ./
COPY crates/control-plane/vm2-slot/data/slotdrv/*-seccomp.json ./crates/control-plane/vm2-slot/data/slotdrv/
COPY config/ /opt/vm2api/config/
COPY migrations/ /opt/vm2api/migrations/
COPY scripts ./scripts
COPY VERSION CHANGELOG.md ./
# "owner/repo@vX.Y.Z" in images release.yml builds from a tag, else empty. Only an official
# release asks the host maintenance service to follow it (docs/gemini-maintenance.md).
ARG OFFICIAL_RELEASE=
RUN printf '%s\n' "${OFFICIAL_RELEASE}" > OFFICIAL_RELEASE
COPY THIRD_PARTY_NOTICES.txt ./
COPY deploy/payload.json ./deploy/payload.json
COPY docker/kin-os ./docker/kin-os
COPY docker/kin-kvm ./docker/kin-kvm
COPY --from=web /src/web/dist ./web/dist
# Offline Dubias scorer: must match the path in vm2-monitors `dubias_scorer.rs`.
COPY tools/dubias/ web/vendor/dubias/bank.json web/vendor/dubias/detector.bin ./quality/
RUN echo '{"model":"gpt-6.3-astra"}' | python3 -IB quality/worker.py | grep -q '"code":"ready"'
COPY --from=payload /payload/bin/ /opt/vm2api/image-bin/
COPY --from=scheduler /out/kin-gateway /opt/vm2api/image-bin/kin-gateway
COPY --from=scheduler /out/kin-proxy /opt/vm2api/image-bin/kin-proxy
COPY share/wrap-cli /opt/vm2api/image-wrap-cli
COPY --from=wrap-reader /wrap/ /opt/vm2api/image-wrap-cli/
COPY --from=payload /payload/share/crag/ /opt/vm2api/image-crag/
# No Node.js here. The shim maps the `node ...` calls of upgrade scripts already on operators'
# hosts to kin-gateway; they `test -f` a helper before running it, so empty helpers stay too.
COPY scripts/node-shim.sh /usr/local/bin/node
COPY scripts/docker-entrypoint.sh /usr/local/bin/vm2api-entrypoint
RUN chmod 755 /usr/local/bin/vm2api-entrypoint /opt/vm2api/image-bin/* \
  && /opt/vm2api/image-bin/kin-proxy --version \
  && chmod 755 /usr/local/bin/node \
  && for helper in fetch-payload update-crag fleet-services vm-maintain; do : > "scripts/$helper.mjs"; done \
  && : > /opt/vm2api/image-bin/node-free \
  && cp -a /opt/vm2api/config /opt/vm2api/image-config \
  && mkdir -p /opt/vm2api/src/lib/db/pg \
  && ln -s /opt/vm2api/migrations /opt/vm2api/src/lib/db/pg/pg-migrations \
  && mkdir -p /opt/vm2api/vms /opt/vm2api/data /opt/vm2api/bin /opt/vm2api/share
ENV HOST=0.0.0.0 \
    PORT=8787 \
    KIN_PROJECT_ROOT=/opt/vm2api \
    KIN_DATA_DIR=/opt/vm2api/data \
    KIN_KERNEL_BIN=/opt/vm2api/bin/kin-kernel \
    KIN_CODEX_KERNEL_BIN=/opt/vm2api/bin/kin-codex-kernel \
    KIN_OAUTH_AUTH_BIN=/opt/vm2api/bin/kin-oauth-auth \
    KIN_COMPUTER_BIN=/opt/vm2api/bin/kin-computer \
    KIN_GATEWAY_BIN=/opt/vm2api/bin/kin-gateway
ARG SOURCE_REVISION
LABEL org.opencontainers.image.revision="${SOURCE_REVISION}"
EXPOSE 8787
ENTRYPOINT ["/usr/local/bin/vm2api-entrypoint"]
