import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { SchedulerPool, SchedulerPoolMember } from '@/types/panel-pools'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { membershipRows, saveMemberships } from './vm-pool-changes'
import { VmSchedulingBlock } from './vm-scheduling'

vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))
const request = vi.mocked(api)
const vm = { id: 'vm-01', platform: 'openai' } as const
const warn = vi.fn()

function member(
  nodeType: string,
  nodeId: string,
  over: Partial<SchedulerPoolMember> = {}
): SchedulerPoolMember {
  return {
    node_type: nodeType as SchedulerPoolMember['node_type'],
    node_id: nodeId,
    enabled: true,
    member_role: 'active',
    weight_tier_override: null,
    sub_weight_override: null,
    member_order: 0,
    ...over,
  }
}

function pool(id: string, over: Partial<SchedulerPool> = {}): SchedulerPool {
  return {
    id,
    slug: id,
    name: id,
    description: '',
    enabled: true,
    exclusive_members: false,
    provider_scope: 'openai',
    main_pool: null,
    plan_tags: [],
    pool_role: 'standard',
    sort_order: 0,
    fallback_pool_id: null,
    allow_cross_prompt_fallback: false,
    intra_tier_strategy: 'inherit',
    session_queue_max: 16,
    session_queue_timeout_ms: 60000,
    queue_wait_ms: 15000,
    queue_max: 50,
    machine_sticky_enabled: true,
    machine_ttl_seconds: 604800,
    reject_foreign_session: null,
    session_sticky_enabled: true,
    session_ttl_seconds: 86400,
    session_busy_wait_ms: 0,
    session_overflow_policy: 'spill_immediately',
    unbound_idle_first_window_seconds: null,
    system_prompt_mode: 'passthrough',
    system_prompt_preset: 'official_full',
    system_prompt_text: '',
    client_system_policy: 'prepend_pool',
    jev_profile: 'inherit_global',
    allowed_models: [],
    prompt_mask_mode: 'off',
    members: [],
    ...over,
  }
}

beforeEach(() => {
  request.mockReset()
  warn.mockReset()
})

describe('分组池归属', () => {
  it('管理员在空池和已有等级时均有一个入口，租户不可编辑', () => {
    for (const role of ['admin', 'tenant']) {
      const client = new QueryClient()
      client.setQueryData(['panel', 'me'], { role })
      for (const schedule_level of [undefined, 5]) {
        const html = renderToStaticMarkup(
          <QueryClientProvider client={client}>
            <VmSchedulingBlock vm={{ ...vm, schedule_level }} />
          </QueryClientProvider>
        )
        expect(html.match(/分配分组池/g) ?? []).toHaveLength(
          role === 'admin' ? 1 : 0
        )
      }
    }
  })
  it('冷启动和后台刷新不把未操作的成员算作移出，按节点类型和池范围过滤', () => {
    const edits = new Map<string, boolean>()
    expect(membershipRows(vm, [], edits)).toEqual([])
    const all = [
      pool('p1', { members: [member('codex_vm', vm.id)] }),
      pool('p2', {
        provider_scope: 'mixed',
        members: [member('claude_vm', vm.id)],
      }),
      pool('p3', { provider_scope: 'anthropic' }),
      pool('p4', { enabled: false }),
    ]
    const state = () =>
      membershipRows(vm, all, edits).map((r) => [
        r.pool.id,
        r.checked,
        r.changed,
      ])
    expect(state()).toEqual([
      ['p1', true, false],
      ['p2', false, false],
    ])
    edits.set('p2', true)
    all.push(pool('p5', { members: [member('codex_vm', vm.id)] }))
    expect(state()).toEqual([
      ['p1', true, false],
      ['p2', true, true],
      ['p5', true, false],
    ])
  })
  it('使用新成员表，原地启用备用成员并保留权重、顺序、遮罩和他人的新增成员', async () => {
    const p = pool('p1')
    const old = member('codex_vm', vm.id, {
      enabled: false,
      member_role: 'standby',
      member_order: 7,
      weight_tier_override: 3,
      sub_weight_override: 90,
      prompt_mask_override: 'on',
    })
    const other = member('codex_vm', 'vm-02', { prompt_mask_override: null })
    const expected = [{ ...old, enabled: true }, other]
    request
      .mockResolvedValueOnce({ pool: { ...p, members: [old, other] } })
      .mockResolvedValueOnce({
        pool: { ...p, members: expected },
        warnings: [{ message: '跨池提醒' }],
      })
    await saveMemberships(vm, [{ pool: p, checked: true }], warn)
    expect(request.mock.calls[0][0]).toBe('/api/panel/pools/p1?refresh=1')
    expect(request.mock.calls[1]).toEqual([
      '/api/panel/pools/p1/members',
      { method: 'PUT', body: expect.any(String) },
    ])
    expect(JSON.parse(String(request.mock.calls[1][1]?.body))).toEqual({
      members: expected,
    })
    expect(warn).toHaveBeenCalledWith('跨池提醒')
  })
  it('只移出匹配的节点，重试跳过已生效的写入', async () => {
    const p = pool('p1', { provider_scope: 'mixed' })
    const other = member('claude_vm', vm.id, { prompt_mask_override: null })
    const after = { pool: { ...p, members: [other] } }
    request
      .mockResolvedValueOnce({
        pool: { ...p, members: [other, member('codex_vm', vm.id)] },
      })
      .mockResolvedValueOnce(after)
      .mockResolvedValueOnce(after)
    for (let i = 0; i < 2; i++)
      await saveMemberships(vm, [{ pool: p, checked: false }], warn)
    expect(request).toHaveBeenCalledTimes(3)
    expect(JSON.parse(String(request.mock.calls[1][1]?.body))).toEqual({
      members: [other],
    })
  })
  it('先加入再移出；中途失败明确报告成功数并停止后续写入', async () => {
    const p = pool('new')
    request
      .mockResolvedValueOnce({ pool: p })
      .mockResolvedValueOnce({
        pool: { ...p, members: [member('codex_vm', vm.id)] },
      })
      .mockRejectedValueOnce(new Error('读取失败'))
    await expect(
      saveMemberships(
        vm,
        [
          { pool: pool('old'), checked: false },
          { pool: p, checked: true },
          { pool: pool('last'), checked: false },
        ],
        warn
      )
    ).rejects.toThrow('已保存 1 个池；「old」：读取失败')
    expect(request).toHaveBeenCalledTimes(3)
    expect(request.mock.calls[1][0]).toBe('/api/panel/pools/new/members')
    expect(
      JSON.parse(String(request.mock.calls[1][1]?.body)).members
    ).toMatchObject([{ node_id: vm.id, node_type: 'codex_vm', enabled: true }])
  })
  it.each([
    { members: undefined },
    { total_members: 1 },
    { enabled: false },
    { provider_scope: 'anthropic' },
  ] as Partial<SchedulerPool>[])(
    '不回写不完整或已不可用的分组池 %o',
    async (overrides) => {
      request.mockResolvedValueOnce({ pool: pool('p', overrides) })
      await expect(
        saveMemberships(vm, [{ pool: pool('p'), checked: true }], warn)
      ).rejects.toThrow('请刷新')
      expect(request).toHaveBeenCalledTimes(1)
    }
  )
  it('响应仍是旧成员表时不报告成功', async () => {
    const p = pool('p')
    request.mockResolvedValue({ pool: p })
    await expect(
      saveMemberships(vm, [{ pool: p, checked: true }], warn)
    ).rejects.toThrow('未能确认')
  })
})
