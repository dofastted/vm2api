import { describe, expect, it } from 'vitest'
import { endpointOptions, modelOptions, poolOptions } from './policy-options'

describe('risk audit target options', () => {
  it('lists legacy vm pools by name and prevents choosing paused or empty pools', () => {
    expect(
      poolOptions([
        { id: 'pool_a', name: '普通组', enabled: true, vm_ids: ['vm-1'] },
        { id: 'pool_b', name: '降级组', enabled: true, vm_ids: ['vm-2'] },
        { id: 'pool_c', name: '暂停组', enabled: false, vm_ids: ['vm-3'] },
        { id: 'pool_d', name: '空组', enabled: true, vm_ids: [] },
      ])
    ).toEqual([
      { value: 'pool_a', label: '普通组', detail: '1 个槽位', disabled: false },
      { value: 'pool_b', label: '降级组', detail: '1 个槽位', disabled: false },
      { value: 'pool_c', label: '暂停组', detail: '已停用', disabled: true },
      { value: 'pool_d', label: '空组', detail: '0 个槽位', disabled: true },
    ])
  })

  it('maps and prioritizes scheduler pools with downgrade role, member counts, and unavailable states', () => {
    const result = poolOptions([
      {
        id: 'pool_disabled_down',
        name: '停用降级池',
        enabled: false,
        pool_role: 'downgrade',
        members: [{ enabled: true }],
      },
      {
        id: 'pool_standard_1',
        name: '标准池',
        enabled: true,
        pool_role: 'standard',
        members: [{ enabled: true }, { enabled: false }],
      },
      {
        id: 'pool_empty_1',
        name: '空分组池',
        enabled: true,
        pool_role: 'standard',
        members: [],
      },
      {
        id: 'pool_all_off',
        name: '全停成员池',
        enabled: true,
        pool_role: 'downgrade',
        members: [{ enabled: false }],
      },
      {
        id: 'pool_down_custom',
        name: '专用降级池',
        enabled: true,
        pool_role: 'downgrade',
        members: [{ enabled: true }, { enabled: true }],
        vm_ids: [],
      },
      {
        id: 'pool_summary_only',
        name: '摘要池',
        enabled: true,
        pool_role: 'overflow',
        total_members: 3,
      },
    ])

    expect(result).toEqual([
      {
        value: 'pool_down_custom',
        label: '专用降级池',
        detail: 'JEV 降级 · 2 个成员',
        disabled: false,
      },
      {
        value: 'pool_standard_1',
        label: '标准池',
        detail: '1/2 个可用成员',
        disabled: false,
      },
      {
        value: 'pool_summary_only',
        label: '摘要池',
        detail: '3 个成员',
        disabled: false,
      },
      {
        value: 'pool_disabled_down',
        label: '停用降级池',
        detail: 'JEV 降级 · 已停用',
        disabled: true,
      },
      {
        value: 'pool_empty_1',
        label: '空分组池',
        detail: '无成员',
        disabled: true,
      },
      {
        value: 'pool_all_off',
        label: '全停成员池',
        detail: 'JEV 降级 · 无可用成员',
        disabled: true,
      },
    ])
  })

  it('labels channels by protocol and excludes disabled channels from model targets', () => {
    const endpoints = [
      {
        id: 'ep-one',
        name: '备用',
        prefix: 'backup',
        kind: 'openai' as const,
        models: [
          { name: 'upstream-small', alias: 'small' },
          { name: 'upstream-shared', alias: 'GPT-SHARED' },
          { name: 'upstream-image', alias: 'image', image: true },
        ],
      },
      {
        id: 'ep-two',
        disabled: true,
        models: [{ name: 'test', alias: 'disabled-channel' }],
      },
    ]
    expect(endpointOptions(endpoints)).toMatchObject([
      { value: 'ep-one', label: '备用', detail: 'OpenAI' },
      { value: 'ep-two', disabled: true },
    ])
    const catalog = [
      { id: 'gpt-shared', display_name: 'Shared' },
      { id: 'disabled-model', enabled: false },
      { id: 'gpt-image-1', family: 'gpt-image' },
    ]
    const choices = modelOptions(catalog, endpoints)
    expect(choices.map(({ value }) => value)).toEqual([
      'gpt-shared',
      'small',
      'backup/small',
      'backup/GPT-SHARED',
    ])
    expect(choices[0].label).toBe('Shared')
  })
})
