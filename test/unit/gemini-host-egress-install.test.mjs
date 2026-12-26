// `install.sh prepare-gemini` and the exit helper of the Gemini host: the copy under
// /usr/local/lib/vm2api-gemini/bin follows the release pin, and the unit keeps pointing where
// it pointed. Runs prepare_gemini_host itself with systemd and downloads stubbed (Linux).
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
const GO = 'the Go exit helper\n'
const RUST = 'the Rust exit helper, a different size\n'

function setup(t, { unitAt, hostCopy, installCopy, pinned }) {
  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-host-egress-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  const hostDir = path.join(dest, 'host')
  const unit = path.join(dest, 'vm2api-gemini.service')
  const hostEgress = path.join(hostDir, 'bin/kin-egress')
  const installEgress = path.join(dest, 'bin/kin-egress')
  fs.mkdirSync(path.join(hostDir, 'bin'), { recursive: true, mode: 0o755 })
  fs.chmodSync(hostDir, 0o755)
  fs.mkdirSync(path.join(dest, 'bin'))
  if (hostCopy !== undefined) fs.writeFileSync(hostEgress, hostCopy, { mode: 0o755 })
  if (installCopy !== undefined) fs.writeFileSync(installEgress, installCopy, { mode: 0o755 })
  const egress = unitAt === 'host' ? hostEgress : installEgress
  const previousUnit = `[Service]\nExecStart=/usr/bin/python3 -I gemini-host.py --egress ${egress} --previous\n`
  fs.writeFileSync(unit, previousUnit)
  fs.writeFileSync(
    path.join(dest, 'payload.json'),
    JSON.stringify({
      files: [
        {
          path: 'bin/kin-egress',
          asset: 'kin-egress',
          size: Buffer.byteLength(pinned),
          sha256: createHash('sha256').update(pinned).digest('hex'),
        },
      ],
    }),
  )
  return { dest, hostDir, unit, hostEgress, installEgress, previousUnit }
}

function prepare({ dest, hostDir, unit }, { restartFails = false } = {}) {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const defs = script
    .split('\nCOMMAND="install"\n')[0]
    .replace('local host_dir=/usr/local/lib/vm2api-gemini', 'local host_dir="$TEST_HOST_DIR"')
    .replace('local unit=/etc/systemd/system/vm2api-gemini.service', 'local unit="$TEST_UNIT_FILE"')
  const harness = `
${defs}
INSTALL_DIR="$1"
TEST_HOST_DIR="$2"
TEST_UNIT_FILE="$3"
NO_START=0
HOST_ARCH=amd64
GEMINI_PAYLOAD_SOURCE=
VM2API_GEMINI_PAYLOAD_SOURCE=
env_get() { :; }
prepare_gemini_maintenance() { :; }
prepare_gemini_dependencies() { :; }
gemini_apparmor_userns_restricted() { return 1; }
info() { :; }
ok() { echo "OK: $*"; }
warn() { echo "WARN: $*"; }
err() { echo "ERR: $*"; }
getent() { return 0; }
uname() { echo Linux; }
systemctl() {
  case "$1" in
    show) [ "$2" = --property=ExecStart ] || echo 255 ;;
    is-active) return 1 ;;
    restart) return ${restartFails ? 1 : 0} ;;
  esac
}
fetch_gemini_host_file() {
  mkdir -p "$(dirname "$4")"
  case "$3" in
    deploy/payload.json) cp "$INSTALL_DIR/payload.json" "$4" ;;
    deploy/gemini-host.service.example)
      printf '%s\\n' '[Service]' 'ExecStart=/usr/bin/python3 -I gemini-host.py --egress @INSTALL_DIR@/bin/kin-egress' > "$4"
      ;;
    *) : > "$4" ;;
  esac
}
prepare_gemini_host v2.0.262 source
`
  const harnessPath = path.join(dest, 'harness.sh')
  fs.writeFileSync(harnessPath, harness)
  return spawnSync('bash', [harnessPath, dest, hostDir, unit], { encoding: 'utf8', timeout: 20_000 })
}

const read = (file) => fs.readFileSync(file, 'utf8')
const unitEgress = (file) => read(file).match(/--egress (\S+)/)[1]

for (const unitAt of ['host', 'install']) {
  test(`prepare-gemini updates the host exit helper and keeps a unit pointing at the ${unitAt} copy`, (t) => {
    const env = setup(t, { unitAt, hostCopy: GO, installCopy: RUST, pinned: RUST })
    const result = prepare(env)
    assert.equal(result.status, 0, result.stdout + result.stderr)
    assert.equal(read(env.hostEgress), RUST)
    assert.equal(fs.statSync(env.hostEgress).mode & 0o777, 0o755)
    assert.equal(unitEgress(env.unit), unitAt === 'host' ? env.hostEgress : env.installEgress)
    assert.deepEqual(fs.readdirSync(path.dirname(env.hostEgress)), ['kin-egress'])
  })
}

test('prepare-gemini for an earlier release puts the host exit helper back on its pin', (t) => {
  const env = setup(t, { unitAt: 'host', hostCopy: RUST, installCopy: GO, pinned: GO })
  const result = prepare(env)
  assert.equal(result.status, 0, result.stdout + result.stderr)
  assert.equal(read(env.hostEgress), GO)
  assert.equal(unitEgress(env.unit), env.hostEgress)
})

test('prepare-gemini leaves the host exit helper alone when the install copy is off the pin', (t) => {
  const env = setup(t, { unitAt: 'host', hostCopy: GO, installCopy: 'half a download', pinned: RUST })
  const result = prepare(env)
  assert.equal(result.status, 0, result.stdout + result.stderr)
  assert.match(result.stdout, /WARN: .*kin-egress/)
  assert.equal(read(env.hostEgress), GO)
  assert.equal(unitEgress(env.unit), env.hostEgress)
})

test('prepare-gemini does not create a host exit helper that nothing uses', (t) => {
  const env = setup(t, { unitAt: 'install', installCopy: RUST, pinned: RUST })
  const result = prepare(env)
  assert.equal(result.status, 0, result.stdout + result.stderr)
  assert.equal(fs.existsSync(env.hostEgress), false)
  assert.equal(unitEgress(env.unit), env.installEgress)
})

for (const unitAt of ['host', 'install']) {
  test(`a failed restart puts the host exit helper and the unit back (unit at the ${unitAt} copy)`, (t) => {
    const env = setup(t, { unitAt, hostCopy: GO, installCopy: RUST, pinned: RUST })
    const result = prepare(env, { restartFails: true })
    assert.notEqual(result.status, 0, result.stdout + result.stderr)
    assert.equal(read(env.hostEgress), GO)
    assert.equal(read(env.unit), env.previousUnit)
  })
}
