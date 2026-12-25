import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'

test('Dockerfiles, entrypoint, and release workflow package static musl kin-proxy as default and keep the kin-egress file name', () => {
  const repoRoot = path.resolve(import.meta.dirname, '../..')
  const amd64 = fs.readFileSync(path.join(repoRoot, 'Dockerfile'), 'utf8')
  const arm64 = fs.readFileSync(path.join(repoRoot, 'deploy/Dockerfile.arm64-control'), 'utf8')
  const entry = fs.readFileSync(path.join(repoRoot, 'scripts/docker-entrypoint.sh'), 'utf8')
  const compose = fs.readFileSync(path.join(repoRoot, 'docker-compose.yml'), 'utf8')
  const release = fs.readFileSync(path.join(repoRoot, '.github/workflows/release.yml'), 'utf8')
  assert.match(amd64, /x86_64-unknown-linux-musl/)
  assert.match(amd64, /CC_x86_64_unknown_linux_musl=musl-gcc/)
  assert.doesNotMatch(amd64, /CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc/)
  assert.match(amd64, /COPY --from=scheduler \/out\/kin-proxy \/opt\/vm2api\/image-bin\/kin-proxy/)
  assert.doesNotMatch(amd64, /KIN_EGRESS_BIN=\/opt\/vm2api\/bin\/kin-egress/)
  assert.doesNotMatch(compose, /KIN_EGRESS_BIN:\s*\/opt\/vm2api\/bin\/kin-egress/)
  assert.match(arm64, /aarch64-unknown-linux-musl/)
  assert.match(arm64, /CC_aarch64_unknown_linux_musl=musl-gcc/)
  assert.match(arm64, /COPY --from=scheduler \/out\/kin-proxy \/opt\/vm2api\/image-bin\/kin-proxy/)
  assert.match(arm64, /COPY --from=scheduler \/out\/kin-proxy \/opt\/vm2api\/image-bin\/kin-egress/)
  assert.doesNotMatch(arm64, /KIN_EGRESS_BIN=\/opt\/vm2api\/bin\/kin-egress/)
  assert.doesNotMatch(arm64, /KIN_CLUSTER_EGRESS_BIN=\/opt\/vm2api\/cluster-bin-amd64\/kin-egress/)
  // Node slots are linux/amd64 whatever the control plane runs on, in both install modes.
  const armCompose = fs.readFileSync(path.join(repoRoot, 'docker-compose.arm64.yml'), 'utf8')
  assert.match(arm64, /COPY --from=payload \/payload\/bin\/kin-egress \/opt\/vm2api\/cluster-bin-amd64\/kin-proxy/)
  assert.doesNotMatch(armCompose, /KIN_CLUSTER_EGRESS_BIN/)
  // The node gate is found next to the node proxy, not pinned to the Go program.
  assert.doesNotMatch(arm64, /KIN_CLUSTER_GATE_BIN=/)
  assert.doesNotMatch(armCompose, /KIN_CLUSTER_GATE_BIN/)
  assert.match(entry, /ensure_bin kin-proxy/)
  assert.match(entry, /ensure_bin kin-egress/)
  assert.match(release, /kin-proxy-linux-amd64/)
  assert.match(release, /kin-proxy-linux-arm64/)
})
