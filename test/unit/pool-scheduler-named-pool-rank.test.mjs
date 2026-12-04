import assert from 'node:assert/strict'
import test from 'node:test'
import { PoolScheduler } from '../../src/lib/pool/pool-scheduler.mjs'
import { VIRTUAL_POOL_IDS } from '../../src/lib/scheduler/scheduler-runtime.mjs'

function makeBaseNode(id, type = 'claude_vm') {
  return {
    node_key: `${type}:${id}`,
    node_type: type,
    node_id: id,
    schedulable: true,
    in_flight: 1,
    effective_in_flight: 1,
    max_concurrency: 4,
    effective_max_concurrency: 4,
    max_sessions: 10,
    active_sessions: 1,
    sessions: [],
  }
}

test('PoolScheduler.seatSnapshot prefers enabled named pools over __virtual_claude__ for queue_depth and schedule_rank (#2792)', () => {
  const disabledPools = new Set(['pool_disabled'])
  const sched = new PoolScheduler({
    schedulerRuntime: {
      isPoolEnabled: (poolId) => !disabledPools.has(poolId),
    },
  })

  const liveSnap = {
    ok: true,
    global_queue_depth: 6,
    queue_max: 50,
    nodes: [
      makeBaseNode('vm-named-1'),
      makeBaseNode('vm-multi-1'),
      makeBaseNode('vm-virtual-only'),
      makeBaseNode('vm-codex-1', 'codex_vm'),
    ],
    pools: [
      {
        pool_id: VIRTUAL_POOL_IDS.all,
        queue_depth: 0,
        ranked_nodes: [
          { node_key: 'claude_vm:vm-named-1', rank: 9 },
          { node_key: 'claude_vm:vm-virtual-only', rank: 8 },
          { node_key: 'codex_vm:vm-codex-1', rank: 7 },
        ],
      },
      {
        pool_id: VIRTUAL_POOL_IDS.claude,
        queue_depth: 0,
        ranked_nodes: [
          { node_key: 'claude_vm:vm-named-1', rank: 3 },
          { node_key: 'claude_vm:vm-multi-1', rank: 4 },
          { node_key: 'claude_vm:vm-virtual-only', rank: 2 },
        ],
      },
      {
        pool_id: VIRTUAL_POOL_IDS.codex,
        queue_depth: 1,
        ranked_nodes: [{ node_key: 'codex_vm:vm-codex-1', rank: 1 }],
      },
      {
        // Disabled named pool must be ignored even if listed in live snapshot.
        pool_id: 'pool_disabled',
        queue_depth: 99,
        ranked_nodes: [{ node_key: 'claude_vm:vm-virtual-only', rank: 1 }],
      },
      {
        pool_id: 'pool_prod_a',
        queue_depth: 0,
        ranked_nodes: [
          { node_key: 'claude_vm:vm-named-1', rank: 1 },
          { node_key: 'claude_vm:vm-multi-1', rank: 2 },
        ],
      },
      {
        pool_id: 'pool_prod_busy',
        queue_depth: 5,
        ranked_nodes: [{ node_key: 'claude_vm:vm-multi-1', rank: null, exclude_reason: 'concurrency_full' }],
      },
    ],
  }

  const snap = sched.seatSnapshot(liveSnap)

  // 1. VM in named pool takes rank from named pool instead of __virtual_claude__ (even when queue_depth is 0).
  assert.equal(snap.seats['vm-named-1'].schedule_rank, 1)
  assert.equal(snap.seats['vm-named-1'].schedule_rank_reason, 'eligible')
  assert.equal(snap.seats['vm-named-1'].queue_depth, 0)

  // 2. VM in multiple enabled named pools surfaces the deepest queue and that pool's rank/reason.
  assert.equal(snap.seats['vm-multi-1'].queue_depth, 5)
  assert.equal(snap.seats['vm-multi-1'].schedule_rank, null)
  assert.equal(snap.seats['vm-multi-1'].schedule_rank_reason, 'concurrency_full')

  // 3. VM only in disabled named pool + virtual pools ignores disabled pool and uses __virtual_claude__ (not __virtual_all__).
  assert.equal(snap.seats['vm-virtual-only'].queue_depth, 0)
  assert.equal(snap.seats['vm-virtual-only'].schedule_rank, 2)

  // 4. Codex VM falls back to __virtual_codex__ rather than __virtual_all__.
  assert.equal(snap.codex_seats['vm-codex-1'].queue_depth, 1)
  assert.equal(snap.codex_seats['vm-codex-1'].schedule_rank, 1)
})

test('PoolScheduler.seatSnapshot prefers active named-pool membership over disabled membership in another named pool (#2792)', () => {
  const sched = new PoolScheduler()
  const snap = sched.seatSnapshot({
    ok: true,
    global_queue_depth: 0,
    queue_max: 50,
    nodes: [makeBaseNode('vm-shared')],
    pools: [
      {
        pool_id: 'pool_where_member_off',
        queue_depth: 3,
        ranked_nodes: [{ node_key: 'claude_vm:vm-shared', rank: null, exclude_reason: 'disabled' }],
      },
      {
        pool_id: 'pool_where_member_on',
        queue_depth: 1,
        ranked_nodes: [{ node_key: 'claude_vm:vm-shared', rank: 1 }],
      },
    ],
  })

  assert.equal(snap.seats['vm-shared'].queue_depth, 1)
  assert.equal(snap.seats['vm-shared'].schedule_rank, 1)
  assert.equal(snap.seats['vm-shared'].schedule_rank_reason, 'eligible')
})
