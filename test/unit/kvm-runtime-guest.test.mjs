import test from 'node:test'
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

test('kvm cloud-init user-data masks systemd-time-wait-sync in bootcmd', () => {
  const userData = fs.readFileSync(path.resolve('docker/kin-kvm/guest/user-data'), 'utf8')
  assert.match(userData, /^#cloud-config\b/m)
  assert.match(userData, /^bootcmd:/m)
  assert.match(userData, /systemctl mask --now --no-block systemd-time-wait-sync\.service/)
})

test('kin-kvm-entry pid_alive and powerdown wait via /proc even when kill -0 fails with EPERM (#2783)', {
  skip: process.platform === 'win32',
}, () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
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

test('kin-kvm-entry stops a custom-erofs guest through its own init and falls back to ACPI powerdown', {
  skip: process.platform === 'win32',
}, () => {
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..')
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
  const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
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
