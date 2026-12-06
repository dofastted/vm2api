import test from 'node:test'
import assert from 'node:assert/strict'
import { SLOT_CAPS_NODE } from '../../src/lib/cluster/placement.mjs'
import { codexRoleMatches, slotContainerBody } from '../../src/lib/cluster/remote-slot.mjs'
import { REMOTE_CRAG_ENTRY, REMOTE_KERNEL_ENTRY } from '../../src/lib/vm/slot-engine.mjs'
import { CODEX_SLOT_ROLE, slotContainerCommand } from '../../src/lib/vm/vm-runtime.mjs'
import { slotHost } from '../../src/lib/vm/slot-host.mjs'
import { startSlotReady } from '../../src/lib/vm/slot-runtime.mjs'
import { kernelCpuCommand } from '../../src/lib/vm/kernel-cpu.mjs'

const gpt = { id: 'vm-codex-01', platform: 'openai', family: 'codex', node_id: 'node-a', kernel: 'ubuntu-24.04' }
const claude = { id: 'vm-03', platform: 'anthropic', node_id: 'node-a', kernel: 'ubuntu-24.04' }

function body(vm) {
  return slotContainerBody(vm, {
    image: 'vm2api/kin-slot-ubuntu-24.04:abc',
    network: 'kin-codex-01-net',
    remoteDir: '/home/node/vms/vm-codex-01',
    user: '1000:1000',
    routing: {},
  })
}

test('a node can host a GPT slot because its Codex kernel stays on the control plane', () => {
  assert.equal(SLOT_CAPS_NODE.has('codex'), true)
  assert.equal(slotHost(gpt).supports('codex'), true)
  assert.equal(slotHost(gpt).supports('engine_switch'), false)
  assert.equal(slotHost(claude).supports('official_cc'), false)
})

test('a remote GPT container idles instead of booting the Claude kernel', () => {
  const spec = body(gpt)
  assert.deepEqual(spec.Cmd, ['sleep', 'infinity'])
  assert.equal(spec.Labels['kin.vm.role'], CODEX_SLOT_ROLE)
})

for (const runtime of [undefined, { type: 'docker' }]) {
  test(`a remote Claude slot uses the live kernel entry (${runtime?.type || 'default'} runtime)`, () => {
    const spec = body({ ...claude, runtime })
    assert.equal(REMOTE_KERNEL_ENTRY, '/opt/kin-live/kin-kernel')
    assert.deepEqual(
      spec.Cmd,
      kernelCpuCommand([REMOTE_KERNEL_ENTRY, '--gateway-worker', '--config', '/run/kin/kernel.json']),
    )
    assert.equal(spec.Labels['kin.vm.role'], undefined)
    assert.equal(spec.Labels['kin.vm.runtime'], 'docker')
  })
}

test('a remote Claude slot switched to CRAG v2 boots the live kernel with the userns sandbox', () => {
  const spec = body({ ...claude, dataplane: 'crag', crag_kernel_version: 'v2' })
  assert.deepEqual(spec.Cmd, [REMOTE_CRAG_ENTRY, '--gateway-worker', '--config', '/run/kin/kernel.json'])
  assert.equal(spec.HostConfig.Init, true)
  const [privileges, seccomp, apparmor] = spec.HostConfig.SecurityOpt
  assert.equal(privileges, 'no-new-privileges')
  assert.equal(apparmor, 'apparmor=unconfined')
  assert.equal(JSON.parse(seccomp.slice('seccomp='.length)).defaultAction, 'SCMP_ACT_ERRNO')
})

test('local Claude commands retain their bind-mounted and wrapped kernel entries', () => {
  assert.deepEqual(
    slotContainerCommand(claude),
    kernelCpuCommand(['/usr/local/bin/kin-kernel', '--gateway-worker', '--config', '/run/kin/kernel.json']),
  )
  assert.deepEqual(
    slotContainerCommand(claude, { wrapKernel: true }),
    kernelCpuCommand(['/home/kincli/.kin/kin-kernel', '--gateway-worker', '--config', '/run/kin/kernel.json']),
  )
  assert.deepEqual(slotContainerCommand(gpt), ['sleep', 'infinity'])
})

test('local CPU wrapping respects both explicit and inherited CRAG routing', () => {
  const argv = ['/home/kincli/.kin/kin-kernel', '--gateway-worker', '--config', '/run/kin/kernel.json']
  assert.deepEqual(slotContainerCommand({ ...claude, dataplane: 'crag' }, { wrapKernel: true }), argv)
  assert.deepEqual(
    slotContainerCommand(claude, { wrapKernel: true, routing: { inference: { dataplane: 'crag' } } }),
    argv,
  )
})

test('remote KVM slots retain the runner image command for both platforms', () => {
  for (const vm of [claude, gpt]) {
    const spec = body({ ...vm, runtime: { type: 'kvm' } })
    assert.equal(spec.Labels['kin.vm.runtime'], 'kvm')
    assert.equal(Object.hasOwn(spec, 'Cmd'), false)
    assert.equal(spec.Env.includes('KIN_KVM_KERNEL_CPU_LIMIT=1'), vm === claude)
  }
})

test('remote KVM CPU opt-in follows inherited routing and explicit Claude overrides', () => {
  const kvm = { ...claude, runtime: { type: 'kvm' } }
  for (const [target, enabled] of [
    [kvm, false],
    [{ ...kvm, dataplane: 'wrap' }, true],
  ]) {
    const spec = slotContainerBody(target, {
      image: 'kvm',
      network: 'network',
      remoteDir: '/fixture',
      user: '1000:1000',
      routing: { inference: { dataplane: 'crag' } },
    })
    assert.equal(spec.Env.includes('KIN_KVM_KERNEL_CPU_LIMIT=1'), enabled)
  }
})

test('a remote GPT container still running kin-kernel is recreated', () => {
  const idle = { Config: { Labels: { 'kin.vm.role': CODEX_SLOT_ROLE } } }
  const crashLoop = { Config: { Labels: { 'kin.vm.runtime': 'docker' } } }
  assert.equal(codexRoleMatches(idle, gpt), true)
  assert.equal(codexRoleMatches(crashLoop, gpt), false)
  assert.equal(codexRoleMatches(crashLoop, claude), true)
  assert.equal(codexRoleMatches(idle, claude), false)
})
test('a freshly built GPT KVM container matches on the next start', () => {
  const kvm = { ...gpt, runtime: { type: 'kvm' } }
  const spec = body(kvm)
  assert.equal(spec.Labels['kin.vm.runtime'], 'kvm')
  assert.equal(spec.Labels['kin.vm.role'], undefined)
  const built = { Config: { Labels: spec.Labels } }
  assert.equal(codexRoleMatches(built, kvm), true)
  assert.equal(codexRoleMatches(built, { ...claude, runtime: { type: 'kvm' } }), true)
})

// Since #2876 Codex slots (remote ones included) run on the host Codex kernel by
// default, with a node slot's egress dialled from the node. The container boot
// path below is the KIN_CODEX_REQUIRE_VM=1 opt-out.
test('with KIN_CODEX_REQUIRE_VM=1 a failed remote GPT boot is returned and does not start the Codex kernel', async (t) => {
  const prev = process.env.KIN_CODEX_REQUIRE_VM
  process.env.KIN_CODEX_REQUIRE_VM = '1'
  t.after(() => {
    if (prev === undefined) delete process.env.KIN_CODEX_REQUIRE_VM
    else process.env.KIN_CODEX_REQUIRE_VM = prev
  })
  let kernelStarts = 0
  const boot = { ok: false, code: 'slot_image_build_failed', error: 'node image build failed' }
  const result = await startSlotReady(gpt, '/tmp/vm2api-unused', {
    ops: {
      startSlot: async () => boot,
      ensureCodexKernel: async () => {
        kernelStarts += 1
        return { ok: true }
      },
    },
  })
  assert.equal(result, boot)
  assert.equal(kernelStarts, 0)
})
