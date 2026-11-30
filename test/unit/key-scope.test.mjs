import test from 'node:test'
import assert from 'node:assert/strict'
import {
  applyVmPool,
  assertVmScope,
  keyAllowsAgentSessions,
  keyAllowsVm,
  keyScopeFromRecord,
  keyScopeFromRequest,
  normalizeKeyScope,
  vmPoolDenial,
} from '../../src/lib/admin/key-scope.mjs'

const claude = { id: 'vm-01', platform: 'anthropic' }
const codex = { id: 'vm-02', platform: 'openai', family: 'codex' }

test('all is global and ignores a stored VM list', () => {
  const scope = keyScopeFromRecord({ group_type: 'all', allowed_vms: '["vm-01"]' })
  assert.deepEqual(scope, { group_type: 'all', allowed_vms: [], vm_pool_id: null })
  assert.equal(keyAllowsVm(scope, claude), true)
  assert.equal(keyAllowsVm(scope, codex), true)
  assert.deepEqual(keyScopeFromRequest({ apiKeyKind: 'master', apiKeyRecord: { group_type: 'openai' } }), {
    group_type: 'all',
    allowed_vms: [],
    vm_pool_id: null,
  })
})

test('anthropic and openai only allow checked VMs of that platform', () => {
  const scope = normalizeKeyScope({ group_type: 'anthropic', allowed_vms: ['vm-01', 'vm-01', ''] })
  assert.deepEqual(scope, { group_type: 'anthropic', allowed_vms: ['vm-01'], vm_pool_id: null })
  assert.equal(keyAllowsVm(scope, claude), true)
  assert.equal(keyAllowsVm(scope, codex), false)
  assert.equal(keyAllowsVm({ group_type: 'openai', allowed_vms: ['vm-02'] }, claude), false)
  assert.equal(keyAllowsVm({ group_type: 'openai', allowed_vms: ['vm-02'] }, codex), true)
})

test('a platform group cannot be saved with zero VMs or the wrong platform', () => {
  assert.throws(() => normalizeKeyScope({ group_type: 'openai', allowed_vms: [] }), /至少勾选一台 VM/)
  assert.throws(() => normalizeKeyScope({ group_type: 'nope' }), /group_type/)
  assert.throws(() => assertVmScope([claude], { group_type: 'anthropic', allowed_vms: ['missing'] }), /不存在/)
  assert.throws(() => assertVmScope([codex], { group_type: 'anthropic', allowed_vms: ['vm-02'] }), /不属于该分组/)
  assert.deepEqual(assertVmScope([claude, codex], { group_type: 'openai', allowed_vms: ['vm-02'] }), ['vm-02'])
})

test('a status-only patch does not widen or clear an existing scope', () => {
  const current = { group_type: 'anthropic', allowed_vms: '["vm-01"]' }
  assert.equal(normalizeKeyScope({ status: 'disabled' }, { partial: true, current }), null)
  assert.deepEqual(normalizeKeyScope({ group_type: 'all' }, { partial: true, current }), {
    group_type: 'all',
    allowed_vms: [],
    vm_pool_id: null,
  })
})

test('a named pool is the only schedule set and a dead pool does not widen', () => {
  const bound = normalizeKeyScope({ vm_pool_id: 'pool_abcd1234', group_type: 'all' })
  assert.deepEqual(bound, { group_type: 'all', allowed_vms: [], vm_pool_id: 'pool_abcd1234' })
  const live = applyVmPool(bound, () => ({ id: 'pool_abcd1234', enabled: true, vm_ids: ['vm-02'] }))
  assert.equal(keyAllowsVm(live, codex), true)
  assert.equal(keyAllowsVm(live, claude), false)
  const moved = applyVmPool(bound, () => ({ id: 'pool_abcd1234', enabled: true, vm_ids: ['vm-01'] }))
  assert.equal(keyAllowsVm(moved, codex), false)
  assert.equal(keyAllowsVm(moved, claude), true)
  for (const vm_pool_error of ['missing', 'disabled', 'empty']) {
    const dead = applyVmPool(bound, () =>
      vm_pool_error === 'missing' ? null : { enabled: vm_pool_error !== 'disabled', vm_ids: [] },
    )
    assert.equal(dead.vm_pool_error, vm_pool_error)
    assert.equal(keyAllowsVm(dead, claude), false)
    assert.equal(keyAllowsVm(dead, codex), false)
    assert.equal(vmPoolDenial(dead).code, 'vm_pool_unavailable')
  }
  const replaced = normalizeKeyScope(
    { group_type: 'anthropic', allowed_vms: ['vm-01'] },
    { partial: true, current: { group_type: 'all', vm_pool_id: 'pool_abcd1234' } },
  )
  assert.equal(replaced.vm_pool_id, null)
  assert.deepEqual(replaced.allowed_vms, ['vm-01'])
})

test('api category allows anthropic and openai groups without VMs', () => {
  const anthropic = normalizeKeyScope({ group_type: 'anthropic', allowed_vms: [], category: 'api' })
  assert.deepEqual(anthropic, { group_type: 'anthropic', allowed_vms: [], vm_pool_id: null })

  const openai = normalizeKeyScope({ group_type: 'openai', allowed_vms: [] }, { isApi: true })
  assert.deepEqual(openai, { group_type: 'openai', allowed_vms: [], vm_pool_id: null })

  const current = { group_type: 'all', allowed_vms: '[]', category: 'api' }
  const patched = normalizeKeyScope({ group_type: 'openai' }, { partial: true, current })
  assert.deepEqual(patched, { group_type: 'openai', allowed_vms: [], vm_pool_id: null })
})

test('Gemini is a dedicated OAuth scope and cannot inherit VM or API access', () => {
  const scope = normalizeKeyScope({ group_type: ' Gemini ' })
  assert.deepEqual(scope, { group_type: 'gemini', allowed_vms: [], vm_pool_id: null })
  assert.deepEqual(keyScopeFromRecord({ ...scope, allowed_vms: [codex.id], vm_pool_id: 'pool_abcd1234' }), scope)
  assert.equal(keyAllowsVm({ ...scope, allowed_vms: [codex.id] }, codex), false)
  assert.throws(() => normalizeKeyScope({ group_type: 'gemini', allowed_vms: [codex.id] }), {
    code: 'invalid_gemini_key_scope',
  })
  assert.throws(() => normalizeKeyScope({ group_type: 'gemini', vm_pool_id: 'pool_abcd1234' }), {
    code: 'invalid_gemini_key_scope',
  })
  assert.throws(() => normalizeKeyScope({ category: 'api' }, { partial: true, current: scope }), {
    code: 'invalid_gemini_key_scope',
  })
})

test('keyAllowsAgentSessions denies ordinary keys by default and honors explicit allowlist/scope grants', () => {
  // Default fail-closed denial for ordinary managed keys, master keys, and unauthenticated requests.
  assert.equal(keyAllowsAgentSessions(null).allowed, false)
  assert.equal(
    keyAllowsAgentSessions({ apiKeyKind: 'managed', apiKeyRecord: { id: 'key-1', group_type: 'all' } }).allowed,
    false,
  )
  assert.equal(
    keyAllowsAgentSessions({ apiKeyKind: 'managed', apiKeyRecord: { id: 'key-1', group_type: 'anthropic' } }).code,
    'agent_sessions_forbidden',
  )
  assert.equal(keyAllowsAgentSessions({ apiKeyKind: 'master' }).allowed, false)
  assert.equal(keyAllowsAgentSessions({ panelRole: 'admin' }).allowed, false)

  // Platform/category mismatches stay denied even when flagged or allowlisted.
  for (const badRec of [
    { id: 'key-gem', group_type: 'gemini', allow_agent_sessions: true },
    { id: 'key-oai', group_type: 'openai', scopes: ['agent:sessions'] },
    { id: 'key-api', group_type: 'anthropic', category: 'api', allow_agent_sessions: true },
  ]) {
    const res = keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: badRec },
      { routing: { agent_sessions: { allowed_key_ids: [badRec.id] } }, env: {} },
    )
    assert.equal(res.allowed, false)
  }

  // Explicit per-key flag / scope grants.
  assert.deepEqual(
    keyAllowsAgentSessions({
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'key-flag', group_type: 'anthropic', allow_agent_sessions: true },
    }),
    { allowed: true, reason: 'key_flag' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'key-scope', group_type: 'all', scopes: '["agent:sessions"]' },
    }),
    { allowed: true, reason: 'key_scope' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({
      apiKeyKind: 'managed',
      apiKeyRecord: { id: 'key-scope-2', group_type: 'all', allowed_scopes: ['native_multisession'] },
    }),
    { allowed: true, reason: 'key_scope' },
  )

  // Explicit routing & env allowlists.
  assert.deepEqual(
    keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: { id: 'key-allow', group_type: 'all' } },
      { routing: { agent_sessions: { allowed_key_ids: ['key-allow'] } }, env: {} },
    ),
    { allowed: true, reason: 'key_allowlist' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: { id: 'key-env', group_type: 'anthropic' } },
      { routing: {}, env: { KIN_AGENT_SESSIONS_ALLOWLIST_KEYS: 'key-other,key-env' } },
    ),
    { allowed: true, reason: 'key_allowlist' },
  )
  // Explicit per-key false overrides allowlist.
  assert.equal(
    keyAllowsAgentSessions(
      { apiKeyKind: 'managed', apiKeyRecord: { id: 'key-denied', group_type: 'all', allow_agent_sessions: false } },
      { routing: { agent_sessions: { allowed_key_ids: ['key-denied'] } }, env: {} },
    ).allowed,
    false,
  )

  // Master & panel admin opt-in flags.
  assert.deepEqual(
    keyAllowsAgentSessions({ apiKeyKind: 'master' }, { routing: { agent_sessions: { allow_master: true } }, env: {} }),
    { allowed: true, reason: 'master_allowlisted' },
  )
  assert.deepEqual(
    keyAllowsAgentSessions({ apiKeyKind: 'master' }, { routing: {}, env: { KIN_AGENT_SESSIONS_ALLOW_MASTER: '1' } }),
    { allowed: true, reason: 'master_allowlisted' },
  )
  assert.equal(
    keyAllowsAgentSessions(
      { apiKeyKind: 'master' },
      { routing: { agent_sessions: { allow_master: false } }, env: { KIN_AGENT_SESSIONS_ALLOW_MASTER: '1' } },
    ).allowed,
    false,
  )
})
