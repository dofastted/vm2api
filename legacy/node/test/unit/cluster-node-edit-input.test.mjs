import test from 'node:test'
import assert from 'node:assert/strict'
import { ClusterManager, parseNodeInput } from '../../src/lib/cluster/cluster-manager.mjs'
import { mergeNodeEdit } from '../../src/lib/cluster/node-edit.mjs'
import { agentRef, agentSocketPath, isSshKeyId, parseAgentRef } from '../../src/lib/cluster/ssh-agent-ref.mjs'
import { createAuthHandler } from '../../src/lib/cluster/ssh-auth.mjs'
import { assertConnectAuth } from '../../src/lib/cluster/ssh-link.mjs'

const KEY_ID_A = 'prod_vps-01'
const KEY_ID_B = 'BackupKey_02'
const LEGACY_PEM = '-----BEGIN OPENSSH PRIVATE KEY-----\nlegacy-key-body\n-----END OPENSSH PRIVATE KEY-----'

function fixture(input = {}) {
  const { password, private_key, passphrase, ...node } = parseNodeInput(
    {
      host: 'node.example.test',
      port: 2222,
      username: 'operator',
      label: 'Node A',
      auth_type: 'password',
      password: 'original-password',
      host_key_alg: 'ssh-ed25519',
      host_key_sha256: `SHA256:${'A'.repeat(43)}`,
      jump_node_id: 'node-jump',
      ...input,
    },
    { requireHostKey: true },
  )
  return {
    node: { ...node, id: 'node-a', created_at: '2026-10-01T00:00:00.000Z', updated_at: '2026-10-18T00:00:00.000Z' },
    secrets: { password, privateKey: private_key, passphrase },
  }
}

function edit(saved, patch) {
  const next = mergeNodeEdit(saved.node, saved.secrets, { expected_updated_at: saved.node.updated_at, ...patch })
  return { normalized: parseNodeInput(next, { requireHostKey: true }) }
}

function keyFixture(sshKeyId = KEY_ID_A) {
  return fixture({ auth_type: 'key', password: undefined, ssh_key_id: sshKeyId })
}

function legacyKeyFixture() {
  const saved = keyFixture()
  // Simulate legacy DB row where old raw/encrypted private key was filtered out at read boundary.
  saved.secrets.privateKey = null
  saved.secrets.keyRebindRequired = true
  return saved
}

test('node edits reject unknown fields and changes to identity, jump node or pinned host key', () => {
  const saved = fixture()
  for (const field of [
    'unknown',
    'id',
    'created_at',
    'updated_at',
    'jump_node_id',
    'host_key_alg',
    'host_key_sha256',
  ]) {
    assert.throws(() => edit(saved, { [field]: 'replacement' }), { code: 'invalid_node_patch', status: 400 }, field)
  }
  for (const patch of [null, undefined, [], 'name', 42]) {
    assert.throws(() => mergeNodeEdit(saved.node, saved.secrets, patch), { code: 'invalid_node_patch' })
  }
})

test('node edits require the exact saved configuration version before merging fields', () => {
  const saved = fixture()
  for (const version of [undefined, '', null, 123]) {
    assert.throws(() => edit(saved, { expected_updated_at: version }), { code: 'invalid_node_patch', status: 400 })
  }
  assert.throws(() => edit(saved, { expected_updated_at: '2026-10-17T00:00:00.000Z', label: 'Stale rename' }), {
    code: 'node_edit_conflict',
    status: 409,
  })
  assert.equal(edit(saved, { label: 'Current rename' }).normalized.label, 'Current rename')
})

test('merging metadata preserves omitted credentials without mutating its inputs', () => {
  for (const saved of [fixture(), keyFixture()]) {
    const original = structuredClone(saved)
    const patch = Object.freeze({ label: ' Renamed node ' })
    const { normalized } = edit(saved, patch)
    assert.equal(normalized.label, 'Renamed node')
    assert.equal(normalized.password, saved.secrets.password)
    assert.equal(normalized.private_key, saved.secrets.privateKey)
    assert.equal(normalized.passphrase, null)
    assert.equal(normalized.jump_node_id, saved.node.jump_node_id)
    assert.equal(normalized.host_key_sha256, saved.node.host_key_sha256)
    assert.deepEqual(saved, original)
  }
})

test('an explicitly empty password or ssh_key_id is rejected instead of silently keeping the saved secret', () => {
  assert.throws(() => edit(fixture(), { password: '' }), { code: 'missing_password', status: 400 })
  assert.throws(() => edit(keyFixture(), { ssh_key_id: '' }), { code: 'missing_ssh_key_id', status: 400 })
  assert.throws(() => edit(keyFixture(), { ssh_key_id: '   ' }), { code: 'missing_ssh_key_id', status: 400 })
  for (const [saved, field] of [
    [fixture(), 'password'],
    [keyFixture(), 'ssh_key_id'],
  ]) {
    assert.throws(() => edit(saved, { [field]: null }), { code: 'invalid_node_patch', status: 400 })
  }
})

test('switching from password to key requires a valid ssh_key_id and removes the password', () => {
  const saved = fixture()
  saved.secrets.privateKey = agentRef(KEY_ID_A)
  for (const patch of [{ auth_type: 'key' }, { auth_type: 'key', ssh_key_id: '' }, { auth_type: 'key', ssh_key_id: '   ' }]) {
    assert.throws(() => edit(saved, patch), { code: 'missing_ssh_key_id', status: 400 })
  }
  for (const badId of ['../escape', '-leading-dash', 'has space', 'a'.repeat(49)]) {
    assert.throws(() => edit(saved, { auth_type: 'key', ssh_key_id: badId }), { code: 'invalid_ssh_key_id', status: 400 })
  }
  const { normalized } = edit(saved, { auth_type: 'key', ssh_key_id: KEY_ID_B })
  assert.equal(normalized.auth_type, 'key')
  assert.equal(normalized.private_key, agentRef(KEY_ID_B))
  assert.equal(normalized.password, null)
  assert.equal(normalized.passphrase, null)
})

test('switching from key to password requires a newly submitted password and removes the agent reference', () => {
  const saved = keyFixture()
  saved.secrets.password = 'inactive-old-password'
  for (const patch of [{ auth_type: 'password' }, { auth_type: 'password', password: '' }]) {
    assert.throws(() => edit(saved, patch), { code: 'missing_password', status: 400 })
  }
  const { normalized } = edit(saved, { auth_type: 'password', password: 'replacement-password' })
  assert.equal(normalized.password, 'replacement-password')
  assert.equal(normalized.private_key, null)
  assert.equal(normalized.passphrase, null)
})

test('replacing ssh_key_id updates the stored agent reference and preserves case sensitivity', () => {
  const saved = keyFixture(KEY_ID_A)
  const { normalized } = edit(saved, { ssh_key_id: KEY_ID_B })
  assert.equal(normalized.private_key, `agent:${KEY_ID_B}`)
  assert.equal(normalized.passphrase, null)
  assert.equal(normalized.password, null)
})

test('omitting ssh_key_id retains a valid agent ref but refuses legacy non-agent keys until rebound', () => {
  const valid = keyFixture(KEY_ID_A)
  const { normalized } = edit(valid, { label: 'Keep Key' })
  assert.equal(normalized.private_key, `agent:${KEY_ID_A}`)

  // Legacy key cannot be retained on metadata/connection edit without explicit rebind
  const legacy = legacyKeyFixture()
  assert.throws(() => edit(legacy, { host: 'new-host.example.test' }), {
    code: 'ssh_key_rebind_required',
    status: 409,
  })
  // Rebinding legacy node to a valid ssh_key_id succeeds
  const rebound = edit(legacy, { ssh_key_id: KEY_ID_B }).normalized
  assert.equal(rebound.auth_type, 'key')
  assert.equal(rebound.private_key, `agent:${KEY_ID_B}`)
  assert.equal(rebound.passphrase, null)
})

test('raw private_key, privateKey, and passphrase fields are always rejected on join and edit', () => {
  for (const rawPatch of [
    { private_key: LEGACY_PEM },
    { privateKey: LEGACY_PEM },
    { passphrase: '' },
    { passphrase: 'secret' },
    { auth_type: 'key', private_key: LEGACY_PEM },
  ]) {
    assert.throws(() => edit(fixture(), rawPatch), { code: 'raw_private_key_rejected', status: 400 })
    assert.throws(() => edit(keyFixture(), rawPatch), { code: 'raw_private_key_rejected', status: 400 })
    assert.throws(
      () =>
        parseNodeInput({
          host: 'node.example.test',
          username: 'operator',
          auth_type: 'key',
          ssh_key_id: KEY_ID_A,
          ...rawPatch,
        }),
      { code: 'raw_private_key_rejected', status: 400 },
    )
  }
})

test('node edits reject inactive authentication fields and non-string secrets', () => {
  for (const patch of [{ ssh_key_id: KEY_ID_A }, { password: 123 }, { auth_type: 'agent' }]) {
    assert.throws(() => edit(fixture(), patch), {
      code: patch.auth_type ? 'invalid_auth_type' : 'invalid_node_patch',
    })
  }
  assert.throws(() => edit(keyFixture(), { password: '' }), { code: 'invalid_node_patch', status: 400 })
  assert.throws(() => edit(keyFixture(), { ssh_key_id: 123 }), { code: 'invalid_node_patch', status: 400 })
  for (const port of [null, false, {}]) {
    assert.throws(() => edit(fixture(), { port }), { code: 'invalid_port' })
  }
})

test('ssh-agent auth boundary enforces agent:<id>, single identity, and no password fallback', () => {
  assert.equal(isSshKeyId(KEY_ID_A), true)
  assert.equal(parseAgentRef(`agent:${KEY_ID_A}`), KEY_ID_A)
  assert.equal(parseAgentRef(LEGACY_PEM), null)
  assert.equal(agentSocketPath(KEY_ID_A), `/run/vm2api-ssh/${KEY_ID_A}.sock`)

  assert.throws(() => assertConnectAuth('key', LEGACY_PEM), { code: 'ssh_key_rebind_required', status: 409 })
  assert.throws(() => assertConnectAuth('key', null), { code: 'ssh_key_rebind_required', status: 409 })
  assert.doesNotThrow(() => assertConnectAuth('key', `agent:${KEY_ID_A}`))
  assert.doesNotThrow(() => assertConnectAuth('password', null))

  // Agent auth handler must NEVER fall back to password even if password is present in creds
  let seenSocket = null
  const problems = []
  const handler = createAuthHandler(
    { username: 'operator', authType: 'key', privateKey: `agent:${KEY_ID_A}`, password: 'should-not-be-used' },
    {
      createAgent: (sockPath) => {
        seenSocket = sockPath
        return {
          getIdentities: (cb) => cb(null, [{ id: 1 }, { id: 2 }]), // 2 identities -> must reject
        }
      },
      onAgentProblem: (p) => problems.push(p),
    },
  )
  let offered = null
  handler(['publickey', 'password'], false, (m) => {
    offered = m
  })
  assert.equal(seenSocket, `/run/vm2api-ssh/${KEY_ID_A}.sock`)
  assert.equal(offered.type, 'agent')
  offered.agent.getIdentities((err) => {
    assert.ok(err instanceof Error)
  })
  assert.deepEqual(problems, ['identity_count'])
  // Second round after failure must stop (never offer password)
  let second = 'unset'
  handler(['password'], false, (m) => {
    second = m
  })
  assert.equal(second, false)
})

test('endpoint fields are normalized before candidate verification', () => {
  const saved = fixture()
  const { normalized } = edit(saved, {
    host: ` ${saved.node.host} `,
    username: ` ${saved.node.username} `,
    port: String(saved.node.port),
  })
  assert.equal(normalized.host, saved.node.host)
  assert.equal(normalized.username, saved.node.username)
  assert.equal(normalized.port, saved.node.port)
})

// The pre-check cannot stop a concurrent writer, so the endpoint clash surfaces from
// the database itself. PostgreSQL raises SQLSTATE 23505 on `idx_cluster_nodes_endpoint`;
// before this was recognized the panel saw a bare 500 instead of 409 node_exists.
function pgUniqueViolation() {
  return Object.assign(new Error('duplicate key value violates unique constraint "idx_cluster_nodes_endpoint"'), {
    code: '23505',
    constraint: 'idx_cluster_nodes_endpoint',
  })
}

function managerWithInsert(insert) {
  return new ClusterManager({
    repo: { get: () => null, findByEndpoint: () => null, insert, list: () => [], directLinks: () => new Map() },
    dataDir: '/tmp',
  })
}

const addInput = {
  host: 'node.example.test',
  port: 2222,
  username: 'operator',
  auth_type: 'password',
  password: 'pw',
  host_key_alg: 'ssh-ed25519',
  host_key_sha256: `SHA256:${'A'.repeat(43)}`,
}

test('a racing endpoint insert reports 409 node_exists for both PostgreSQL and legacy SQLite', () => {
  for (const err of [
    pgUniqueViolation(),
    new Error('UNIQUE constraint failed: cluster_nodes.host, cluster_nodes.port, cluster_nodes.username'),
  ]) {
    const manager = managerWithInsert(() => {
      throw err
    })
    assert.throws(() => manager.add(addInput), { status: 409, code: 'node_exists' })
  }
})

test('an insert failure that is not an endpoint clash keeps its own identity', () => {
  // Only the endpoint index may be translated: a different constraint, or 23505 without
  // a constraint name, must not be masked as a user-facing 409.
  for (const err of [
    Object.assign(new Error('deadlock detected'), { code: '40P01' }),
    Object.assign(new Error('duplicate key value violates unique constraint "cluster_nodes_pkey"'), {
      code: '23505',
      constraint: 'cluster_nodes_pkey',
    }),
    Object.assign(new Error('duplicate key value'), { code: '23505' }),
  ]) {
    const manager = managerWithInsert(() => {
      throw err
    })
    assert.throws(
      () => manager.add(addInput),
      (thrown) => thrown === err,
    )
  }
})
