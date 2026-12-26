import type { Vm } from '@/types/panel-vm'
import { describe, expect, it } from 'vitest'
import { slotKernel } from './dataplane-contract'
import { usageLevel } from './vm-brief-model'
import {
  applyTreeMove,
  buildTree,
  groupKey,
  parseTreePrefs,
  poolMembershipStats,
  treeIds,
  visibleTreeGroup,
} from './vm-tree-model'

const slot = (id: string, over: Partial<Vm> = {}): Vm => ({
  id,
  platform: 'anthropic',
  has_token: true,
  availability_state: 'available',
  ...over,
})
const off = { availability_state: 'unavailable' } as const
const VMS: Vm[] = [
  slot('a1', { node_id: 'n2', node_name: '节点 2' }),
  slot('a2'),
  slot('a3'),
  slot('a4', off),
  slot('c1', { platform: 'openai', node_id: 'n10', node_name: '节点 10' }),
]
const PREFS = parseTreePrefs(null)

describe('方格树', () => {
  it('按机器分支，本机在前，其余按名称里的数字排；状态是第二层', () => {
    const tree = buildTree(VMS, PREFS, false)
    expect(tree.map((branch) => [branch.label, branch.hint])).toEqual([
      ['本机', null],
      ['节点 2', 'n2'],
      ['节点 10', 'n10'],
    ])
    expect(
      tree[0].groups.map((group) => [group.state, group.vms.map((vm) => vm.id)])
    ).toEqual([
      ['normal', ['a2', 'a3']],
      ['unavailable', ['a4']],
    ])
    // 需关注置顶和列表一致。
    expect(treeIds(buildTree(VMS, PREFS, true)).slice(0, 3)).toEqual([
      'a4',
      'a2',
      'a3',
    ])
  })

  it('池数据缺失时不误报未分组，首轮加载后恢复偏好，非管理员不展示池', () => {
    expect(visibleTreeGroup('pool', true, false)).toBe('platform')
    expect(visibleTreeGroup('pool', true, true)).toBe('pool')
    expect(visibleTreeGroup('pool', false, false)).toBe('platform')
    expect(visibleTreeGroup('node', true, false)).toBe('node')
  })

  it('按厂牌分支时顺序固定', () => {
    const tree = buildTree(
      [VMS[4], VMS[0]],
      { ...PREFS, groupBy: 'platform' },
      false
    )
    expect(tree.map((branch) => branch.label)).toEqual(['Anthropic', 'OpenAI'])
  })

  it('按池展开后仍按状态分组，多池账号每池显示一次，导航与排序不重复', () => {
    const a = {
      id: 'a',
      name: '池 2',
      provider_scope: 'mixed',
      system_prompt_mode: 'official',
      pool_role: 'standard',
      enabled: true,
    } as const
    const b = { ...a, id: 'b', name: '池 10', enabled: false }
    const prefs = parseTreePrefs('{"theme":"tree","groupBy":"pool"}')
    expect(prefs.groupBy).toBe('pool')
    const slots = [
      slot('free'),
      slot('both', { pools: [b, a, a] }),
      slot('down', { ...off, pools: [a] }),
      slot('other', { pools: [b] }),
    ]
    const tree = buildTree(slots, prefs, true)
    expect(tree.map(({ label, vms }) => [label, vms.length])).toEqual([
      ['池 2', 2],
      ['池 10', 2],
      ['未分组', 1],
    ])
    expect(tree[0].groups.map((g) => g.state)).toEqual([
      'unavailable',
      'normal',
    ])
    expect(tree[1].hint).toBe('已停用')
    expect(treeIds(tree)).toEqual(['down', 'both', 'other', 'free'])
    expect(treeIds(tree, ['pool:a'])).toEqual(['both', 'other', 'free'])
    expect(treeIds(tree, ['pool:a/normal', 'pool:b/normal'])).toEqual([
      'down',
      'free',
    ])
    expect(
      applyTreeMove(tree, prefs, {
        kind: 'tile',
        from: 'other',
        to: 'both',
        side: 'before',
      }).order
    ).toEqual(['down', 'other', 'both', 'free'])
    expect(buildTree([slots[2]], prefs, false).map((b) => b.key)).toEqual([
      'pool:a',
    ])
  })

  it('成员按账号与池的关系计数，跨三个池只算一个跨池账号，未分组只计入独立账号', () => {
    const pool = (id: string) =>
      ({
        id,
        name: `池 ${id}`,
        provider_scope: 'mixed',
        system_prompt_mode: 'official',
        pool_role: 'standard',
        enabled: true,
      }) as const
    const a = pool('A'),
      b = pool('B'),
      c = pool('C')
    const tree = buildTree(
      [
        slot('shared', { pools: [a, a, b, c] }),
        slot('single', { pools: [a] }),
        slot('free'),
      ],
      { ...PREFS, groupBy: 'pool' },
      false
    )
    const stats = poolMembershipStats(tree)
    expect(stats).toMatchObject({ members: 4, unique: 3, shared: 1 })
    expect(stats.names.get('shared')).toEqual(['池 A', '池 B', '池 C'])
    // 手机全景保留未命中的方格，但不计入统计。
    expect(poolMembershipStats(tree, new Set(['shared']))).toMatchObject({
      members: 3,
      unique: 1,
      shared: 1,
    })
    expect(poolMembershipStats(tree, new Set(['free']))).toMatchObject({
      members: 0,
      unique: 1,
      shared: 0,
    })
    expect(poolMembershipStats(tree, new Set())).toMatchObject({
      members: 0,
      unique: 0,
      shared: 0,
    })
  })

  it('收起的分支和状态组不算在屏幕顺序里', () => {
    const tree = buildTree(VMS, PREFS, false)
    expect(treeIds(tree, ['node:n2'])).toEqual(['a2', 'a3', 'a4', 'c1'])
    expect(
      treeIds(tree, [groupKey(tree[0], tree[0].groups[0]), 'node:n2'])
    ).toEqual(['a4', 'c1'])
  })

  it('拖动方格后顺序存得下来，筛选着拖也不丢看不见的槽', () => {
    const all = buildTree(VMS, PREFS, false)
    const patch = applyTreeMove(all, PREFS, {
      kind: 'tile',
      from: 'a3',
      to: 'a2',
      side: 'before',
    })
    expect(patch.order).toHaveLength(VMS.length)
    const saved = parseTreePrefs(JSON.stringify({ ...PREFS, ...patch }))
    expect(saved.manual).toBe(true)
    expect(treeIds(buildTree(VMS, saved, false)).slice(0, 3)).toEqual([
      'a3',
      'a2',
      'a4',
    ])
    // 换回别的排序时，拖出来的顺序先不用，但还留着。
    expect(
      treeIds(buildTree(VMS, { ...saved, manual: false }, false)).slice(0, 2)
    ).toEqual(['a2', 'a3'])
    // 有槽暂时没加载出来时接着拖，它们存过的先后还在。
    const partial = applyTreeMove(
      buildTree(VMS.slice(0, 2), saved, false),
      saved,
      { kind: 'tile', from: 'a1', to: 'a2', side: 'before' }
    )
    expect(partial.order).toEqual(['a1', 'a2', 'a3', 'a4', 'c1'])
    // 之后新建的槽排在后面。
    expect(
      treeIds(buildTree([slot('new'), ...VMS], saved, false)).slice(0, 3)
    ).toEqual(['a3', 'a2', 'new'])
  })

  it('拖动分支只改分支顺序，另一种分法存下的顺序不受影响', () => {
    const prefs = { ...PREFS, branches: ['platform:gpt', 'platform:claude'] }
    const patch = applyTreeMove(buildTree(VMS, prefs, false), prefs, {
      kind: 'branch',
      from: 'node:n10',
      to: 'node:',
      side: 'before',
    })
    expect(patch).toEqual({
      branches: [
        'node:n10',
        'node:',
        'node:n2',
        'platform:gpt',
        'platform:claude',
      ],
    })
  })

  it('存坏了的偏好逐项退回默认', () => {
    for (const raw of [null, '', '{bad', 'null', '7']) {
      expect(parseTreePrefs(raw)).toEqual(PREFS)
    }
    expect(
      parseTreePrefs(
        JSON.stringify({
          theme: 'tree',
          groupBy: 'x',
          manual: true,
          order: 'a',
          branches: ['b', 1, 'b'],
          collapsed: {},
        })
      )
    ).toEqual({ ...PREFS, theme: 'tree', branches: ['b'] })
  })
})

describe('方格上的标签和颜色', () => {
  it('推理内核按实际解析的路线写', () => {
    const label = (over: Partial<Vm>) => slotKernel(slot('k', over)).label
    expect(
      label({ resolved_dataplane: 'crag', resolved_crag_kernel_version: 'v2' })
    ).toBe('CRAG v2')
    expect(label({ dataplane: 'crag', resolved_dataplane: 'wrap' })).toBe(
      'cli-node'
    )
    expect(label({ resolved_dataplane: 'crag' })).toBe('CRAG')
    expect(label({ platform: 'openai' })).toBe('Codex Rust')
  })

  it('额度条按已用 40% / 80% / 95% 分四档', () => {
    expect([100, 61, 60, 21, 20, 6, 5, 0].map(usageLevel)).toEqual([
      'rich',
      'rich',
      'fair',
      'fair',
      'low',
      'low',
      'out',
      'out',
    ])
  })
})
