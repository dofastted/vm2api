import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  findCrossDirRustIncludes,
  findUncoveredRustIncludes,
  SCHEDULER_DOCKERFILES,
} from '../../tools/ci/check-contracts.mjs'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

test('release builds overlap payload publication but only publish verified candidates from this run', () => {
  const release = fs.readFileSync(path.join(root, '.github/workflows/release.yml'), 'utf8')
  const job = (id) => {
    const body = release.match(new RegExp(`^  ${id}:\\n((?:    .*\\n|\\n)+)`, 'm'))?.[1]
    assert.ok(body, `missing job ${id}`)
    return body
  }
  assert.match(job('verify'), /git merge-base --is-ancestor "\$GITHUB_SHA" origin\/main/)
  assert.match(job('verify'), /test "\$\{GITHUB_REF_NAME\}" = "v\$\{version\}"/)
  assert.match(job('linux-amd64'), /^    needs: verify$/m)
  assert.match(job('linux-amd64'), /softprops\/action-gh-release/)
  for (const arch of ['amd64', 'arm64']) {
    const build = job(`build-${arch}`)
    assert.match(build, /^    needs: verify$/m)
    assert.doesNotMatch(build, /: write|push: true|cache-(from|to):/)
    assert.match(build, /no-cache: true/)
    assert.ok(build.includes('context: ${{ github.server_url }}/${{ github.repository }}.git#${{ github.sha }}'))
    assert.ok(build.includes('SOURCE_REVISION=${{ github.sha }}'))
    assert.ok(build.includes(`platforms: linux/${arch}`))
    assert.ok(build.includes(`outputs: type=oci,dest=\${{ runner.temp }}/${arch},tar=false`))
    assert.ok(build.includes(`path: \${{ runner.temp }}/${arch}`))
    assert.ok(build.includes('artifact: ${{ steps.candidate.outputs.artifact-id }}'))

    const publish = job(`image-${arch}`)
    assert.ok(publish.includes(`needs: [linux-amd64, build-${arch}]`))
    assert.ok(publish.includes(`artifact-ids: \${{ needs.build-${arch}.outputs.artifact || 'missing-artifact-id' }}`))
    assert.match(publish, /digest-mismatch: error/)
    assert.doesNotMatch(publish, /run-id:|docker\/build-push-action/)
    assert.match(publish, /for delay in 0 15 30; do[\s\S]*sleep "\$delay"[\s\S]*if skopeo copy --preserve-digests/)
    const check = publish.indexOf(`skopeo inspect --config "oci:$RUNNER_TEMP/${arch}"`)
    assert.ok(check >= 0 && check < publish.indexOf(`--preserve-digests "oci:$RUNNER_TEMP/${arch}" "docker://`))
    assert.ok(publish.includes(`.architecture == "${arch}"`))
    assert.ok(publish.includes('.config.Labels["org.opencontainers.image.revision"] == env.GITHUB_SHA'))
  }
})

test('the final image carries the checked out commit on both platforms', () => {
  for (const rel of SCHEDULER_DOCKERFILES) {
    const runtime = fs
      .readFileSync(path.join(root, rel), 'utf8')
      .split(/^FROM /m)
      .at(-1)
    assert.ok(
      runtime.includes('ARG SOURCE_REVISION\nLABEL org.opencontainers.image.revision="${SOURCE_REVISION}"'),
      rel,
    )
  }
})

test('docker entrypoint atomically overwrites claude-code-spec.json on upgrade while preserving operator configs and propagates WRAP_CHANGED on CRAG/CC upgrade', () => {
  const entry = fs.readFileSync(path.join(root, 'scripts/docker-entrypoint.sh'), 'utf8')
  assert.match(entry, /if \[ "\$base" = "claude-code-spec\.json" \]; then/)
  assert.match(entry, /cp "\$f" "\$dest\.new"/)
  assert.match(entry, /mv -f "\$dest\.new" "\$dest"/)
  assert.match(entry, /\[ -f "\$dest" \] \|\| cp "\$f" "\$dest"/)
  assert.match(entry, /SEED_CRAG_OUT="\$\("\$GW_CLI" seed-crag "\$ROOT" \/opt\/vm2api\/image-crag\)"/)
  assert.match(entry, /\*'"changed":true'\*.*\*'"upgraded":true'\*/)
  assert.match(entry, /WRAP_CHANGED=1/)
})

test('both runtime images ship the Rust slot seccomp profiles independently of Node', () => {
  const dir = 'crates/control-plane/vm2-slot/data/slotdrv'
  for (const name of ['crag-v2-seccomp.json', 'kvm-vsock-seccomp.json']) {
    assert.ok(JSON.parse(fs.readFileSync(path.join(root, dir, name), 'utf8')).defaultAction)
  }
  for (const rel of SCHEDULER_DOCKERFILES) {
    const runtime = fs
      .readFileSync(path.join(root, rel), 'utf8')
      .split(/^FROM /m)
      .at(-1)
    assert.ok(runtime.includes(`COPY ${dir}/*-seccomp.json ./${dir}/`), rel)
  }
})

test('control-plane images include the guest AppArmor helper used by remote KVM slots', () => {
  const helper = 'docker/kin-kvm/guest/kin-crag-apparmor'
  assert.ok(fs.existsSync(path.join(root, helper)))
  for (const rel of ['Dockerfile', 'deploy/Dockerfile.arm64-control']) {
    const body = fs.readFileSync(path.join(root, rel), 'utf8')
    const copies = body
      .split('\n')
      .map((line) => line.trim().split(/\s+/))
      .filter(([instruction]) => instruction === 'COPY')
    assert.ok(
      copies.some(([, source, destination]) => {
        if (!source || !destination) return false
        const target = destination.replace(/^\.\//, '').replace(/\/$/, '')
        return source === target && (helper === source || helper.startsWith(`${source}/`))
      }),
      `${rel} must ship ${helper} at its runtime path`,
    )
  }
})

test('control-plane Dockerfiles cover every cross-directory Rust include_str!/include_bytes!', () => {
  const includes = findCrossDirRustIncludes(root)
  const repoRels = new Set(includes.map((entry) => entry.repoRel))
  assert.ok(repoRels.has('config/claude-code-spec.json'), 'expected claude-code-spec.json include')
  assert.ok(repoRels.has('config/codex-kernel-updates.json'), 'expected codex-kernel-updates.json include')
  assert.ok(
    [...repoRels].some((p) => p.startsWith('migrations/')),
    'expected migrations include',
  )

  const uncovered = findUncoveredRustIncludes(root, SCHEDULER_DOCKERFILES)
  assert.deepEqual(uncovered, [], `missing Dockerfile COPY for cross-dir Rust includes: ${JSON.stringify(uncovered)}`)
})

test('findUncoveredRustIncludes flags missing Dockerfile COPY and ignores #[cfg(test)] includes', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vm2api-docker-includes-'))
  try {
    fs.mkdirSync(path.join(tmp, 'crates/gateway/demo/src'), { recursive: true })
    fs.mkdirSync(path.join(tmp, 'src/lib/admin'), { recursive: true })
    fs.mkdirSync(path.join(tmp, 'test/fixtures'), { recursive: true })
    fs.writeFileSync(path.join(tmp, 'src/lib/admin/a.json'), '{}')
    fs.writeFileSync(path.join(tmp, 'src/lib/admin/b.json'), '{}')
    fs.writeFileSync(path.join(tmp, 'test/fixtures/only-test.json'), '{}')
    fs.writeFileSync(
      path.join(tmp, 'crates/gateway/demo/src/lib.rs'),
      [
        'const A: &str = include_str!("../../../../src/lib/admin/a.json");',
        'const B: &[u8] = include_bytes!("../../../../src/lib/admin/b.json");',
        '#[cfg(test)]',
        'mod tests {',
        '  const T: &str = include_str!("../../../../test/fixtures/only-test.json");',
        '}',
      ].join('\n'),
    )
    fs.writeFileSync(
      path.join(tmp, 'Dockerfile'),
      [
        'FROM rust:1.98-bookworm AS scheduler',
        'WORKDIR /src',
        'COPY crates/ ./crates/',
        'COPY src/lib/admin/a.json ./src/lib/admin/a.json',
      ].join('\n'),
    )
    const missing = findUncoveredRustIncludes(tmp, ['Dockerfile'])
    assert.deepEqual(missing, [
      {
        dockerfile: 'Dockerfile',
        rsFile: 'crates/gateway/demo/src/lib.rs',
        repoRel: 'src/lib/admin/b.json',
      },
    ])
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('release builds inject SAFE_JEV_BUILTIN_API_KEY via BuildKit secret mount only and fail fast when empty', () => {
  const release = fs.readFileSync(path.join(root, '.github/workflows/release.yml'), 'utf8')
  const testCi = fs.readFileSync(path.join(root, '.github/workflows/test.yml'), 'utf8')
  const job = (id) => {
    const body = release.match(new RegExp(`^  ${id}:\\n((?:    .*\\n|\\n)+)`, 'm'))?.[1]
    assert.ok(body, `missing job ${id}`)
    return body
  }

  const verify = job('verify')
  assert.ok(
    verify.includes('SAFE_JEV_BUILTIN_API_KEY: ${{ secrets.SAFE_JEV_BUILTIN_API_KEY }}'),
    'verify job must check SAFE_JEV_BUILTIN_API_KEY secret presence',
  )
  assert.match(verify, /if \[ -z "\$key" \]; then[\s\S]*exit 1/)

  for (const arch of ['amd64', 'arm64']) {
    const build = job(`build-${arch}`)
    assert.ok(
      build.includes('SAFE_JEV_BUILTIN_API_KEY: ${{ secrets.SAFE_JEV_BUILTIN_API_KEY }}'),
      `build-${arch} must pass SAFE_JEV_BUILTIN_API_KEY via env`,
    )
    assert.ok(
      build.includes('REQUIRE_SAFE_JEV_BUILTIN_KEY=1'),
      `build-${arch} must require builtin Safe-JEV key during release build`,
    )
    assert.match(
      build,
      /secret-envs:\s*\|\s*\n\s*safe_jev_builtin_api_key=SAFE_JEV_BUILTIN_API_KEY/,
      `build-${arch} must mount SAFE_JEV_BUILTIN_API_KEY via BuildKit secret-envs`,
    )
    assert.doesNotMatch(
      build,
      /build-args:[\s\S]*SAFE_JEV_BUILTIN_API_KEY=/,
      `build-${arch} must NEVER pass SAFE_JEV_BUILTIN_API_KEY as a Docker build-arg`,
    )
  }

  assert.doesNotMatch(
    testCi,
    /REQUIRE_SAFE_JEV_BUILTIN_KEY=1/,
    'ordinary PR and fork CI must not require SAFE_JEV_BUILTIN_API_KEY',
  )

  for (const rel of SCHEDULER_DOCKERFILES) {
    const content = fs.readFileSync(path.join(root, rel), 'utf8')
    assert.doesNotMatch(
      content,
      /^\s*(ARG|ENV)\s+SAFE_JEV_BUILTIN_API_KEY\b/m,
      `${rel} must NEVER declare ARG or ENV SAFE_JEV_BUILTIN_API_KEY`,
    )
    assert.match(
      content,
      /ARG REQUIRE_SAFE_JEV_BUILTIN_KEY=0/,
      `${rel} must default REQUIRE_SAFE_JEV_BUILTIN_KEY=0 for local/PR/fork builds`,
    )
    assert.match(
      content,
      /RUN --mount=type=secret,id=safe_jev_builtin_api_key,required=false[\s\S]*\/run\/secrets\/safe_jev_builtin_api_key[\s\S]*SAFE_JEV_BUILTIN_API_KEY="\$\{SAFE_JEV_BUILTIN_API_KEY\}"[\s\S]*cargo build --release --locked --bin kin-gateway/,
      `${rel} must mount safe_jev_builtin_api_key via BuildKit secret only in the kin-gateway build step`,
    )
    assert.match(
      content,
      /REQUIRE_SAFE_JEV_BUILTIN_KEY.*=.*"1"[\s\S]*exit 1/,
      `${rel} must fail fast when REQUIRE_SAFE_JEV_BUILTIN_KEY=1 and secret is empty`,
    )
  }
})
