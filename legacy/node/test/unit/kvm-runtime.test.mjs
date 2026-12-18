import test from 'node:test'
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { slotContainerBody } from '../../src/lib/cluster/remote-slot.mjs'
import { RFC4122_UUID_RE } from '../../src/lib/identity/rfc4122-uuid.mjs'
import {
  KVM_CAPS,
  buildKvmRunArgs,
  computerDockerArgs,
  shouldPublishComputer,
  ensureSlotGuestBinDir,
  slotGuestBinMountArgs,
} from '../../src/lib/vm/vm-runtime.mjs'
import { writeKernelConfig } from '../../src/lib/transport/rust-kernel-supervisor.mjs'

const vm = {
  id: 'vm-02',
  kernel: 'ubuntu-24.04',
  timezone: 'UTC',
  locale: 'en_US.UTF-8',
  machine: {
    memory: '1g',
    vcpus: 2,
    disk_gb: 20,
    cpu_model: 'qemu64',
    mac: '52:54:00:11:22:33',
    smbios: {
      manufacturer: 'Dell Inc.',
      product: 'OptiPlex 7090',
      version: '1.0',
      family: 'OptiPlex',
      serial: 'ABC123',
      uuid: '11111111-2222-3333-4444-555555555555',
    },
    disk_serial: 'KIN123',
  },
  fingerprint: { hostname: 'guest-02', guest_machine_id: 'abc123' },
}

const kvmArgsProjectRoot = path.join(os.tmpdir(), 'kin-kvm-run-args')

function argsFor(accel, target = vm, routing = {}) {
  fs.mkdirSync(kvmArgsProjectRoot, { recursive: true })
  return buildKvmRunArgs({
    vm: target,
    name: 'kin-02',
    image: 'ghcr.io/example/kin-kvm-ubuntu:24.04',
    hostName: 'guest-02',
    network: 'kin-eg-px',
    memory: '1g',
    accel,
    uid: 10002,
    gid: 987,
    home: '/data/vms/vm-02/cli-home',
    runDir: '/data/vms/vm-02/run',
    kvmDir: '/data/vms/vm-02/kvm',
    workerBin: '/opt/kin-gateway/bin/kin-worker',
    kernelBin: '/opt/kin-gateway/bin/kin-kernel',
    shares: 'home,run',
    hostOf: (p) => p,
    projectRoot: kvmArgsProjectRoot,
    routing,
  })
}

test('local KVM CPU opt-in excludes GPT and explicit or inherited CRAG', () => {
  for (const [target, routing, enabled] of [
    [vm, {}, true],
    [{ ...vm, platform: 'openai', family: 'codex' }, {}, false],
    [{ ...vm, dataplane: 'crag' }, {}, false],
    [vm, { inference: { dataplane: 'crag' } }, false],
    [{ ...vm, dataplane: 'wrap' }, { inference: { dataplane: 'crag' } }, true],
  ]) {
    const args = argsFor('tcg', target, routing)
    assert.equal(args.includes('KIN_KVM_KERNEL_CPU_LIMIT=1'), enabled)
  }
})

test('kvm docker run mounts slot paths, stop-timeout 30, memory overhead', () => {
  const args = argsFor('tcg')
  assert.equal(args[0], 'docker')
  assert.equal(args[1], 'run')
  assert.equal(args[args.indexOf('--restart') + 1], 'no')
  assert.equal(args[args.indexOf('--stop-timeout') + 1], '30')
  assert.equal(args[args.indexOf('--memory') + 1], '1536m')
  assert.equal(args.includes('--device'), false)
  assert.ok(args.includes('/data/vms/vm-02/cli-home:/slot/home'))
  assert.ok(args.includes('/data/vms/vm-02/run:/slot/run'))
  assert.ok(args.includes('/data/vms/vm-02/kvm:/slot/kvm'))
  assert.ok(
    args.includes(`${path.join(kvmArgsProjectRoot, 'data', 'run', 'slot-guest-bin')}:/opt/kin-guest/usr/local/bin:ro`),
  )
  assert.ok(args.includes('kin.vm.runtime=kvm'))
  assert.ok(args.includes('KIN_KVM_ACCEL=tcg'))
  assert.ok(args.includes('KIN_KVM_MEMORY_MB=1024'))
  assert.ok(args.includes('KIN_KVM_SHARES=home,run'))
  assert.equal(args.includes('--user'), false)
  assert.equal(args.includes('--read-only'), false)
  assert.equal(args.includes('KILL'), false, 'local KVM must not grant CAP_KILL')
  for (const cap of ['SETUID', 'SETGID', 'SETPCAP', 'CHOWN', 'FOWNER', 'DAC_OVERRIDE']) {
    assert.equal(args[args.indexOf('--cap-add', args.indexOf(cap) - 1) + 1] === cap || args.includes(cap), true)
    const i = args.indexOf(cap)
    assert.ok(i > 0 && args[i - 1] === '--cap-add', cap)
  }
})

test('slotGuestBinMountArgs mounts a staging dir with only kin-worker and kin-kernel', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-bin-'))
  const deployBin = path.join(root, 'deploy-bin')
  fs.mkdirSync(deployBin, { recursive: true })
  fs.writeFileSync(path.join(deployBin, 'kin-worker'), 'worker')
  fs.writeFileSync(path.join(deployBin, 'kin-kernel'), 'kernel')
  fs.writeFileSync(path.join(deployBin, 'kin-egress'), 'egress')
  const workerBin = path.join(deployBin, 'kin-worker')
  const kernelBin = path.join(deployBin, 'kin-kernel')
  const stage = ensureSlotGuestBinDir(root, { workerBin, kernelBin })
  assert.deepEqual(fs.readdirSync(stage).sort(), ['kin-kernel', 'kin-worker'])
  assert.deepEqual(
    slotGuestBinMountArgs({
      projectRoot: root,
      workerBin,
      kernelBin,
      guestBinDir: '/usr/local/bin',
    }),
    ['-v', `${stage}:/usr/local/bin:ro`],
  )
  fs.rmSync(root, { recursive: true, force: true })
})

test('slot-guest-bin entries resolve inside the slot and follow host replacements', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-bin-'))
  const deployBin = path.join(root, 'deploy-bin')
  fs.mkdirSync(deployBin, { recursive: true })
  const workerBin = path.join(deployBin, 'kin-worker')
  const kernelBin = path.join(deployBin, 'kin-kernel')
  fs.writeFileSync(workerBin, 'worker-v1', { mode: 0o755 })
  fs.writeFileSync(kernelBin, 'kernel-v1', { mode: 0o755 })
  const stage = ensureSlotGuestBinDir(root, { workerBin, kernelBin })
  // The slot only sees the mounted dir; a symlink to the host path would dangle there.
  for (const name of ['kin-worker', 'kin-kernel']) {
    const st = fs.lstatSync(path.join(stage, name))
    assert.equal(st.isSymbolicLink(), false, name)
    assert.equal(st.mode & 0o777, 0o755, name)
  }
  assert.equal(fs.readFileSync(path.join(stage, 'kin-worker'), 'utf8'), 'worker-v1')
  const tmp = `${workerBin}.new`
  fs.writeFileSync(tmp, 'worker-v2', { mode: 0o755 })
  fs.renameSync(tmp, workerBin)
  ensureSlotGuestBinDir(root, { workerBin, kernelBin })
  assert.equal(fs.readFileSync(path.join(stage, 'kin-worker'), 'utf8'), 'worker-v2')
  assert.equal(fs.readFileSync(path.join(stage, 'kin-kernel'), 'utf8'), 'kernel-v1')
  // A GPT slot mounts no kernel; the shared dir keeps it for Claude slots.
  ensureSlotGuestBinDir(root, { workerBin, kernelBin: null })
  assert.deepEqual(fs.readdirSync(stage).sort(), ['kin-kernel', 'kin-worker'])
  fs.rmSync(kernelBin)
  ensureSlotGuestBinDir(root, { workerBin, kernelBin })
  assert.deepEqual(fs.readdirSync(stage), ['kin-worker'])
  fs.rmSync(root, { recursive: true, force: true })
})

test('slot-guest-bin stages the real file behind a symlinked host binary', {
  skip: process.platform !== 'linux',
}, () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-bin-'))
  const deployBin = path.join(root, 'deploy-bin')
  fs.mkdirSync(deployBin, { recursive: true })
  const real = path.join(root, 'kin-kernel.real')
  fs.writeFileSync(real, 'kernel-real', { mode: 0o755 })
  const kernelBin = path.join(deployBin, 'kin-kernel')
  fs.symlinkSync(real, kernelBin)
  const stage = ensureSlotGuestBinDir(root, { kernelBin })
  const st = fs.lstatSync(path.join(stage, 'kin-kernel'))
  assert.equal(st.isSymbolicLink(), false)
  assert.equal(fs.readFileSync(path.join(stage, 'kin-kernel'), 'utf8'), 'kernel-real')
  fs.rmSync(root, { recursive: true, force: true })
})

test('slot-guest-bin unlinks staging temp when atomic replace fails', (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-bin-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const deployBin = path.join(root, 'deploy-bin')
  fs.mkdirSync(deployBin, { recursive: true })
  const kernelBin = path.join(deployBin, 'kin-kernel')
  fs.writeFileSync(kernelBin, 'kernel-v1', { mode: 0o755 })
  const linkSync = fs.linkSync
  const renameSync = fs.renameSync
  t.after(() => {
    fs.linkSync = linkSync
    fs.renameSync = renameSync
  })
  // Copy path keeps staged inode separate from deploy-bin so content updates trigger replace.
  fs.linkSync = () => {
    throw Object.assign(new Error('operation not permitted'), { code: 'EPERM' })
  }
  ensureSlotGuestBinDir(root, { kernelBin })
  const stage = path.join(root, 'data', 'run', 'slot-guest-bin')
  const dest = path.join(stage, 'kin-kernel')
  const tmp = `${dest}.${process.pid}.tmp`
  fs.renameSync = (from, to) => {
    if (from === tmp) throw Object.assign(new Error('rename failed'), { code: 'EIO' })
    return renameSync(from, to)
  }
  const next = `${kernelBin}.next`
  fs.writeFileSync(next, 'kernel-v2', { mode: 0o755 })
  renameSync(next, kernelBin)
  assert.throws(() => ensureSlotGuestBinDir(root, { kernelBin }), /rename failed/)
  assert.equal(fs.existsSync(tmp), false)
  assert.equal(fs.readFileSync(dest, 'utf8'), 'kernel-v1')
})

test('slot-guest-bin copies when a hard link is refused and skips identical copies', {
  skip: process.platform !== 'linux',
}, (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-guest-bin-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const deployBin = path.join(root, 'deploy-bin')
  fs.mkdirSync(deployBin, { recursive: true })
  const kernelBin = path.join(deployBin, 'kin-kernel')
  fs.writeFileSync(kernelBin, 'kernel-v1', { mode: 0o755 })
  const linkSync = fs.linkSync
  t.after(() => {
    fs.linkSync = linkSync
  })
  fs.linkSync = () => {
    throw Object.assign(new Error('operation not permitted'), { code: 'EPERM' })
  }
  const stage = ensureSlotGuestBinDir(root, { kernelBin })
  const dest = path.join(stage, 'kin-kernel')
  assert.equal(fs.readFileSync(dest, 'utf8'), 'kernel-v1')
  assert.equal(fs.statSync(dest).mode & 0o777, 0o755)
  const ino = fs.statSync(dest).ino
  ensureSlotGuestBinDir(root, { kernelBin })
  assert.equal(fs.statSync(dest).ino, ino, 'identical copy is not rewritten')
  fs.writeFileSync(kernelBin, 'kernel-v2', { mode: 0o755 })
  ensureSlotGuestBinDir(root, { kernelBin })
  assert.equal(fs.readFileSync(dest, 'utf8'), 'kernel-v2')
})

test('slotGuestBinMountArgs falls back to file mounts without projectRoot', () => {
  assert.deepEqual(
    slotGuestBinMountArgs({
      workerBin: '/opt/a/kin-worker',
      kernelBin: '/opt/b/kin-kernel',
      guestBinDir: '/opt/kin-guest/usr/local/bin',
    }),
    [
      '-v',
      '/opt/a/kin-worker:/opt/kin-guest/usr/local/bin/kin-worker:ro',
      '-v',
      '/opt/b/kin-kernel:/opt/kin-guest/usr/local/bin/kin-kernel:ro',
    ],
  )
})

test('kvm docker run attaches /dev/kvm only with accel kvm', () => {
  const kvm = argsFor('kvm')
  const deviceAt = kvm.indexOf('--device')
  assert.notEqual(deviceAt, -1)
  assert.equal(kvm[deviceAt + 1], '/dev/kvm')
  assert.ok(kvm.includes('KIN_KVM_ACCEL=kvm'))
  const tcg = argsFor('tcg')
  assert.equal(tcg.includes('--device'), false)
  assert.equal(tcg.includes('/dev/kvm'), false)
})

test('an existing container keeps its baked computer name', () => {
  assert.equal(shouldPublishComputer({ running: true, id: 'old' }), false)
  assert.equal(shouldPublishComputer({ running: false, id: 'stopped' }), false)
  assert.equal(shouldPublishComputer(null), true)
  assert.equal(shouldPublishComputer(undefined), true)
})

test('kvm env coerces missing or invalid fingerprint uuid for QEMU', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-fp-bad-uuid-'))
  const kvmDir = path.join(root, 'kvm')
  fs.mkdirSync(path.join(kvmDir, 'fingerprint'), { recursive: true })
  fs.writeFileSync(
    path.join(kvmDir, 'fingerprint', 'qemu-smbios.args'),
    ['-smbios', 'type=1,manufacturer=ASUS,product=System Product Name,sku=SKU', ''].join('\n'),
  )
  const args = buildKvmRunArgs({
    vm,
    name: 'kin-02',
    image: 'ghcr.io/example/kin-kvm-ubuntu:24.04',
    hostName: 'guest-02',
    network: 'kin-eg-px',
    memory: '1g',
    accel: 'tcg',
    uid: 10002,
    gid: 987,
    home: '/data/vms/vm-02/cli-home',
    runDir: '/data/vms/vm-02/run',
    kvmDir,
    shares: 'home,run',
  })
  const uuidEnv = args.find((arg) => String(arg).startsWith('KIN_KVM_SMBIOS_UUID='))
  assert.ok(uuidEnv)
  const value = String(uuidEnv).slice('KIN_KVM_SMBIOS_UUID='.length)
  assert.notEqual(value, '-')
  assert.match(value, RFC4122_UUID_RE)
  fs.rmSync(root, { recursive: true, force: true })
})

test('kvm env uses fingerprint SMBIOS and does not carry smc or rom', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-fp-'))
  const kvmDir = path.join(root, 'kvm')
  fs.mkdirSync(path.join(kvmDir, 'fingerprint'), { recursive: true })
  fs.writeFileSync(
    path.join(kvmDir, 'fingerprint', 'qemu-smbios.args'),
    [
      '-uuid',
      'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
      '-smbios',
      'type=1,manufacturer=Framework,product=Laptop16,version=AB,serial=FW123,uuid=aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee,family=Laptop',
      '',
    ].join('\n'),
  )
  const args = buildKvmRunArgs({
    vm,
    name: 'kin-02',
    image: 'ghcr.io/example/kin-kvm-ubuntu:24.04',
    hostName: 'guest-02',
    network: 'kin-eg-px',
    memory: '1g',
    accel: 'tcg',
    uid: 10002,
    gid: 987,
    home: '/data/vms/vm-02/cli-home',
    runDir: '/data/vms/vm-02/run',
    kvmDir,
    shares: 'home,run',
  })
  assert.ok(args.includes('KIN_KVM_SMBIOS_MANUFACTURER=Framework'))
  assert.ok(args.includes('KIN_KVM_SMBIOS_PRODUCT=Laptop16'))
  assert.equal(
    args.some((arg) => String(arg).includes('OptiPlex')),
    false,
  )
  assert.equal(
    args.some((arg) => /smc_version|rom_hex/i.test(String(arg))),
    false,
  )
  assert.ok(args.includes('KIN_KVM_MAC=52:54:00:11:22:33'))
  assert.ok(args.includes('KIN_KVM_DISK_SERIAL=KIN123'))
  assert.ok(args.includes('KIN_KVM_MEMORY_MB=1024'))
  assert.ok(args.includes('KIN_KVM_VCPUS=2'))
  fs.rmSync(root, { recursive: true, force: true })
})

test('docker computer mounts are read-only and use the persona MAC', () => {
  const args = computerDockerArgs({
    dir: '/data/vms/vm-02/kvm/fingerprint',
    mac: '3c:22:fb:f9:50:9d',
    hostOf: (p) => p,
  })
  assert.equal(args[args.indexOf('--mac-address') + 1], '3c:22:fb:f9:50:9d')
  assert.ok(args.includes('/data/vms/vm-02/kvm/fingerprint:/var/lib/kin-persona:ro'))
  assert.ok(args.includes('/data/vms/vm-02/kvm/fingerprint/system/etc/hostname:/etc/hostname:ro'))
  assert.ok(args.includes('/data/vms/vm-02/kvm/fingerprint/system/etc/kin-computer:/etc/kin-computer:ro'))
  assert.ok(args.includes('/data/vms/vm-02/kvm/fingerprint/system/dmi/id:/etc/kin-dmi:ro'))
  assert.ok(args.includes('/data/vms/vm-02/kvm/fingerprint/system/hardware:/etc/kin-hardware:ro'))
})

test('writeKernelConfig uses guest socket path and runtime_kind kvm', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-kernel-'))
  const written = writeKernelConfig(root, { id: 'vm-02', runtime: { type: 'kvm' } }, { token: 'tok' })
  const doc = JSON.parse(fs.readFileSync(written.configPath, 'utf8'))
  assert.equal(doc.runtime_kind, 'kvm')
  assert.equal(doc.socket_path, '/run/kin-guest/kernel.sock')
  assert.equal(written.socketPath, path.join(root, 'vms', 'vm-02', 'run', 'kernel.sock'))
  fs.rmSync(root, { recursive: true, force: true })
})

test('kvm docker run honors slotCreationLimits pids instead of hardcoding 256', () => {
  const highPids = { ...vm, machine: { ...vm.machine, memory: '4g', pids_limit: 640 } }
  const args = argsFor('kvm', highPids, { slot_capacity: { enabled: false } })
  assert.equal(args[args.indexOf('--pids-limit') + 1], '640')

  const max20 = {
    ...vm,
    machine: { ...vm.machine, memory: '4g' },
    claude: { rate_limit_tier: 'default_claude_max_20x' },
    policy: { sessionSlots: 8, sessionSlotsOverride: true },
  }
  const planArgs = argsFor('kvm', max20, {})
  assert.equal(planArgs[planArgs.indexOf('--pids-limit') + 1], '640')
})

test('kvm cloud-init user-data masks systemd-time-wait-sync in bootcmd', () => {
  const userData = fs.readFileSync(path.resolve('docker/kin-kvm/guest/user-data'), 'utf8')
  assert.match(userData, /^#cloud-config\b/m)
  assert.match(userData, /^bootcmd:/m)
  assert.match(userData, /systemctl mask --now --no-block systemd-time-wait-sync\.service/)
})

test('KVM_CAPS and remote cluster KVM containers do not grant KILL (#2783)', () => {
  assert.equal(KVM_CAPS.includes('KILL'), false, 'KVM_CAPS must not grant CAP_KILL')

  const remote = slotContainerBody(
    {
      id: 'vm-kvm-remote',
      runtime: { type: 'kvm' },
      kernel: 'debian-12',
      machine: { memory: 2048, cpus: 2, disk_gb: 20 },
    },
    { image: 'kin-kvm-debian:12', network: 'bridge', remoteDir: '/srv/slot', accel: 'tcg' },
  )
  assert.equal(remote.HostConfig.CapAdd.includes('KILL'), false)
  assert.deepEqual(remote.HostConfig.CapDrop, ['ALL'])
  assert.ok(remote.HostConfig.StopTimeout >= 30)
})

test('kin-kvm-entry pid_alive and powerdown wait via /proc even when kill -0 fails with EPERM (#2783)', {
  skip: process.platform === 'win32',
}, () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')
  const entrySrc = fs.readFileSync(path.join(repoRoot, 'docker', 'kin-kvm', 'kin-kvm-entry'), 'utf8')
  const start = entrySrc.indexOf('QEMU_PID=')
  const end = entrySrc.indexOf('trap powerdown TERM INT')
  assert.ok(start > 0 && end > start, 'expected QEMU_PID..powerdown section in kin-kvm-entry')
  const helpers = entrySrc.slice(start, end)

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-pdown-'))
  try {
    const procRoot = path.join(tmp, 'proc')
    const slotKvm = path.join(tmp, 'kvm')
    fs.mkdirSync(path.join(procRoot, '233'), { recursive: true })
    fs.mkdirSync(path.join(procRoot, '234'), { recursive: true })
    fs.mkdirSync(slotKvm, { recursive: true })
    fs.writeFileSync(path.join(procRoot, '233', 'stat'), '233 (qemu-system (worker)) S 1 233 233 0 -1 0\n')
    fs.writeFileSync(path.join(procRoot, '234', 'stat'), '234 (qemu-system-x86) Z 1 234 234 0 -1 0\n')

    const script = `
set -euo pipefail
log() { printf '%s\\n' "$*"; }
qmp_cmd() {
  printf 'qmp:%s\\n' "$1" >> "$QMP_LOG"
  if [ "$1" = "system_powerdown" ] && [ "\${SIMULATE_GRACEFUL_EXIT:-0}" = "1" ]; then
    ( sleep 0.08; rm -rf "$KIN_PROC_ROOT/233" ) &
  fi
}
kill() {
  printf 'kill:%s\\n' "$*" >> "$QMP_LOG"
  return 1
}
KIN_KVM_KERNEL_SOCK="$SLOT_KVM/kernel.sock"
KIN_KVM_AGENT_SOCK="$SLOT_KVM/agent.sock"
${helpers}

if [ "$MODE" = "probe" ]; then
  pid_alive 233 && echo "233:alive" || echo "233:dead"
  pid_alive 234 && echo "234:alive" || echo "234:dead"
  pid_alive 999 && echo "999:alive" || echo "999:dead"
  exit 0
fi

QEMU_PID=233
VIRTIOFSD_PID=233
powerdown
`

    const probeRes = spawnSync('bash', ['-c', script], {
      encoding: 'utf8',
      env: {
        ...process.env,
        MODE: 'probe',
        KIN_PROC_ROOT: procRoot,
        SLOT_KVM: slotKvm,
        QMP_LOG: path.join(tmp, 'probe.log'),
      },
    })
    assert.equal(probeRes.status, 0, probeRes.stderr)
    assert.match(probeRes.stdout, /233:alive/)
    assert.match(probeRes.stdout, /234:dead/)
    assert.match(probeRes.stdout, /999:dead/)

    const mkSock = spawnSync(
      'python3',
      ['-c', 'import socket; s = socket.socket(socket.AF_UNIX); s.bind("qmp.sock")'],
      { cwd: slotKvm, encoding: 'utf8' },
    )
    assert.equal(mkSock.status, 0, mkSock.stderr)

    const gracefulLog = path.join(tmp, 'graceful.log')
    const gracefulRes = spawnSync('bash', ['-c', script], {
      encoding: 'utf8',
      env: {
        ...process.env,
        MODE: 'powerdown',
        SIMULATE_GRACEFUL_EXIT: '1',
        KIN_PROC_ROOT: procRoot,
        KIN_KVM_POWERDOWN_WAIT_SEC: '10',
        KIN_KVM_POWERDOWN_POLL_SEC: '0.03',
        SLOT_KVM: slotKvm,
        QMP_LOG: gracefulLog,
      },
    })
    assert.equal(gracefulRes.status, 0, gracefulRes.stderr)
    assert.ok(!fs.existsSync(path.join(procRoot, '233')))
    const gEvents = fs.readFileSync(gracefulLog, 'utf8')
    assert.match(gEvents, /qmp:system_powerdown/)
    assert.doesNotMatch(gEvents, /qmp:quit/)
    assert.doesNotMatch(gracefulRes.stdout, /qemu still alive after SIGKILL attempt/)

    fs.mkdirSync(path.join(procRoot, '233'), { recursive: true })
    fs.writeFileSync(path.join(procRoot, '233', 'stat'), '233 (qemu-system-x86) S 1 233 233 0 -1 0\n')
    const hungLog = path.join(tmp, 'hung.log')
    const hungRes = spawnSync('bash', ['-c', script], {
      encoding: 'utf8',
      env: {
        ...process.env,
        MODE: 'powerdown',
        SIMULATE_GRACEFUL_EXIT: '0',
        KIN_PROC_ROOT: procRoot,
        KIN_KVM_POWERDOWN_WAIT_SEC: '3',
        KIN_KVM_POWERDOWN_POLL_SEC: '0.02',
        SLOT_KVM: slotKvm,
        QMP_LOG: hungLog,
      },
    })
    assert.equal(hungRes.status, 0, hungRes.stderr)
    const hEvents = fs.readFileSync(hungLog, 'utf8')
    assert.match(hEvents, /qmp:system_powerdown/)
    assert.match(hEvents, /qmp:quit/)
    assert.match(hEvents, /kill:-9 233/)
    assert.match(hungRes.stdout, /qemu still alive after SIGKILL attempt/)
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

// custom-erofs guests run kin-guest-init as PID 1: it shuts down cleanly on TERM (shutdown_guest: stop crag,
// sync, unmount the state disk, poweroff) but nothing in the image turns the ACPI power-button event of
// QMP system_powerdown into a shutdown. Every stop therefore waited the whole powerdown window and ended in
// QMP quit. The host now asks PID 1 directly over the guest ssh and keeps system_powerdown as the fallback.
test('kin-kvm-entry stops a custom-erofs guest through its own init and falls back to ACPI powerdown', {
  skip: process.platform === 'win32',
}, () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')
  const entrySrc = fs.readFileSync(path.join(repoRoot, 'docker', 'kin-kvm', 'kin-kvm-entry'), 'utf8')
  const start = entrySrc.indexOf('QEMU_PID=')
  const end = entrySrc.indexOf('trap powerdown TERM INT')
  assert.ok(start > 0 && end > start, 'expected QEMU_PID..powerdown section in kin-kvm-entry')
  const helpers = entrySrc.slice(start, end)

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-kvm-gterm-'))
  try {
    const slotKvm = path.join(tmp, 'kvm')
    const binDir = path.join(tmp, 'bin')
    fs.mkdirSync(slotKvm, { recursive: true })
    fs.mkdirSync(binDir, { recursive: true })
    const mkSock = spawnSync(
      'python3',
      ['-c', 'import socket; s = socket.socket(socket.AF_UNIX); s.bind("qmp.sock")'],
      { cwd: slotKvm, encoding: 'utf8' },
    )
    assert.equal(mkSock.status, 0, mkSock.stderr)

    // External stub: `timeout` can only run programs, so a shell function would never be seen.
    const stub = path.join(binDir, 'kin-guest-exec')
    fs.writeFileSync(
      stub,
      `#!/bin/sh
printf 'guestexec:%s\\n' "$*" >> "$QMP_LOG"
case "\${GUEST_EXEC_MODE:-ok}" in
  ok) ( sleep 0.08; rm -rf "$KIN_PROC_ROOT/233" ) & exit 0 ;;
  ok_but_guest_stays_up) exit 0 ;;
  fail) echo "guest ssh unavailable" >&2; exit 1 ;;
  hang) sleep 30 ;;
esac
`,
      { mode: 0o755 },
    )

    const script = `
set -euo pipefail
log() { printf '%s\\n' "$*"; }
qmp_cmd() {
  printf 'qmp:%s\\n' "$1" >> "$QMP_LOG"
  if [ "$1" = "system_powerdown" ] && [ "\${SIMULATE_ACPI_EXIT:-0}" = "1" ]; then
    ( sleep 0.08; rm -rf "$KIN_PROC_ROOT/233" ) &
  fi
}
kill() {
  printf 'kill:%s\\n' "$*" >> "$QMP_LOG"
  return 1
}
KIN_KVM_KERNEL_SOCK="$SLOT_KVM/kernel.sock"
KIN_KVM_AGENT_SOCK="$SLOT_KVM/agent.sock"
${helpers}
QEMU_PID=233
VIRTIOFSD_PID=233
powerdown
`
    let n = 0
    const run = ({ mode, exec = 'ok', acpiExits = false, withTool = true, extra = {} }) => {
      n += 1
      const procRoot = path.join(tmp, `proc-${n}`)
      fs.mkdirSync(path.join(procRoot, '233'), { recursive: true })
      fs.writeFileSync(path.join(procRoot, '233', 'stat'), '233 (qemu-system-x86) S 1 233 233 0 -1 0\n')
      const log = path.join(tmp, `events-${n}.log`)
      const env = {
        ...process.env,
        PATH: withTool ? `${binDir}:${process.env.PATH}` : process.env.PATH,
        KIN_PROC_ROOT: procRoot,
        // The wait counts iterations, not seconds: 10 x 0.03s must outlast the stubs' 0.08s delayed exit.
        KIN_KVM_POWERDOWN_WAIT_SEC: '10',
        KIN_KVM_POWERDOWN_POLL_SEC: '0.03',
        SLOT_KVM: slotKvm,
        QMP_LOG: log,
        GUEST_EXEC_MODE: exec,
        SIMULATE_ACPI_EXIT: acpiExits ? '1' : '0',
        ...extra,
      }
      if (mode === undefined) delete env.KIN_KVM_MODE
      else env.KIN_KVM_MODE = mode
      const t0 = Date.now()
      const res = spawnSync('bash', ['-c', script], { encoding: 'utf8', env })
      assert.equal(res.status, 0, res.stderr)
      const events = fs.existsSync(log) ? fs.readFileSync(log, 'utf8') : ''
      return { events, stdout: res.stdout, ms: Date.now() - t0, gone: !fs.existsSync(path.join(procRoot, '233')) }
    }

    // 1. custom-erofs, ssh works: PID 1 is told to shut down; no ACPI event, no quit, no SIGKILL.
    const ok = run({ mode: 'custom-erofs' })
    assert.match(ok.events, /guestexec:-- sh -c kill -TERM 1/)
    assert.doesNotMatch(ok.events, /qmp:system_powerdown/)
    assert.doesNotMatch(ok.events, /qmp:quit|kill:-9/)
    assert.match(ok.stdout, /guest init/)
    assert.ok(ok.gone)

    // 2. custom-erofs, guest ssh unavailable: falls back to the ACPI powerdown path unchanged.
    const failed = run({ mode: 'custom-erofs', exec: 'fail', acpiExits: true })
    assert.match(failed.events, /guestexec:/)
    assert.match(failed.events, /qmp:system_powerdown/)
    assert.doesNotMatch(failed.events, /qmp:quit/)
    assert.match(failed.stdout, /QMP system_powerdown/)
    assert.ok(failed.gone)

    // 3. custom-erofs, ssh hangs: the attempt is bounded, then ACPI powerdown runs.
    const hung = run({
      mode: 'custom-erofs',
      exec: 'hang',
      acpiExits: true,
      extra: { KIN_KVM_GUEST_TERM_TIMEOUT_SEC: '0.3' },
    })
    assert.match(hung.events, /qmp:system_powerdown/)
    assert.ok(hung.ms < 5000, `a hanging guest ssh must not stall the stop (took ${hung.ms}ms)`)
    assert.ok(hung.gone)

    // 4. legacy (systemd) guests already honour the ACPI event; TERM to systemd would only re-exec it.
    for (const mode of ['legacy', undefined]) {
      const legacy = run({ mode, acpiExits: true })
      assert.doesNotMatch(legacy.events, /guestexec:/, `mode=${mode}`)
      assert.match(legacy.events, /qmp:system_powerdown/, `mode=${mode}`)
    }

    // 5. custom-erofs without the exec tool on PATH: same fallback.
    const noTool = run({ mode: 'custom-erofs', withTool: false, acpiExits: true })
    assert.doesNotMatch(noTool.events, /guestexec:/)
    assert.match(noTool.events, /qmp:system_powerdown/)

    // 6. TERM accepted but the guest never powers off: the existing quit / SIGKILL escalation still runs.
    const stuck = run({
      mode: 'custom-erofs',
      exec: 'ok_but_guest_stays_up',
      extra: { KIN_KVM_POWERDOWN_WAIT_SEC: '3', KIN_KVM_POWERDOWN_POLL_SEC: '0.02' },
    })
    assert.match(stuck.events, /guestexec:/)
    assert.match(stuck.events, /qmp:quit/)
    assert.match(stuck.events, /kill:-9 233/)
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test('kin-guest-init projects per-slot hostname to /etc/hostname read-only and unmounts on shutdown', () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', '..', '..')
  const guestInitPath = path.join(repoRoot, 'docker', 'kin-kvm', 'guest', 'kin-guest-init')
  const syntax = spawnSync('sh', ['-n', guestInitPath], { encoding: 'utf8' })
  assert.equal(syntax.status, 0, syntax.stderr)
  const src = fs.readFileSync(guestInitPath, 'utf8')
  assert.match(src, /printf '%s\\n' "\$host_val" > "\$RUN_KIN\/hostname"/)
  assert.match(src, /chown 0:0 "\$RUN_KIN\/hostname"/)
  assert.match(src, /chmod 0644 "\$RUN_KIN\/hostname"/)
  assert.match(
    src,
    /if \[ -f \/etc\/hostname \] && \[ ! -L \/etc\/hostname \]; then\s+bind_ro "\$RUN_KIN\/hostname" \/etc\/hostname/,
  )
  assert.match(src, /umount \/etc\/hostname 2>\/dev\/null \|\| true/)
})
