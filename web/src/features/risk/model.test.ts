import type { RiskAuditPolicy } from '@/types/panel-routing'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { describe, expect, it } from 'vitest'
import {
  PASS_REASONS,
  evidenceOf,
  jevKeyStatusTone,
  riskSearch,
  stageViaFilter,
} from './model'
import { endpointOptions, modelOptions, poolOptions } from './policy-options'
import {
  DEFAULT_BAN_STEPS,
  UPSTREAM_400_CATEGORY_LABELS,
  formatBanReasonLabel,
  formatBanStepLabel,
  formatUpstream400ActionLabel,
  upstream400CategoryLabel,
  validateBanSteps,
} from './upstream-400'

describe('risk audit navigation', () => {
  it.each(['distill', 'hard-regex', 'refusal'])(
    'opens the matching preflight rule from a legacy %s link',
    (rule) => {
      expect(riskSearch({ view: rule })).toEqual({ view: 'preflight', rule })
    }
  )

  it('keeps explicit JEV, copy, and preflight deep links', () => {
    expect(riskSearch({ view: 'jev', rule: 'refusal' })).toEqual({
      view: 'jev',
    })
    expect(riskSearch({ view: 'copy', rule: 'refusal' })).toEqual({
      view: 'copy',
    })
    expect(riskSearch({ view: 'preflight', rule: 'refusal' })).toEqual({
      view: 'preflight',
      rule: 'refusal',
    })
  })

  it('defaults to status for previous overview links and unrecognized pages', () => {
    for (const view of [undefined, 'all', 'pass', 'status', 'invalid']) {
      expect(riskSearch({ view, rule: 'refusal' })).toEqual({ view: 'status' })
    }
    expect(riskSearch({ view: 'preflight', rule: 'invalid' })).toEqual({
      view: 'preflight',
      rule: 'distill',
    })
  })

  it('maps refusal_session labels and server-side via filters', () => {
    expect(stageViaFilter('jev')).toBe('jev')
    expect(stageViaFilter('distill')).toBe('distill-detect')
    expect(stageViaFilter('refusal')).toBe('refusal-guard')
    expect(stageViaFilter('all')).toBeUndefined()
    expect(
      evidenceOf({
        via: 'refusal-guard',
        finalState: 'refusal_session',
      } as UsageLogRow)
    ).toBe('封禁会话')
  })

  it('formats fine-grained upstream refusal and 400 ban reasons cleanly', () => {
    expect(formatBanReasonLabel('upstream:flagged_session')).toContain(
      'Flag Session'
    )
    expect(formatBanReasonLabel('upstream:api_error_refusal')).toContain(
      'API Error Refusal'
    )
    expect(formatBanReasonLabel('upstream:unable_to_respond')).toContain(
      'Unable to Respond'
    )
    expect(formatBanReasonLabel('upstream_400:third_party_client')).toContain(
      '第三方客户端计费拒绝'
    )
    expect(formatBanReasonLabel('gemini_upstream_unsupported')).toContain(
      '上游不支持'
    )
    expect(
      formatBanReasonLabel(
        'gemini_upstream_unsupported:acp_builtin_tool_denied'
      )
    ).toContain('上游不支持 · 上游拒绝内置工具调用')
    expect(
      formatBanReasonLabel('gemini_upstream_unsupported:model_unavailable')
    ).toContain('上游不支持 · 上游模型不可用或无权限')
    expect(
      formatBanReasonLabel('gemini_upstream_unsupported:context_too_long')
    ).toContain('上游不支持 · 上下文或 Token 超限')
    expect(formatBanReasonLabel('upstream:reasoning_extraction')).toContain(
      'Reasoning Extraction'
    )
    expect(upstream400CategoryLabel('upstream_overloaded')).toBe(
      '上游过载或瞬时容量抖动'
    )
    expect(
      formatUpstream400ActionLabel('session_10m', { session_block_minutes: 1 })
    ).toBe('已封锁会话 1 分钟')
    expect(formatUpstream400ActionLabel('session_10m')).toBe(
      '已封锁会话 10 分钟'
    )
  })

  it('covers classifier, trusted, and jev-downgrade pass reasons and unified key status tones', () => {
    expect(PASS_REASONS).toHaveProperty('classifier')
    expect(PASS_REASONS).toHaveProperty('trusted')
    expect(PASS_REASONS).toHaveProperty('jev-downgrade')

    expect(jevKeyStatusTone('cooling', { seconds_left: 15 })).toMatchObject({
      key: 'warn',
      cls: 'warn',
      text: expect.stringContaining('15'),
    })
    expect(jevKeyStatusTone('normal').key).toBe('ok')
    expect(jevKeyStatusTone('nonexistent').key).toBe('caution')
  })
})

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

  it('supports 4-tier ban ladder presets, labels, validation, and hard_rules_enabled policy type', () => {
    expect(DEFAULT_BAN_STEPS).toEqual([10, 30, 1440, 0])
    expect(formatBanStepLabel(10)).toBe('10 分钟')
    expect(formatBanStepLabel(30)).toBe('30 分钟')
    expect(formatBanStepLabel(1440)).toBe('1 天（1440 分钟）')
    expect(formatBanStepLabel(0)).toBe('永久封禁')

    expect(validateBanSteps([10, 30, 1440, 0])).toBe(true)
    expect(validateBanSteps([10, 30, 60])).toBe(true)
    expect(validateBanSteps([0])).toBe(true)
    expect(validateBanSteps([])).toBe(false)
    expect(validateBanSteps([30, 10, 0])).toBe(false)
    expect(validateBanSteps([10, 0, 1440])).toBe(false)
    expect(validateBanSteps([10.5, 30, 0])).toBe(false)
    expect(validateBanSteps([10, 525_601, 0])).toBe(false)

    expect(UPSTREAM_400_CATEGORY_LABELS).toHaveProperty('context_too_long')
    expect(UPSTREAM_400_CATEGORY_LABELS).toHaveProperty('upstream_overloaded')
    expect(UPSTREAM_400_CATEGORY_LABELS).toHaveProperty(
      'encrypted_content_invalid'
    )
    expect(UPSTREAM_400_CATEGORY_LABELS).toHaveProperty(
      'advisor_result_invalid'
    )

    const compatPolicy: RiskAuditPolicy = {
      ban_steps: [...DEFAULT_BAN_STEPS],
      blocked_tools: [],
      block_system_prompt_rewrite: true,
      upstream_policy_phrases: [],
      downgrade_pool: 'pool_jev_safe',
      downgrade_endpoint: '',
      downgrade_model: '',
      route_margin: 0.15,
      model_margin: 0.05,
      hard_rules_enabled: false,
      hard_rules: {
        max_rpm: 120,
        max_concurrency: 16,
        duplicate_window_sec: 60,
        duplicate_max_repeats: 5,
      },
    }
    expect(compatPolicy.hard_rules_enabled).toBe(false)
  })
})
