import test from 'node:test'
import assert from 'node:assert/strict'
import { destroyVmRuntime, inspectContainerOutcome, stopVmRuntime } from '../../src/lib/vm/vm-runtime.mjs'
import { isDockerInspectNotFound } from '../../src/lib/vm/docker-container.mjs'

test('isDockerInspectNotFound matches docker inspect stderr for absent names', () => {
  assert.equal(isDockerInspectNotFound({ stderr: 'Error: No such object: kin-05' }), true)
  assert.equal(isDockerInspectNotFound({ stderr: 'Error response from daemon: No such container: kin-05' }), true)
  assert.equal(isDockerInspectNotFound({ stderr: 'Cannot connect to the Docker daemon' }), false)
})

test('inspectContainerOutcome: missing container', () => {
  const outcome = inspectContainerOutcome('kin-ghost', {
    run: () => ({
      ok: false,
      stderr: 'Error: No such object: kin-ghost',
      stdout: '',
      code: 1,
    }),
  })
  assert.deepEqual(outcome, { status: 'missing' })
})

test('inspectContainerOutcome: daemon down is an error, not missing', () => {
  const outcome = inspectContainerOutcome('kin-01', {
    run: () => ({
      ok: false,
      stderr: 'Cannot connect to the Docker daemon at unix:///var/run/docker.sock',
      stdout: '',
      code: 1,
    }),
  })
  assert.equal(outcome.status, 'error')
  assert.match(outcome.error, /Cannot connect/)
})

test('inspectContainerOutcome: found parses running state', () => {
  const outcome = inspectContainerOutcome('kin-01', {
    run: () => ({
      ok: true,
      stdout: 'true|12345|kin-px-net|2026-01-01T00:00:00Z|img|host|docker||false',
      stderr: '',
    }),
  })
  assert.equal(outcome.status, 'found')
  assert.equal(outcome.container.running, true)
  assert.equal(outcome.container.pid, 12345)
})

const containerId = 'a'.repeat(64)
const inspectLine = ({ vmId = 'vm-01', running = true, restartPolicy = 'unless-stopped' } = {}) =>
  `${running}|12345|kin-eg-test|2026-01-01T00:00:00Z|img|host|docker||false|${restartPolicy}|[]|true|sha256:image|${vmId}|${containerId}`
const found = { ok: true, stdout: inspectLine() }
const removed = { ok: true, stdout: containerId }
const missing = { ok: false, code: 1, stderr: 'Error: No such container: kin-01' }
const unavailable = { ok: false, code: 1, stderr: 'Cannot connect to the Docker daemon' }

test('reclaim teardown removes the inspected container ID and confirms absence by name', () => {
  const replies = [found, removed, missing]
  const calls = []
  const outcome = destroyVmRuntime(
    { id: 'vm-01' },
    {
      requireConfirmation: true,
      run(argv) {
        calls.push(argv)
        return replies.shift()
      },
    },
  )
  assert.equal(outcome.teardownConfirmed, true)
  assert.equal(outcome.action, 'removed')
  assert.equal(calls[0][1], 'inspect')
  assert.equal(calls[0].at(-1), 'kin-01')
  assert.deepEqual(calls[1], ['docker', 'rm', '-f', containerId])
  assert.equal(calls[2][1], 'inspect')
  assert.equal(calls[2].at(-1), 'kin-01')
})

test('no verified teardown on daemon failure, failed removal, or a replaced container', () => {
  for (const replies of [[unavailable], [found, unavailable], [found, removed, unavailable], [found, removed, found]]) {
    const outcome = destroyVmRuntime({ id: 'vm-01' }, { requireConfirmation: true, run: () => replies.shift() })
    assert.equal(outcome.ok, false)
    assert.equal(outcome.teardownConfirmed, undefined)
  }
  const absent = destroyVmRuntime({ id: 'vm-01' }, { requireConfirmation: true, run: () => missing })
  assert.equal(absent.teardownConfirmed, true)
  assert.equal(absent.action, 'absent')
})

test('stop rejects a colliding container label before restart-policy or stop mutations', () => {
  for (const vmId of ['vm-001', ' 001', '001 ']) {
    const calls = []
    const outcome = stopVmRuntime(
      { id: '001' },
      {
        run(argv) {
          calls.push(argv)
          return { ok: true, stdout: inspectLine({ vmId }) }
        },
      },
    )

    assert.equal(outcome.ok, false)
    assert.equal(outcome.code, 'vm_container_identity_mismatch')
    assert.equal(calls.length, 1)
    assert.equal(calls[0][1], 'inspect')
  }
})

test('stop preserves the exact-label lifecycle and targets the inspected immutable id', () => {
  const calls = []
  const outcome = stopVmRuntime(
    { id: '001' },
    {
      run(argv) {
        calls.push(argv)
        if (argv[1] === 'inspect') return { ok: true, stdout: inspectLine({ vmId: '001' }) }
        return { ok: true, stdout: '' }
      },
    },
  )

  assert.equal(outcome.ok, true)
  assert.equal(outcome.action, 'stopped')
  assert.deepEqual(calls[1], ['docker', 'update', '--restart', 'no', containerId])
  assert.deepEqual(calls[2], ['docker', 'stop', '-t', '3', containerId])
})

test('destroy rejects a colliding container label without removing it', () => {
  const calls = []
  const outcome = destroyVmRuntime(
    { id: '001' },
    {
      run(argv) {
        calls.push(argv)
        return { ok: true, stdout: inspectLine({ vmId: 'vm-001' }) }
      },
    },
  )

  assert.equal(outcome.ok, false)
  assert.equal(outcome.code, 'vm_container_identity_mismatch')
  assert.equal(calls.length, 1)
  assert.equal(calls[0][1], 'inspect')
})
