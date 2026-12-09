import assert from 'node:assert/strict'
import { tmpdir } from 'node:os'
import test from 'node:test'
import { ClusterManager } from '../../src/lib/cluster/cluster-manager.mjs'
import { ClusterNodesRepo } from '../../src/lib/db/repos/cluster-nodes-repo.mjs'
import { getTestPgUrl, openTestDatabase } from '../lib/pg-test-db.mjs'

test('PG18 keeps VPS creator metadata through edits and excludes it from ordinary node reads', {
  skip: !getTestPgUrl(),
}, async (t) => {
  const { db, pgPool, close } = await openTestDatabase({ prefix: 'kin_vps_creator' })
  t.after(close)
  const repo = new ClusterNodesRepo(db, { pgPool })
  const spec = {
    label: 'QA',
    port: 22,
    username: 'ssh-user',
    auth_type: 'password',
    password: 'test-vps-password',
    host_key_alg: 'ssh-ed25519',
    host_key_sha256: 'SHA256:' + 'A'.repeat(43),
  }
  const creator = { source: 'session', user_id: 'panel-account-a', username: 'operator' }
  const master = { source: 'master_key', user_id: null, username: null }
  const now = '2026-12-08T00:00:00.000Z'
  const old = repo.insert({ ...spec, id: 'node-old', host: 'old.example.test' }, now)
  const manager = new ClusterManager({ repo, dataDir: tmpdir() })
  t.mock.method(manager, '_attach', () => {})
  const first = manager.add({ ...spec, host: 'first.example.test', created_by: master }, creator)
  assert.deepEqual(first.created_by, creator)
  const second = await repo.insertAsync(
    { ...spec, id: 'node-second', host: 'second.example.test', created_by: master },
    now,
  )
  assert.equal(repo.updateLabel(first.id, 'Renamed', first.updated_at).label, 'Renamed')
  const expected = { [old.id]: null, [first.id]: creator, [second.id]: master }

  assert.deepEqual(
    Object.fromEntries(repo.list({ includeCreatedBy: true }).map((node) => [node.id, node.created_by])),
    expected,
  )
  const withCreators = await repo.listAsync({ includePlatform: true, includeCreatedBy: true })
  assert.deepEqual(Object.fromEntries(withCreators.map((node) => [node.id, node.created_by])), expected)
  assert.equal(withCreators.find((node) => node.id === first.id).label, 'Renamed')
  assert.ok(withCreators.every((node) => !Object.hasOwn(node, 'password')))
  assert.ok((await repo.listAsync()).every((node) => !Object.hasOwn(node, 'created_by')))
  assert.equal(Object.hasOwn(repo.get(first.id), 'created_by'), false)
})
