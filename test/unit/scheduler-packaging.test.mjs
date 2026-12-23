import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))

const REPO_ROOT = path.resolve(__dirname, '../..')

test('Dockerfiles, entrypoint, and CI workflow wire native kin-scheduler build and conditional Rust CI', () => {
  const pinnedDigest = 'rust:1.98-bookworm@sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e'
  const amd64Dockerfile = fs.readFileSync(path.join(REPO_ROOT, 'Dockerfile'), 'utf8')
  assert.match(amd64Dockerfile, new RegExp(pinnedDigest.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))
  assert.match(amd64Dockerfile, /FROM --platform=linux\/amd64 \$\{RUST_IMAGE\} AS scheduler/)
  assert.match(amd64Dockerfile, /COPY --from=scheduler \/out\/kin-scheduler \/opt\/vm2api\/image-bin\/kin-scheduler/)
  assert.match(amd64Dockerfile, /KIN_SCHEDULER_BIN=\/opt\/vm2api\/bin\/kin-scheduler/)

  const arm64Dockerfile = fs.readFileSync(path.join(REPO_ROOT, 'deploy/Dockerfile.arm64-control'), 'utf8')
  assert.match(arm64Dockerfile, new RegExp(pinnedDigest.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')))
  assert.match(arm64Dockerfile, /FROM --platform=linux\/arm64 \$\{RUST_IMAGE\} AS scheduler/)
  assert.match(arm64Dockerfile, /COPY --from=scheduler \/out\/kin-scheduler \/opt\/vm2api\/image-bin\/kin-scheduler/)
  assert.match(arm64Dockerfile, /KIN_SCHEDULER_BIN=\/opt\/vm2api\/bin\/kin-scheduler/)

  const entrypoint = fs.readFileSync(path.join(REPO_ROOT, 'scripts/docker-entrypoint.sh'), 'utf8')
  assert.match(entrypoint, /ensure_bin kin-scheduler/)
  assert.match(entrypoint, /KIN_SCHEDULER_BIN/)

  const ciYml = fs.readFileSync(path.join(REPO_ROOT, '.github/workflows/test.yml'), 'utf8')
  assert.match(ciYml, /rust_scheduler:/)
  assert.match(ciYml, /'crates\/\*\*'/)
  assert.match(ciYml, /dtolnay\/rust-toolchain@1\.98\.0/)
  assert.match(ciYml, /RUSTUP_TOOLCHAIN:\s*'1\.98\.0'/)
  assert.match(ciYml, /cargo fmt --check/)
  assert.match(ciYml, /cargo clippy --workspace --all-targets -- -D warnings/)
  assert.match(ciYml, /cargo test --workspace --locked/)
})
