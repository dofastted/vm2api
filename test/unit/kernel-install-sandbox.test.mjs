import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import { fileURLToPath } from 'node:url'
import {
  inspectContainerOutcome,
  cragDockerAppArmorProfile,
  cragDockerSandboxArgs,
  nativeSlotSandboxNeedsRecreate,
  suspendVmRuntimeRestart,
} from '../../src/lib/vm/vm-runtime.mjs'

const profileUrl = new URL('../../src/lib/vm/crag-v2-seccomp.json', import.meta.url)
const profile = JSON.parse(fs.readFileSync(profileUrl, 'utf8'))
const native = { id: 'vm-13', dataplane: 'crag', crag_kernel_version: 'v2' }
const output = (securityOpts, restart = 'unless-stopped', init = 'true') =>
  `false|0|kin-eg-local||kin-os/ubuntu:24.04|existing-host|docker||false|${restart}|${JSON.stringify(securityOpts)}|${init}|sha256:image|vm-13|${'a'.repeat(64)}`

const reorderedProfile = Object.fromEntries(Object.entries(profile).reverse())

test('later native manual start upgrades a default or unconfined container but keeps the exact narrow sandbox', () => {
  for (const securityOpts of [
    [],
    ['no-new-privileges'],
    ['no-new-privileges', 'seccomp=unconfined'],
    ['seccomp={"defaultAction":"SCMP_ACT_ALLOW"}'],
  ]) {
    const observed = inspectContainerOutcome('kin-13', { run: () => ({ ok: true, stdout: output(securityOpts) }) })
    assert.equal(observed.status, 'found')
    assert.equal(nativeSlotSandboxNeedsRecreate(observed.container, native), true)
  }
  for (const seccomp of [
    `seccomp=${JSON.stringify(profile)}`,
    `seccomp=${JSON.stringify(profile, null, 2)}`,
    `seccomp=${JSON.stringify(reorderedProfile)}`,
    `seccomp=${fileURLToPath(profileUrl)}`,
  ]) {
    const observed = inspectContainerOutcome('kin-13', {
      run: () => ({ ok: true, stdout: output(['no-new-privileges', seccomp]) }),
    })
    assert.equal(
      nativeSlotSandboxNeedsRecreate(
        observed.container,
        native,
        {},
        {
          appArmorEnabled: false,
          userNamespaceRestricted: false,
        },
      ),
      false,
      'already secured native target must be reused when AppArmor is off',
    )
  }
  const restricted = inspectContainerOutcome('kin-13', {
    run: () => ({ ok: true, stdout: output(['no-new-privileges', `seccomp=${JSON.stringify(profile)}`]) }),
  })
  assert.equal(
    nativeSlotSandboxNeedsRecreate(restricted.container, native, {}, { userNamespaceRestricted: true }),
    true,
    'Ubuntu AppArmor userns policy requires a recreated container',
  )
  assert.equal(
    nativeSlotSandboxNeedsRecreate(restricted.container, native, {}, { appArmorEnabled: true }),
    true,
    'docker-default denies /proc/self uid_map writes and mount with EACCES',
  )
  const unrestricted = inspectContainerOutcome('kin-13', {
    run: () => ({
      ok: true,
      stdout: output(['no-new-privileges', `seccomp=${JSON.stringify(profile)}`, 'apparmor=unconfined']),
    }),
  })
  assert.equal(
    nativeSlotSandboxNeedsRecreate(unrestricted.container, native, {}, { userNamespaceRestricted: true }),
    true,
    'unconfined still enters Ubuntu unprivileged_userns confinement',
  )
  assert.equal(
    nativeSlotSandboxNeedsRecreate(null, native),
    false,
    'new container gets the normal native creation profile',
  )
  assert.equal(nativeSlotSandboxNeedsRecreate({ securityOpts: [] }, { ...native, dataplane: 'wrap' }), false)
  assert.equal(nativeSlotSandboxNeedsRecreate({ securityOpts: [] }, { ...native, runtime: { type: 'kvm' } }), false)
})

test('stopped kernel installation disables only Docker restart policy, without start, reset or recreation', () => {
  const mutations = []
  const result = suspendVmRuntimeRestart(native, {
    run(argv) {
      if (argv[1] === 'inspect') return { ok: true, stdout: output(['no-new-privileges']) }
      mutations.push(argv)
      assert.deepEqual(argv, ['docker', 'update', '--restart', 'no', 'a'.repeat(64)])
      return { ok: true }
    },
  })
  assert.equal(result.ok, true)
  assert.equal(mutations.length, 1)
})

test('policy suspension is idempotent and refuses uncertain Docker state rather than replacing a live slot', () => {
  for (const [run, expected] of [
    [
      (argv) => {
        assert.equal(argv[1], 'inspect')
        return { ok: true, stdout: output([], 'no') }
      },
      true,
    ],
    [
      (argv) => {
        assert.equal(argv[1], 'inspect')
        return { ok: true, stdout: output([]).slice(0, -64) }
      },
      false,
    ],
    [
      (argv) => {
        assert.equal(argv[1], 'inspect')
        return { ok: false, code: 1, stderr: 'Error: No such object: kin-13' }
      },
      true,
    ],
    [
      (argv) => {
        assert.equal(argv[1], 'inspect')
        return { ok: false, code: 1, stderr: 'permission denied connecting to Docker daemon' }
      },
      false,
    ],
  ]) {
    const result = suspendVmRuntimeRestart(native, { run })
    assert.equal(result.ok, expected)
    if (!expected) assert.equal(result.code, 'kernel_restart_policy_failed')
  }
})

test('named userns profile is stable and ordinary AppArmor hosts retain their sandbox', () => {
  assert.equal(
    cragDockerAppArmorProfile({ userNamespaceRestricted: true, appArmorEnabled: true }),
    'vm2api-crag-docker',
  )
  assert.equal(cragDockerAppArmorProfile({ userNamespaceRestricted: false, appArmorEnabled: true }), 'unconfined')
  assert.equal(cragDockerAppArmorProfile({ userNamespaceRestricted: false, appArmorEnabled: false }), null)
  const secured = inspectContainerOutcome('kin-13', {
    run: () => ({
      ok: true,
      stdout: output(['no-new-privileges', `seccomp=${JSON.stringify(profile)}`, 'apparmor=vm2api-crag-docker']),
    }),
  })
  assert.equal(nativeSlotSandboxNeedsRecreate(secured.container, native, {}, { userNamespaceRestricted: true }), false)
})

test('profile selection reads the Ubuntu host restriction sysctl', (t) => {
  const original = fs.readFileSync
  const reads = []
  t.mock.method(fs, 'readFileSync', (file, ...args) => {
    reads.push(String(file))
    if (file === '/proc/sys/kernel/apparmor_restrict_unprivileged_userns') return '1\n'
    return original(file, ...args)
  })
  assert.equal(cragDockerAppArmorProfile(), 'vm2api-crag-docker')
  assert.deepEqual(reads, ['/proc/sys/kernel/apparmor_restrict_unprivileged_userns'])
})

test('crag-v2-seccomp.json keeps 0x10020000 and allows 0x50020000 NetNS+MountNS unshare plus lo/inotify/mount syscalls', () => {
  const unshareRules = profile.syscalls.filter((r) => Array.isArray(r.names) && r.names.includes('unshare'))
  const hasLegacyMountNs = unshareRules.some(
    (r) =>
      r.action === 'SCMP_ACT_ALLOW' &&
      Array.isArray(r.args) &&
      r.args.some((a) => a.index === 0 && a.value === 268566528 && a.op === 'SCMP_CMP_EQ'),
  )
  const hasNetMountNs = unshareRules.some(
    (r) =>
      r.action === 'SCMP_ACT_ALLOW' &&
      Array.isArray(r.args) &&
      r.args.some((a) => a.index === 0 && a.value === 1342308352 && a.op === 'SCMP_CMP_EQ'),
  )
  assert.equal(hasLegacyMountNs, true, 'existing unshare(0x10020000) rule must stay intact')
  assert.equal(hasNetMountNs, true, 'new unshare(0x50020000 = CLONE_NEWUSER|CLONE_NEWNS|CLONE_NEWNET) rule required')

  const hasSyscallAllow = (name) =>
    profile.syscalls.some((r) => Array.isArray(r.names) && r.names.includes(name) && r.action === 'SCMP_ACT_ALLOW')
  assert.equal(hasSyscallAllow('ioctl'), true)
  assert.equal(hasSyscallAllow('inotify_init1'), true)
  assert.equal(hasSyscallAllow('inotify_add_watch'), true)
  const allowsAfInetSocket = profile.syscalls.some(
    (r) =>
      Array.isArray(r.names) &&
      r.names.includes('socket') &&
      r.action === 'SCMP_ACT_ALLOW' &&
      Array.isArray(r.args) &&
      r.args.some(
        (a) => a.index === 0 && ((a.op === 'SCMP_CMP_LT' && a.value > 2) || (a.op === 'SCMP_CMP_EQ' && a.value === 2)),
      ),
  )
  assert.equal(allowsAfInetSocket, true, 'socket(AF_INET, ...) required for private lo activation')

  const mountFlags = new Set(
    profile.syscalls
      .filter((r) => Array.isArray(r.names) && r.names.includes('mount') && r.action === 'SCMP_ACT_ALLOW')
      .flatMap((r) =>
        Array.isArray(r.args) ? r.args.filter((a) => a.index === 3 && a.op === 'SCMP_CMP_EQ').map((a) => a.value) : [],
      ),
  )
  assert.equal(mountFlags.has(278528), true, 'MS_REC|MS_PRIVATE required')
  assert.equal(mountFlags.has(4096), true, 'MS_BIND required')
  assert.equal(mountFlags.has(4129), true, 'MS_BIND|MS_REMOUNT|MS_RDONLY required')

  // Default CRAG v2 native_multisession keeps crag-v2-seccomp.json even on V4 custom-os so unshare(0x50020000) is permitted;
  // explicit co_located_256m opt-out drops seccomp override on V4 custom-os.
  const multiVm = {
    ...native,
    kernel: 'debian-13',
    capabilities: ['headless_claude_bridge_v1', 'generation_controls_v3'],
  }
  const args = cragDockerSandboxArgs(
    multiVm,
    {},
    { runtimeMode: 'custom-os', appArmorEnabled: false, userNamespaceRestricted: false },
  )
  assert.equal(
    args.some((a) => a.startsWith('seccomp=')),
    true,
  )
  const coLocatedArgs = cragDockerSandboxArgs(
    { ...multiVm, shm_profile: 'co_located_256m' },
    {},
    { runtimeMode: 'custom-os', appArmorEnabled: false, userNamespaceRestricted: false },
  )
  assert.equal(
    coLocatedArgs.some((a) => a.startsWith('seccomp=')),
    false,
  )
})
