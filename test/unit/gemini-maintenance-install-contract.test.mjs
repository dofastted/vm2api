import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')

test('prepare_gemini_maintenance atomically installs gemini_host_apparmor.py beside daemon', () => {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const start = script.indexOf('prepare_gemini_maintenance() (')
  assert.ok(start >= 0)
  const end = script.indexOf('\n)', start)
  const block = script.slice(start, end)
  assert.match(block, /"\$root\/scripts\/gemini_host_apparmor\.py"/, 'trust check must cover deployed apparmor helper')
  assert.match(
    block,
    /atomic_maintenance_file "\$bundle\/scripts\/gemini_host_apparmor\.py" "\$root\/scripts\/gemini_host_apparmor\.py" 644/,
    'bootstrap must commit apparmor helper into maintenance scripts dir',
  )
  assert.match(block, /"\$backup\/apparmor\.py"/, 'rollback must restore prior apparmor helper')
  assert.match(block, /"\$root\/scripts\/gemini_agy_patch\.py"/, 'trust check must cover deployed agy patch helper')
  assert.match(
    block,
    /atomic_maintenance_file "\$bundle\/scripts\/gemini_agy_patch\.py" "\$root\/scripts\/gemini_agy_patch\.py" 644/,
    'bootstrap must commit agy patch helper into maintenance scripts dir',
  )
  assert.match(block, /"\$backup\/agy_patch\.py"/, 'rollback must restore prior agy patch helper')
  assert.doesNotMatch(block, /'cli_version':\s*'1\.5\.9'/, 'catalog.json must not hardcode legacy agy 1.5.9')
  assert.match(block, /probe_cli_version\(\)/, 'prepare_gemini_maintenance must probe active agy cli_version')
})

test('prepare_gemini_host bundles agy helpers, syncs agy from payload manifest, and verifies without forcing patch on stock 1.6.0', () => {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const start = script.indexOf('prepare_gemini_host() (')
  assert.ok(start >= 0)
  const end = script.indexOf('\n)', start)
  const block = script.slice(start, end)
  assert.match(block, /scripts\/gemini_agy_patch\.py/, 'prepare_gemini_host must bundle gemini_agy_patch.py')
  assert.match(block, /scripts\/fetch-default-gemini\.py/, 'prepare_gemini_host must bundle fetch-default-gemini.py')
  assert.match(block, /sync_gemini_agy_for_payload/, 'prepare_gemini_host must invoke payload-driven agy sync')
  assert.match(
    block,
    /--agy-only --check-only \\\n\s+--payload-manifest "\$manifest_file" --dest "\$agy_file"/,
    'prepare_gemini_host must check agy compatibility against payload manifest',
  )
  assert.match(
    block,
    /gemini_agy_patch\.py" status --require-verified --path "\$\{current\}\/agy"/,
    'prepare_gemini_host must verify agy status (stock or legacy patched)',
  )
})

for (const needsUpgrade of [true, false]) {
  test(`prepare_gemini_host upgrade auto-syncs agy from installed manifest (needsUpgrade=${needsUpgrade})`, (t) => {
    const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
    const defs = script.split('\nCOMMAND="install"\n')[0]
    const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-agy-upgrade-'))
    t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
    const hostDir = path.join(dest, 'host')
    const unitFile = path.join(dest, 'vm2api-gemini.service')
    const currentDir = path.join(dest, 'share/gemini/current')
    fs.mkdirSync(hostDir, { mode: 0o755 })
    fs.mkdirSync(currentDir, { recursive: true })
    fs.writeFileSync(
      path.join(currentDir, 'manifest.json'),
      JSON.stringify({ family: 'crag', encrypted: true, software_version: '0.6.49', min_agy_version: '1.6.0' }),
    )
    fs.writeFileSync(path.join(currentDir, 'agy'), needsUpgrade ? 'old-agy-1.5.27' : 'stock-agy-1.6.0')
    fs.chmodSync(path.join(currentDir, 'agy'), 0o755)
    const syncLog = path.join(dest, 'sync.log')
    const systemctlLog = path.join(dest, 'systemctl.log')

    const patchedDefs = defs
      .replace('local host_dir=/usr/local/lib/vm2api-gemini', 'local host_dir="$TEST_HOST_DIR"')
      .replace('local unit=/etc/systemd/system/vm2api-gemini.service', 'local unit="$TEST_UNIT_FILE"')
    const harness = `
${patchedDefs}
INSTALL_DIR="$1"
TEST_HOST_DIR="$2"
TEST_UNIT_FILE="$3"
SYNC_LOG="$4"
SYSTEMCTL_LOG="$5"
NEEDS_UPGRADE="$6"
NO_START=0
HOST_ARCH=amd64
GEMINI_PAYLOAD_SOURCE=
VM2API_GEMINI_PAYLOAD_SOURCE=
env_get() { :; }
prepare_gemini_maintenance() { :; }
prepare_gemini_dependencies() { :; }
gemini_node_supported() { return 0; }
gemini_apparmor_userns_restricted() { return 1; }
info() { :; }
ok() { echo "OK: $*"; }
err() { echo "ERR: $*" >&2; }
getent() { return 0; }
uname() { echo Linux; }
systemctl() {
  echo "$*" >> "$SYSTEMCTL_LOG"
  if [ "$1" = show ]; then
    echo 255
    return 0
  fi
  if [ "$1" = is-active ]; then
    return 1
  fi
  return 0
}
curl() {
  printf '%s' '{"version":"0.6.49","activation_required":false}'
}
fetch_gemini_host_file() {
  mkdir -p "$(dirname "$4")"
  case "$3" in
    deploy/payload.json)
      printf '%s\\n' '{"geminiPublicKeyPin":{}}' > "$4"
      ;;
    deploy/gemini-host.service.example)
      printf '%s\\n' 'ExecStart=/usr/bin/python3 -I /usr/local/lib/vm2api-gemini/scripts/gemini-host.py --payload @INSTALL_DIR@/share/gemini/current @PAYLOAD_SOURCE_ARG@ --public-key /etc/vm2api/gemini-ed25519.pub @DEFAULT_PAYLOAD_ARGS@ --crag-host-dir @INSTALL_DIR@/data/crag-gemini-subscription/public --egress @INSTALL_DIR@/bin/kin-egress' > "$4"
      ;;
    scripts/fetch-default-gemini.py)
      printf '%s\\n' '# --payload-manifest --agy-only --check-only --reuse-agy' > "$4"
      ;;
    *)
      : > "$4"
      ;;
  esac
}
python3() {
  if [ "$1" = "-I" ] && [[ "$2" == */scripts/fetch-default-gemini.py ]]; then
    echo "FETCH:$*" >> "$SYNC_LOG"
    if [[ " $* " == *" --check-only "* ]]; then
      if [ "$NEEDS_UPGRADE" = 1 ] && [ "$(cat "$INSTALL_DIR/share/gemini/current/agy")" = "old-agy-1.5.27" ]; then
        return 10
      fi
      return 0
    fi
    local dest_arg="" i=1
    while [ "$i" -le "$#" ]; do
      if [ "\${!i}" = "--dest" ]; then
        i=$((i + 1))
        dest_arg="\${!i}"
        break
      fi
      i=$((i + 1))
    done
    printf '%s' 'stock-agy-1.6.0' > "$dest_arg"
    return 0
  fi
  if [ "$1" = "-I" ] && [[ "$2" == */scripts/gemini_agy_patch.py ]]; then
    echo "VERIFY:$*" >> "$SYNC_LOG"
    return 0
  fi
  command python3 "$@"
}
prepare_gemini_host v2.0.231 source
`
    const harnessPath = path.join(dest, 'upgrade-harness.sh')
    fs.writeFileSync(harnessPath, harness, 'utf8')
    const result = spawnSync(
      'bash',
      [harnessPath, dest, hostDir, unitFile, syncLog, systemctlLog, needsUpgrade ? '1' : '0'],
      { encoding: 'utf8', timeout: 10_000 },
    )
    assert.equal(result.status, 0, result.stderr || result.stdout)
    assert.equal(fs.readFileSync(path.join(currentDir, 'agy'), 'utf8'), 'stock-agy-1.6.0')
    const logLines = fs.readFileSync(syncLog, 'utf8').trim().split('\n')
    const syncCalls = logLines.filter((l) => l.startsWith('FETCH:') && !l.includes('--check-only'))
    const verifyCalls = logLines.filter((l) => l.startsWith('VERIFY:') && l.includes('--require-verified'))
    assert.equal(syncCalls.length, needsUpgrade ? 1 : 0, `unexpected sync calls: ${JSON.stringify(logLines)}`)
    assert.ok(verifyCalls.length >= 1, `expected --require-verified check: ${JSON.stringify(logLines)}`)
    if (needsUpgrade) {
      assert.match(syncCalls[0], /--payload-manifest/)
      assert.match(syncCalls[0], /--reuse-agy/)
      assert.match(fs.readFileSync(systemctlLog, 'utf8'), /stop vm2api-gemini\.service/)
    }
  })
}

test('maintenance bootstrap writes an empty catalog for the shipped local-only descriptor', (t) => {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const marker = '  python3 - "$bundle" "$INSTALL_DIR" <<\'PY\' || return 1\n'
  const body = script.split(marker)[1].split('\nPY\n')[0]
  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'maintenance-local-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  fs.mkdirSync(path.join(dest, 'deploy'))
  fs.copyFileSync(path.join(root, 'deploy/payload.json'), path.join(dest, 'deploy/payload.json'))
  const result = spawnSync('python3', ['-B', '-c', body, dest, dest], {
    encoding: 'utf8',
    timeout: 10_000,
  })
  assert.equal(result.status, 0, result.stderr)
  assert.deepEqual(JSON.parse(fs.readFileSync(path.join(dest, 'catalog.json'))), [])
})

for (const installed of [false, true]) {
  for (const caller of ['', 'install', 'required']) {
    test(`local-only installer guidance: installed=${installed}, caller=${caller || 'upgrade'}`, (t) => {
      const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
      const start = script.indexOf('prepare_gemini_host() (')
      const body = script.slice(start, script.indexOf('\n)', start) + 2)
      const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-local-install-'))
      t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
      if (installed) {
        fs.mkdirSync(path.join(dest, 'share/gemini/current'), {
          recursive: true,
        })
        fs.writeFileSync(path.join(dest, 'share/gemini/current/manifest.json'), '{"family":"crag","encrypted":true}')
      }
      const harness = `
${body}
INSTALL_DIR="$1"; NO_START=0; HOST_ARCH=amd64; GEMINI_PAYLOAD_SOURCE=; VM2API_GEMINI_PAYLOAD_SOURCE=
fixture_manifest="$2"
env_get() { :; }
prepare_gemini_maintenance() { :; }
info() { echo "$*"; }
err() { echo "$*" >&2; }
# Reaching the service checks means prepare_gemini_host continued past the payload guidance.
systemctl() { if [ "$1" = is-active ]; then echo REACHED_SERVICE_CHECKS; exit 0; fi; return 0; }
fetch_gemini_host_file() {
  [ "$3" = deploy/payload.json ] || { echo "unexpected fetch: $3" >&2; return 99; }
  mkdir -p "$(dirname "$4")"
  cp "$fixture_manifest" "$4"
}
prepare_gemini_host v1.5.091 source "$3"
`
      const result = spawnSync(
        'bash',
        ['-c', harness, 'local-install', dest, path.join(root, 'deploy/payload.json'), caller],
        { encoding: 'utf8' },
      )
      assert.equal(result.status, 0, result.stderr)
      assert.doesNotMatch(result.stderr, /unexpected fetch|Traceback/)
      if (installed) {
        // An installed host keeps its payload but still refreshes host scripts on upgrade.
        assert.match(result.stdout, /保留已安装的载荷，只更新宿主服务/)
        assert.match(result.stdout, /REACHED_SERVICE_CHECKS/)
      } else {
        assert.match(result.stdout, /--gemini-payload-source DIR/)
        // Install and prepare-gemini set the host up without a package; an upgrade leaves a host
        // that never had Gemini alone.
        if (caller) assert.match(result.stdout, /REACHED_SERVICE_CHECKS/)
        else assert.doesNotMatch(result.stdout, /REACHED_SERVICE_CHECKS/)
      }
    })
  }
}

for (const [name, caller, autoInstall, unpinned] of [
  ['install', 'install', '1', false],
  ['prepare-gemini', 'required', '1', false],
  ['install --no-install-deps', 'install', '0', false],
  ['install of a release without the key pin', 'install', '1', true],
]) {
  test(`a new machine gets the Gemini host without the package: ${name}`, (t) => {
    const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
    const defs = script.split('\nCOMMAND="install"\n')[0]
    const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-new-machine-'))
    t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
    const hostDir = path.join(dest, 'host')
    const unitFile = path.join(dest, 'vm2api-gemini.service')
    const log = path.join(dest, 'calls.log')
    fs.writeFileSync(log, '')
    const harness = `
${defs
  .replace('local host_dir=/usr/local/lib/vm2api-gemini', 'local host_dir="$TEST_HOST_DIR"')
  .replace('local unit=/etc/systemd/system/vm2api-gemini.service', 'local unit="$TEST_UNIT_FILE"')}
INSTALL_DIR="$1"; TEST_HOST_DIR="$2"; TEST_UNIT_FILE="$3"; LOG="$4"; REPO="$5"; AUTO_INSTALL_DEPS="$7"; UNPINNED="$8"
NO_START=0; HOST_ARCH=amd64; GEMINI_PAYLOAD_SOURCE=; VM2API_GEMINI_PAYLOAD_SOURCE=
env_get() { :; }
prepare_gemini_maintenance() { echo maintenance >> "$LOG"; }
gemini_apparmor_userns_restricted() { return 0; }
prepare_gemini_apparmor() { echo apparmor >> "$LOG"; }
command() {
  if [ "$1" = -v ]; then
    case "$2" in
      nft|bwrap|openvt) return 1 ;;
      ip|setpriv|apt-get|systemctl) return 0 ;;
    esac
  fi
  builtin command "$@"
}
apt-get() { echo "apt-get $*" >> "$LOG"; }
getent() { return 0; }
uname() { echo Linux; }
systemctl() {
  case "$1" in
    show) [ "$2" != --property=Version ] || echo 255 ;;
    is-active) return 1 ;;
    *) echo "systemctl $*" >> "$LOG" ;;
  esac
}
curl() { echo "curl $*" >> "$LOG"; return 1; }
fetch_gemini_host_file() {
  mkdir -p "$(dirname "$4")"
  if [ "$3" = deploy/payload.json ] && [ "$UNPINNED" = 1 ]; then echo '{}' > "$4"; else cp "$REPO/$3" "$4"; fi
}
prepare_gemini_host v2.0.284 source "$6"
`
    const harnessPath = path.join(dest, 'harness.sh')
    fs.writeFileSync(harnessPath, harness, 'utf8')
    const result = spawnSync(
      'bash',
      [harnessPath, dest, hostDir, unitFile, log, root, caller, autoInstall, unpinned ? '1' : '0'],
      { encoding: 'utf8', timeout: 20_000 },
    )
    assert.equal(result.status, 0, result.stderr || result.stdout)
    const calls = fs.readFileSync(log, 'utf8').trim().split('\n')
    if (unpinned) {
      assert.deepEqual(calls, ['maintenance'])
      assert.equal(fs.existsSync(unitFile), false)
      return
    }
    const apt = ['apt-get update', 'apt-get install -y --no-install-recommends nftables kbd bubblewrap']
    assert.deepEqual(calls, [
      'maintenance',
      ...(autoInstall === '1' ? apt : []),
      'apparmor',
      'systemctl daemon-reload',
      'systemctl enable vm2api-gemini.service',
      'systemctl restart vm2api-gemini.service',
    ])
    if (autoInstall === '0') assert.match(result.stderr, /nftables kbd bubblewrap（已启用 --no-install-deps/)
    assert.equal(/宿主依赖未装齐/.test(result.stdout), autoInstall === '0')
    for (const file of ['gemini-host.py', 'gemini_agy_patch.py', 'fetch-default-gemini.py', 'gemini-host-egress.sh']) {
      assert.deepEqual(
        fs.readFileSync(path.join(hostDir, 'scripts', file)),
        fs.readFileSync(path.join(root, 'scripts', file)),
      )
    }
    const unit = fs.readFileSync(unitFile, 'utf8')
    assert.doesNotMatch(unit, /@[A-Z_]+@|--payload-source|--default-public-key/)
    assert.match(unit, /--public-key \/etc\/vm2api\/gemini-ed25519\.pub /)
    assert.match(unit, /^AppArmorProfile=vm2api-gemini$/m)
    assert.equal(fs.statSync(path.join(dest, 'share/gemini')).isDirectory(), true)
    assert.equal(fs.existsSync(path.join(dest, 'share/gemini/current')), false)
    assert.match(result.stdout, /订阅后在面板「设置 → Google → 宿主」下载安装/)
  })
}

test('only install and prepare-gemini set up a machine without Gemini', () => {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const body = (name) => script.slice(script.indexOf(`\n${name}() {`)).split('\n}\n')[0]
  assert.match(body('cmd_install'), /prepare_gemini_host "\$tag" "\$mode" install \|\|/)
  const upgrade = body('cmd_upgrade').match(/prepare_gemini_host .*/g)
  assert.ok(upgrade.length > 0)
  for (const call of upgrade) assert.match(call, /^prepare_gemini_host "\$tag" "\$mode" \|\|/)
})

for (const scenario of [
  'trusted',
  'internal-symlink',
  'outside-symlink',
  'user-file',
  'group-file',
  'other-file',
  'user-parent',
  'group-parent',
  'other-parent',
  'writable-link-parent',
  'directory',
]) {
  test(`maintenance agy version probe: ${scenario}`, (t) => {
    const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
    const marker = '  python3 - "$bundle" "$INSTALL_DIR" <<\'PY\' || return 1\n'
    assert.equal(script.split(marker).length, 2)
    const body = script.split(marker)[1].split('\nPY\n')[0]
    // The probe rejects group/other-writable paths, so the fixture must not inherit the caller's umask.
    const umask = process.umask(0o022)
    t.after(() => process.umask(umask))
    const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'maintenance-agy-'))
    t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
    const bundle = path.join(dest, 'bundle')
    const install = path.join(dest, 'app')
    const current = path.join(install, 'share/gemini/current')
    fs.mkdirSync(path.join(bundle, 'deploy'), { recursive: true })
    fs.mkdirSync(current, { recursive: true })
    fs.writeFileSync(
      path.join(bundle, 'deploy/payload.json'),
      JSON.stringify({
        geminiDefaultLinuxAmd64: { tag: 'payload-2026.12.01-gemini-0.6.1' },
      }),
    )
    const agy = path.join(current, 'agy')
    let owner = ''
    if (scenario === 'directory') fs.mkdirSync(agy)
    else if (scenario === 'internal-symlink' || scenario === 'writable-link-parent') {
      const versionDir = path.join(install, 'share/gemini/versions/1.7.0')
      fs.mkdirSync(versionDir, { recursive: true })
      fs.copyFileSync('/bin/true', path.join(versionDir, 'agy'))
      fs.chmodSync(path.join(versionDir, 'agy'), 0o755)
      fs.rmdirSync(current)
      fs.symlinkSync('versions/1.7.0', current)
      if (scenario === 'writable-link-parent') fs.chmodSync(path.dirname(versionDir), 0o777)
    } else if (scenario === 'outside-symlink') {
      const outside = path.join(dest, 'outside-agy')
      fs.copyFileSync('/bin/true', outside)
      fs.chmodSync(outside, 0o777)
      fs.symlinkSync(outside, agy)
      owner = outside
    } else {
      fs.copyFileSync('/bin/true', agy)
      fs.chmodSync(agy, 0o755)
      if (scenario === 'user-file') owner = agy
      if (scenario === 'user-parent') owner = current
      if (scenario === 'group-file') fs.chmodSync(agy, 0o775)
      if (scenario === 'other-file') fs.chmodSync(agy, 0o757)
      if (scenario === 'group-parent') fs.chmodSync(current, 0o775)
      if (scenario === 'other-parent') fs.chmodSync(current, 0o757)
    }
    // Model a root-owned installation without requiring root/chown. Keep real
    // file types, symlink resolution and permission bits; spy on execution.
    const harness = `
import os, pathlib, shutil, subprocess, sys
from types import SimpleNamespace
fixture, untrusted_owner = pathlib.Path(sys.argv[3]), sys.argv[4]
original_lstat = pathlib.Path.lstat
original_read_bytes = pathlib.Path.read_bytes
original_is_dir = pathlib.Path.is_dir
def fixture_lstat(p, *args, **kwargs):
    info = list(original_lstat(p, *args, **kwargs))
    info[4] = 1000 if str(p) == untrusted_owner else 0
    # The probe walks every ancestor up to /. Model them all as root-owned and not
    # group/other-writable (the CI runner puts TMPDIR under /tmp, which is 1777).
    if p != fixture and fixture.is_relative_to(p):
        info[0] &= ~0o022
    return os.stat_result(info)
def fixture_read_bytes(p):
    if not p.is_relative_to(fixture):
        raise FileNotFoundError(str(p))
    return original_read_bytes(p)
pathlib.Path.lstat = fixture_lstat
pathlib.Path.read_bytes = fixture_read_bytes
pathlib.Path.is_dir = lambda p: p.is_relative_to(fixture) and original_is_dir(p)
shutil.which = lambda _: None
def record_execution(argv, **kwargs):
    assert argv[1:] == ['--version'], argv
    (fixture / 'executed').write_text(str(argv[0]))
    return SimpleNamespace(returncode=0, stdout='1.6.0\\n')
subprocess.run = record_execution
`
    const result = spawnSync(
      'bash',
      ['-c', `python3 - "$@" <<'PY'\n${harness}\n${body}\nPY`, 'agy-probe', bundle, install, dest, owner],
      { encoding: 'utf8', timeout: 10_000 },
    )
    assert.equal(result.status, 0, result.stderr)
    const trusted = scenario === 'trusted' || scenario === 'internal-symlink'
    assert.equal(fs.existsSync(path.join(dest, 'executed')), trusted, 'untrusted agy must never execute')
    assert.equal(
      JSON.parse(fs.readFileSync(path.join(bundle, 'catalog.json')))[0].cli_version,
      trusted ? '1.6.0' : 'latest',
    )
    if (!trusted) assert.match(result.stderr, /Gemini agy version unknown:/)
  })
}

test('host keeps the ACP minimum and validation_url; maintenance uses the pinned agy versions', () => {
  const pyCheck = `
import importlib.util, io, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(root / 'scripts'))

def load_mod(name, rel):
    spec = importlib.util.spec_from_file_location(name, root / rel)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod

host_mod = load_mod('gemini_host_contract', 'scripts/gemini-host.py')
assert host_mod.MIN_AGY_VERSION == '1.6.0', host_mod.MIN_AGY_VERSION
assert host_mod.agy_version_meets_min('1.6.0') is True
assert host_mod.agy_version_meets_min('1.6.1') is True
assert host_mod.agy_version_meets_min('1.6.7') is True
assert host_mod.agy_version_meets_min('1.5.31') is False

# ControlHandler.send_json_error accepts validation_url without TypeError and emits it in JSON
captured = {}
class DummyHandler(host_mod.ControlHandler):
    def __init__(self):
        self._headers_sent = False
        self.wfile = io.BytesIO()
    def send_response(self, status):
        captured['status'] = status
    def send_header(self, k, v):
        captured.setdefault('headers', {})[k] = v
    def end_headers(self):
        pass

h = DummyHandler()
h.send_json_error(403, 'gemini_account_ineligible', 'ToS disabled', upstream_reason='TOS_VIOLATION', validation_url='https://forms.gle/test123')
body = json.loads(h.wfile.getvalue().decode('utf-8'))
assert captured['status'] == 403
assert body['validation_url'] == 'https://forms.gle/test123', body

maint_mod = load_mod('gemini_maint_contract', 'scripts/gemini-maintenance.py')
patch_mod = load_mod('gemini_agy_patch_contract', 'scripts/gemini_agy_patch.py')
assert patch_mod.AGY_DEFAULT_VERSION == '1.6.7'
assert list(patch_mod.AGY_SUPPORTED) == ['1.6.7', '1.6.1', '1.6.0', '1.5.31', '1.5.27', '1.5.20']
assert maint_mod.classify_agy.__module__ == host_mod.classify_agy.__module__ == 'gemini_agy_patch'
import tempfile
with tempfile.TemporaryDirectory(prefix='maint-drift-') as td:
    td_path = pathlib.Path(td)
    inst = td_path / 'install'
    bnd = td_path / 'bundle-v1.5.094.AbCdEf'
    inst.mkdir()
    bnd.mkdir()
    (inst / 'VERSION').write_text('1.5.114\\n', encoding='utf-8')
    m_obj = maint_mod.Maintenance.__new__(maint_mod.Maintenance)
    m_obj.install = inst
    m_obj.bundle = bnd
    assert m_obj.bundle_version() == '1.5.094', m_obj.bundle_version()
    assert m_obj.control_plane_version() == '1.5.114', m_obj.control_plane_version()
    assert maint_mod.version_order(m_obj.bundle_version()) < maint_mod.version_order(m_obj.control_plane_version())
print('PY_CONTRACT_OK')
`
  const res = spawnSync('python3', ['-B', '-c', pyCheck, root], {
    encoding: 'utf8',
    timeout: 15_000,
  })
  assert.equal(res.status, 0, res.stderr || res.stdout)
  assert.match(res.stdout, /PY_CONTRACT_OK/)
})

test('prepare_gemini_maintenance and prepare_gemini_host fetch artifact-grant helpers and pass --subscription-dir', (t) => {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const defs = script.split('\nCOMMAND="install"\n')[0]
  assert.ok(defs.length < script.length, 'installer COMMAND="install" marker must exist')

  const maintStart = script.indexOf('prepare_gemini_maintenance() (')
  const maintBlock = script.slice(maintStart, script.indexOf('\n)', maintStart))
  assert.match(maintBlock, /"\$\{GEMINI_DEFAULT_FETCH_FILES\[@\]\}"/)
  assert.match(maintBlock, /fetch_gemini_artifact_grant_module/)

  const hostStart = script.indexOf('prepare_gemini_host() (')
  const hostBlock = script.slice(hostStart, script.indexOf('\n)', hostStart))
  assert.match(hostBlock, /"\$\{GEMINI_DEFAULT_FETCH_FILES\[@\]\}"/)
  assert.match(hostBlock, /fetch_gemini_artifact_grant_module/)
  assert.match(hostBlock, /--subscription-dir/)

  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-grant-install-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  const hostDir = path.join(dest, 'host')
  fs.mkdirSync(hostDir, { mode: 0o700 })
  fs.mkdirSync(path.join(dest, 'data/crag-gemini-subscription'), { recursive: true })
  const fetchedLog = path.join(dest, 'fetched.log')
  const argsLog = path.join(dest, 'fetch_args.log')

  const patchedDefs = defs.replace('local host_dir=/usr/local/lib/vm2api-gemini', 'local host_dir="$TEST_HOST_DIR"')
  const harness = `
${patchedDefs}
INSTALL_DIR="$1"
TEST_HOST_DIR="$2"
FETCHED_LOG="$3"
ARGS_LOG="$4"
NO_START=0
HOST_ARCH=amd64
GEMINI_PAYLOAD_SOURCE=
VM2API_GEMINI_PAYLOAD_SOURCE=
env_get() { :; }
prepare_gemini_maintenance() { :; }
prepare_gemini_dependencies() { :; }
gemini_node_supported() { return 0; }
gemini_apparmor_userns_restricted() { return 1; }
info() { :; }
err() { echo "$*" >&2; }
systemctl() {
  if [ "$1" = show ]; then
    echo 255
    return 0
  fi
  return 1
}
uname() { echo Linux; }
fetch_gemini_host_file() {
  echo "$3" >> "$FETCHED_LOG"
  mkdir -p "$(dirname "$4")"
  case "$3" in
    deploy/gemini-host.service.example)
      printf '%s\\n' '@DEFAULT_PAYLOAD_ARGS@' > "$4"
      ;;
    deploy/payload.json)
      printf '%s\\n' '{"geminiDefaultLinuxAmd64":{"tag":"payload-2026.12.06-gemini-0.6.15","assets":{"manifest.json":{"sha256":"'"$(printf 'a%.0s' {1..64})"'"},"crag-license-public.pem":{"sha256":"'"$(printf 'b%.0s' {1..64})"'"}}}}' > "$4"
      ;;
    scripts/fetch-default-gemini.py)
      printf '%s\\n' '# --reuse-agy --subscription-dir' '# runs fetch-artifact-grant.mjs' > "$4"
      ;;
    *)
      : > "$4"
      ;;
  esac
}
python3() {
  if [ "$1" = "-I" ] && [[ "$2" == */scripts/fetch-default-gemini.py ]]; then
    local staging_root="\${2%/scripts/fetch-default-gemini.py}"
    [ -f "$staging_root/legacy/scripts/install-gemini-payload.mjs" ] || { echo "missing install-gemini-payload.mjs" >&2; return 1; }
    [ -f "$staging_root/scripts/fetch-artifact-grant.mjs" ] || { echo "missing fetch-artifact-grant.mjs" >&2; return 1; }
    [ -f "$staging_root/legacy/node/src/lib/gemini/artifact-grant.mjs" ] || { echo "missing gemini/artifact-grant.mjs" >&2; return 1; }
    printf '%s\\n' "\${@:3}" > "$ARGS_LOG"
    return 42
  fi
  command python3 "$@"
}
prepare_gemini_host v1.5.146 image required
`
  const harnessPath = path.join(dest, 'harness.sh')
  fs.writeFileSync(harnessPath, harness, 'utf8')
  const result = spawnSync('bash', [harnessPath, dest, hostDir, fetchedLog, argsLog], {
    encoding: 'utf8',
    timeout: 10_000,
  })
  assert.equal(result.status, 1, result.stderr)
  const fetched = fs.readFileSync(fetchedLog, 'utf8').trim().split('\n')
  assert.ok(fetched.includes('scripts/fetch-default-gemini.py'), fetched)
  assert.ok(fetched.includes('scripts/fetch-artifact-grant.mjs'), fetched)
  assert.ok(fetched.includes('legacy/node/src/lib/gemini/artifact-grant.mjs'), fetched)
  const fetchArgs = fs.readFileSync(argsLog, 'utf8').trim().split('\n')
  const subIdx = fetchArgs.indexOf('--subscription-dir')
  assert.ok(subIdx >= 0, `expected --subscription-dir in ${JSON.stringify(fetchArgs)}`)
  assert.equal(fetchArgs[subIdx + 1], path.join(dest, 'data/crag-gemini-subscription'))

  // Regression: latest install.sh must remain backward-compatible with historical
  // v2.0.0..v2.0.141 / v1.5.146..v1.5.160 tags where fetch-artifact-grant.mjs still
  // imports ../src/lib/admin/artifact-grant.mjs and src/lib/gemini/artifact-grant.mjs does not exist.
  const legacyFetchedLog = path.join(dest, 'legacy-fetched.log')
  const legacyHarness = `
${patchedDefs}
INSTALL_DIR="$1"
TEST_HOST_DIR="$2"
FETCHED_LOG="$3"
NO_START=0
HOST_ARCH=amd64
GEMINI_PAYLOAD_SOURCE=
VM2API_GEMINI_PAYLOAD_SOURCE=
env_get() { :; }
prepare_gemini_maintenance() { :; }
prepare_gemini_dependencies() { :; }
gemini_node_supported() { return 0; }
gemini_apparmor_userns_restricted() { return 1; }
info() { :; }
err() { echo "$*" >&2; }
systemctl() {
  if [ "$1" = show ]; then echo 255; return 0; fi
  return 1
}
uname() { echo Linux; }
fetch_gemini_host_file() {
  echo "$3" >> "$FETCHED_LOG"
  mkdir -p "$(dirname "$4")"
  case "$3" in
    legacy/node/src/lib/gemini/artifact-grant.mjs|src/lib/gemini/artifact-grant.mjs)
      return 1
      ;;
    deploy/gemini-host.service.example)
      printf '%s\\n' '@DEFAULT_PAYLOAD_ARGS@' > "$4"
      ;;
    deploy/payload.json)
      printf '%s\\n' '{"geminiDefaultLinuxAmd64":{"tag":"payload-2026.12.06-gemini-0.6.15","assets":{"manifest.json":{"sha256":"'"$(printf 'a%.0s' {1..64})"'"},"crag-license-public.pem":{"sha256":"'"$(printf 'b%.0s' {1..64})"'"}}}}' > "$4"
      ;;
    scripts/fetch-default-gemini.py)
      printf '%s\\n' '# --reuse-agy --subscription-dir' '# runs fetch-artifact-grant.mjs' > "$4"
      ;;
    scripts/fetch-artifact-grant.mjs)
      printf '%s\\n' "import { validateArtifactGrantResponse } from '../src/lib/admin/artifact-grant.mjs'" > "$4"
      ;;
    *)
      : > "$4"
      ;;
  esac
}
python3() {
  if [ "$1" = "-I" ] && [[ "$2" == */scripts/fetch-default-gemini.py ]]; then
    local staging_root="\${2%/scripts/fetch-default-gemini.py}"
    [ -f "$staging_root/src/lib/admin/artifact-grant.mjs" ] || { echo "missing legacy admin/artifact-grant.mjs" >&2; return 1; }
    return 42
  fi
  command python3 "$@"
}
prepare_gemini_host v2.0.139 image required
`
  const legacyHarnessPath = path.join(dest, 'legacy-harness.sh')
  fs.writeFileSync(legacyHarnessPath, legacyHarness, 'utf8')
  const legacyResult = spawnSync('bash', [legacyHarnessPath, dest, hostDir, legacyFetchedLog], {
    encoding: 'utf8',
    timeout: 10_000,
  })
  assert.equal(legacyResult.status, 1, legacyResult.stderr)
  const legacyFetched = fs.readFileSync(legacyFetchedLog, 'utf8').trim().split('\n')
  assert.ok(legacyFetched.includes('src/lib/admin/artifact-grant.mjs'), legacyFetched)
  assert.ok(!legacyFetched.includes('legacy/node/src/lib/gemini/artifact-grant.mjs'), legacyFetched)
  assert.ok(!legacyFetched.includes('src/lib/gemini/artifact-grant.mjs'), legacyFetched)
})

test('prepare_gemini_host for the current release fetches no Node files and never asks for node', (t) => {
  const script = fs.readFileSync(path.join(root, 'deploy/install.sh'), 'utf8')
  const defs = script.split('\nCOMMAND="install"\n')[0]
  const dest = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-no-node-install-'))
  t.after(() => fs.rmSync(dest, { recursive: true, force: true }))
  const hostDir = path.join(dest, 'host')
  fs.mkdirSync(hostDir, { mode: 0o700 })
  fs.mkdirSync(path.join(dest, 'data/crag-gemini-subscription'), { recursive: true })
  const fetchedLog = path.join(dest, 'fetched.log')
  const argsLog = path.join(dest, 'fetch_args.log')
  const harness = `
${defs.replace('local host_dir=/usr/local/lib/vm2api-gemini', 'local host_dir="$TEST_HOST_DIR"')}
INSTALL_DIR="$1"
TEST_HOST_DIR="$2"
FETCHED_LOG="$3"
ARGS_LOG="$4"
REPO="$5"
NO_START=0
HOST_ARCH=amd64
GEMINI_PAYLOAD_SOURCE=
VM2API_GEMINI_PAYLOAD_SOURCE=
env_get() { :; }
prepare_gemini_maintenance() { :; }
prepare_gemini_dependencies() { :; }
require_gemini_node() { echo "node must not be required" >&2; exit 3; }
gemini_apparmor_userns_restricted() { return 1; }
info() { :; }
err() { echo "$*" >&2; }
systemctl() {
  if [ "$1" = show ]; then echo 255; return 0; fi
  return 1
}
uname() { echo Linux; }
fetch_gemini_host_file() {
  echo "$3" >> "$FETCHED_LOG"
  mkdir -p "$(dirname "$4")"
  if [ "$3" = deploy/payload.json ]; then
    printf '%s\\n' '{"geminiDefaultLinuxAmd64":{"tag":"payload-2026.12.06-gemini-0.6.15","assets":{"manifest.json":{"sha256":"'"$(printf 'a%.0s' {1..64})"'"},"crag-license-public.pem":{"sha256":"'"$(printf 'b%.0s' {1..64})"'"}}}}' > "$4"
  else
    cp "$REPO/$3" "$4"
  fi
}
python3() {
  if [ "$1" = "-I" ] && [[ "$2" == */scripts/fetch-default-gemini.py ]]; then
    printf '%s\\n' "\${@:3}" > "$ARGS_LOG"
    return 42
  fi
  command python3 "$@"
}
prepare_gemini_host v9.9.9 image required
`
  const harnessPath = path.join(dest, 'harness.sh')
  fs.writeFileSync(harnessPath, harness, 'utf8')
  const result = spawnSync('bash', [harnessPath, dest, hostDir, fetchedLog, argsLog, root], {
    encoding: 'utf8',
    timeout: 10_000,
  })
  assert.equal(result.status, 1, result.stderr)
  const fetched = fs.readFileSync(fetchedLog, 'utf8').trim().split('\n')
  assert.ok(fetched.includes('scripts/fetch-default-gemini.py'), fetched)
  assert.deepEqual(
    fetched.filter((file) => file.endsWith('.mjs')),
    [],
  )
  assert.ok(fs.readFileSync(argsLog, 'utf8').split('\n').includes('--subscription-dir'))
})
