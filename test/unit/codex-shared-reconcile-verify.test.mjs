import { test } from 'node:test'
import assert from 'node:assert/strict'
import { missingSharedAccountRefs } from '../../src/lib/transport/codex-kernel-supervisor.mjs'

test('missingSharedAccountRefs returns expected refs absent from the live registry', () => {
  const listed = [{ ref: 'vm-01' }, { ref: 'vm-02' }, { ref: '' }, { ref: ' vm-03 ' }]
  assert.deepEqual(missingSharedAccountRefs(['vm-01', 'vm-02', 'vm-03', 'vm-04'], listed), ['vm-04'])
})

test('missingSharedAccountRefs trims expected refs the same way as the registry', () => {
  assert.deepEqual(missingSharedAccountRefs([' vm-01 '], [{ ref: 'vm-01' }]), [])
  assert.deepEqual(missingSharedAccountRefs(['vm-01'], [{ nope: 1 }]), ['vm-01'])
})

test('missingSharedAccountRefs tolerates nullish and non-array inputs', () => {
  assert.deepEqual(missingSharedAccountRefs(null, null), [])
  assert.deepEqual(missingSharedAccountRefs(undefined, [{ ref: 'vm-01' }]), [])
  assert.deepEqual(missingSharedAccountRefs(['vm-01'], undefined), ['vm-01'])
  assert.deepEqual(missingSharedAccountRefs(['', '   '], [{ ref: 'vm-01' }]), [])
})
