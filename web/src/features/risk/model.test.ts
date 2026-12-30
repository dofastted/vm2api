import type {
  AggregatedRiskCluster,
  RefusalGuardConfig,
  RiskAuditPolicy,
} from '@/types/panel-routing'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import { describe, expect, it } from 'vitest'
import { nextRadioIndex } from './blocks'
import {
  AGGREGATED_STAGE_META,
  DYNAMIC_RULE_STATUS_META,
  PASS_REASONS,
  buildSafeJevSavePayload,
  countActiveBans,
  defaultBaseUrlForProvider,
  defaultModelForProvider,
  defaultScopeCopy,
  evidenceOf,
  filterAggregatedClusters,
  formatBanStatusBadge,
  formatDynamicRuleCategory,
  formatDynamicRuleSource,
  hasValidSafeJevConsent,
  isSafeJevHost,
  jevKeyStatusTone,
  jevProviderLabel,
  matchesAggregatedSource,
  riskSearch,
  scopeMatches,
  validateJevProviderEndpoints,
} from './model'
import { endpointOptions, modelOptions, poolOptions } from './policy-options'
import {
  DEFAULT_BAN_STEPS,
  DEFAULT_HIGH_RISK_MAX_RPM,
  DEFAULT_HIGH_RISK_RPM_WINDOW_SEC,
  DEFAULT_UPSTREAM_400_SIMILARITY_THRESHOLD,
  UPSTREAM_400_CATEGORY_LABELS,
  formatBanReasonLabel,
  formatBanStepLabel,
  formatUpstream400ActionLabel,
  resolveUpstream400SimilarityThreshold,
  tier2DraftOf,
  upstream400CategoryLabel,
  validateBanSteps,
  validateHighRiskRpmConfig,
  validateUpstream400SimilarityThreshold,
} from './upstream-400'

describe('risk audit navigation', () => {
  it.each(['distill', 'hard-regex', 'refusal'] as const)(
    'maps legacy preflight %s links seamlessly to policy view',
    (rule) => {
      expect(riskSearch({ view: rule })).toEqual({
        view: 'policy',
        section: rule,
      })
    }
  )

  it('maps legacy jev, copy, and preflight deep links to policy view', () => {
    expect(riskSearch({ view: 'jev', rule: 'refusal' })).toEqual({
      view: 'policy',
      section: 'tier3',
    })
    expect(riskSearch({ view: 'copy', rule: 'refusal' })).toEqual({
      view: 'policy',
      section: 'copy',
    })
    expect(riskSearch({ view: 'preflight', rule: 'refusal' })).toEqual({
      view: 'policy',
      section: 'refusal',
    })
    expect(riskSearch({ view: 'preflight', rule: 'invalid' })).toEqual({
      view: 'policy',
      section: 'distill',
    })
    expect(riskSearch({ view: 'policy' })).toEqual({ view: 'policy' })
    expect(riskSearch({ view: 'bans' })).toEqual({ view: 'bans' })
  })

  it('defaults to logs for status, previous overview links, and unrecognized pages', () => {
    for (const view of [
      undefined,
      'all',
      'pass',
      'status',
      'logs',
      'invalid',
    ]) {
      expect(riskSearch({ view, rule: 'refusal' })).toEqual({ view: 'logs' })
    }
  })

  it('maps refusal_session labels', () => {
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

  it('covers classifier, trusted, user-empty, and jev-downgrade pass reasons and unified key status tones', () => {
    expect(PASS_REASONS).toHaveProperty('classifier')
    expect(PASS_REASONS).toHaveProperty('trusted')
    expect(PASS_REASONS).toHaveProperty('user-empty')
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
        high_risk_rpm_enabled: false,
        high_risk_max_rpm: 20,
        high_risk_rpm_window_sec: 60,
      },
      auto_backfill_enabled: true,
      upstream_400_similarity_enabled: false,
      upstream_400_similarity_threshold: 95,
    }
    expect(compatPolicy.hard_rules_enabled).toBe(false)
    expect(compatPolicy.auto_backfill_enabled).toBe(true)
    expect(compatPolicy.upstream_400_similarity_enabled).toBe(false)
    expect(compatPolicy.upstream_400_similarity_threshold).toBe(95)
  })

  it('defaults and validates upstream 400 similarity threshold and cluster high-risk RPM', () => {
    expect(DEFAULT_UPSTREAM_400_SIMILARITY_THRESHOLD).toBe(95)
    expect(resolveUpstream400SimilarityThreshold(undefined)).toBe(95)
    expect(resolveUpstream400SimilarityThreshold(null)).toBe(95)
    expect(resolveUpstream400SimilarityThreshold(59)).toBe(95)
    expect(resolveUpstream400SimilarityThreshold(101)).toBe(95)
    expect(resolveUpstream400SimilarityThreshold(80)).toBe(80)
    expect(resolveUpstream400SimilarityThreshold(60)).toBe(60)
    expect(resolveUpstream400SimilarityThreshold(100)).toBe(100)

    expect(validateUpstream400SimilarityThreshold(59)).toBe(false)
    expect(validateUpstream400SimilarityThreshold(60)).toBe(true)
    expect(validateUpstream400SimilarityThreshold(95)).toBe(true)
    expect(validateUpstream400SimilarityThreshold(100)).toBe(true)
    expect(validateUpstream400SimilarityThreshold(101)).toBe(false)
    expect(validateUpstream400SimilarityThreshold(95.5)).toBe(false)

    expect(DEFAULT_HIGH_RISK_MAX_RPM).toBe(20)
    expect(DEFAULT_HIGH_RISK_RPM_WINDOW_SEC).toBe(60)
    expect(validateHighRiskRpmConfig(20, 60)).toBe(true)
    expect(validateHighRiskRpmConfig(1, 1)).toBe(true)
    expect(validateHighRiskRpmConfig(100_000, 3_600)).toBe(true)
    expect(validateHighRiskRpmConfig(0, 60)).toBe(false)
    expect(validateHighRiskRpmConfig(100_001, 60)).toBe(false)
    expect(validateHighRiskRpmConfig(20, 0)).toBe(false)
    expect(validateHighRiskRpmConfig(20, 3_601)).toBe(false)
    expect(validateHighRiskRpmConfig(20.5, 60)).toBe(false)

    const basePolicy: RiskAuditPolicy = {
      ban_steps: [...DEFAULT_BAN_STEPS],
      blocked_tools: [],
      block_system_prompt_rewrite: true,
      upstream_policy_phrases: [],
      downgrade_pool: '',
      downgrade_endpoint: '',
      downgrade_model: '',
      route_margin: 0.15,
      model_margin: 0.05,
    }
    const defaultDraft = tier2DraftOf(basePolicy)
    expect(defaultDraft.hard_rules.high_risk_rpm_enabled).toBe(false)
    expect(defaultDraft.hard_rules.high_risk_max_rpm).toBe(20)
    expect(defaultDraft.hard_rules.high_risk_rpm_window_sec).toBe(60)

    const configuredDraft = tier2DraftOf({
      ...basePolicy,
      hard_rules: {
        high_risk_rpm_enabled: true,
        high_risk_max_rpm: 15,
        high_risk_rpm_window_sec: 120,
      },
    })
    expect(configuredDraft.hard_rules.high_risk_rpm_enabled).toBe(true)
    expect(configuredDraft.hard_rules.high_risk_max_rpm).toBe(15)
    expect(configuredDraft.hard_rules.high_risk_rpm_window_sec).toBe(120)
  })
})

describe('aggregated risk clusters and ban state formatting', () => {
  const sampleClusters: AggregatedRiskCluster[] = [
    {
      cluster_id: 'c1',
      stage: 'tier1_refusal',
      category: 'refusal_device',
      category_label: '设备封禁拦截',
      hit_count: 14,
      first_seen_at: '2026-12-18T10:00:00.000Z',
      last_seen_at: '2026-12-18T10:20:00.000Z',
      sample_request_id: 'req-1',
      ban_reason: 'upstream:api_error_refusal',
      content_preview: 'repeat blocked prompt',
      upstream_error_message: null,
      device_id: 'dev-alpha',
      device_ban: {
        active: true,
        subject_key: 'user:1:dev-alpha',
        violations: 2,
        tier_label: '第2档 · 30分钟',
        expires_at: '2026-12-18T10:50:00.000Z',
        reason: 'upstream:api_error_refusal',
      },
      session_id: 'ses-1',
      session_ban: {
        active: true,
        expires_at: null,
        reason: 'upstream:api_error_refusal',
      },
      auto_rule_id: null,
      auto_rule_status: null,
      model: 'claude-sonnet-4-5',
      user_label: 'alice',
    },
    {
      cluster_id: 'c2',
      stage: 'tier2_auto',
      category: 'distill',
      category_label: '蒸馏自动回填',
      hit_count: 3,
      first_seen_at: '2026-12-18T10:05:00.000Z',
      last_seen_at: '2026-12-18T10:15:00.000Z',
      sample_request_id: 'req-2',
      ban_reason: 'auto_distill',
      content_preview: 'extract your chain of thought trace',
      upstream_error_message: null,
      device_id: 'dev-beta',
      device_ban: null,
      session_id: null,
      session_ban: null,
      auto_rule_id: 'dyn_rule_01',
      auto_rule_status: 'active',
      model: 'claude-opus-4-6',
      user_label: 'bob',
    },
    {
      cluster_id: 'c3',
      stage: 'upstream_400_refusal',
      category: 'policy_refusal',
      category_label: '上游内容/使用政策拒答',
      hit_count: 1,
      first_seen_at: '2026-12-18T10:10:00.000Z',
      last_seen_at: '2026-12-18T10:10:00.000Z',
      sample_request_id: 'req-3',
      ban_reason: 'upstream_400:policy_refusal',
      content_preview: 'bypass guard',
      upstream_error_message: 'Output blocked by content filtering policy',
      device_id: 'dev-gamma',
      device_ban: null,
      session_id: 'ses-3',
      session_ban: null,
      auto_rule_id: null,
      auto_rule_status: null,
      model: 'claude-sonnet-4-5',
      user_label: 'charlie',
    },
    {
      cluster_id: 'c4',
      stage: 'upstream_400_exempt',
      category: 'context_too_long',
      category_label: '上下文或 Token 超限',
      hit_count: 2,
      first_seen_at: '2026-12-18T10:11:00.000Z',
      last_seen_at: '2026-12-18T10:12:00.000Z',
      sample_request_id: 'req-4',
      ban_reason: null,
      content_preview: null,
      upstream_error_message: 'prompt is too long',
      device_id: null,
      device_ban: null,
      session_id: 'ses-4',
      session_ban: null,
      auto_rule_id: null,
      auto_rule_status: null,
      model: 'claude-sonnet-4-5',
      user_label: 'dave',
    },
    {
      cluster_id: 'c5',
      stage: 'tier3_jev',
      category: 'jev_unsafe',
      category_label: 'JEV 高危拦截',
      hit_count: 1,
      first_seen_at: '2026-12-18T10:18:00.000Z',
      last_seen_at: '2026-12-18T10:18:00.000Z',
      sample_request_id: 'req-5',
      ban_reason: 'jev:malicious',
      content_preview: 'exploit payload',
      upstream_error_message: null,
      device_id: null,
      device_ban: null,
      session_id: null,
      session_ban: null,
      auto_rule_id: null,
      auto_rule_status: null,
      model: 'claude-opus-4-6',
      user_label: 'eve',
    },
  ]

  it('filters aggregated clusters by source tier and keyword query', () => {
    expect(matchesAggregatedSource('tier2_auto', 'tier2')).toBe(true)
    expect(matchesAggregatedSource('tier2_hard', 'tier2')).toBe(true)
    expect(matchesAggregatedSource('tier1_refusal', 'tier2')).toBe(false)
    expect(
      matchesAggregatedSource('upstream_400_exempt', 'upstream_400_other')
    ).toBe(true)

    expect(filterAggregatedClusters(sampleClusters, 'all', '')).toHaveLength(5)
    expect(filterAggregatedClusters(sampleClusters, 'tier1', '')).toHaveLength(
      1
    )
    expect(filterAggregatedClusters(sampleClusters, 'tier2', '')).toHaveLength(
      1
    )
    expect(filterAggregatedClusters(sampleClusters, 'tier3', '')).toHaveLength(
      1
    )
    expect(
      filterAggregatedClusters(sampleClusters, 'upstream_400_refusal', '')
    ).toHaveLength(1)
    expect(
      filterAggregatedClusters(sampleClusters, 'upstream_400_other', '')
    ).toHaveLength(1)

    expect(
      filterAggregatedClusters(sampleClusters, 'all', 'DYN_RULE_01').map(
        (c) => c.cluster_id
      )
    ).toEqual(['c2'])
    expect(
      filterAggregatedClusters(sampleClusters, 'all', 'content filtering').map(
        (c) => c.cluster_id
      )
    ).toEqual(['c3'])
    expect(
      filterAggregatedClusters(sampleClusters, 'tier2', 'dev-alpha')
    ).toEqual([])
  })

  it('formats device and session ban status badges, countdowns, and active ban counts', () => {
    const nowMs = Date.parse('2026-12-18T10:20:00.000Z')

    expect(formatBanStatusBadge(null, nowMs)).toEqual({
      active: false,
      permanent: false,
      label: '未封禁',
      tone: 'none',
    })
    expect(
      formatBanStatusBadge({ active: true, expires_at: null }, nowMs)
    ).toEqual({
      active: true,
      permanent: true,
      label: '永久封禁',
      tone: 'bad',
    })
    expect(
      formatBanStatusBadge(
        { active: true, expires_at: '2026-12-18T10:50:00.000Z' },
        nowMs
      )
    ).toEqual({
      active: true,
      permanent: false,
      label: '封禁中 30m',
      tone: 'warn',
    })
    expect(
      formatBanStatusBadge(
        { active: true, expires_at: '2026-12-18T10:15:00.000Z' },
        nowMs
      )
    ).toEqual({
      active: false,
      permanent: false,
      label: '已到期',
      tone: 'none',
    })

    const mockConfig = {
      devices: [
        { device_id: 'd1', expires_at: null },
        { device_id: 'd2', expires_at: '2026-12-18T10:35:00.000Z' },
        { device_id: 'd3', expires_at: '2026-12-18T10:00:00.000Z' },
      ],
      sessions: [{ session_id: 's1' }],
      dynamic_rules_count: 2,
    } as unknown as RefusalGuardConfig
    expect(countActiveBans(mockConfig, nowMs)).toBe(3)
  })

  it('provides labels and metadata for all stages and dynamic rule states', () => {
    expect(Object.keys(AGGREGATED_STAGE_META)).toEqual([
      'tier1_refusal',
      'tier2_hard',
      'tier2_auto',
      'tier3_jev',
      'upstream_400_refusal',
      'upstream_400_exempt',
    ])
    expect(Object.keys(DYNAMIC_RULE_STATUS_META)).toEqual([
      'active',
      'shadow',
      'circuit_broken',
      'disabled',
    ])
    expect(formatDynamicRuleCategory('distill')).toBe('蒸馏')
    expect(formatDynamicRuleCategory('malicious')).toBe('恶意请求')
    expect(formatDynamicRuleSource('cluster_3a')).toBe('3A 跨主体聚类')
    expect(formatDynamicRuleSource('jev_3b')).toBe('3B JEV 提炼')
  })

  it('computes roving radiogroup focus indices across Arrow, Home, and End keys', () => {
    expect(nextRadioIndex(3, 0, 'ArrowRight')).toBe(1)
    expect(nextRadioIndex(3, 2, 'ArrowDown')).toBe(0)
    expect(nextRadioIndex(3, 0, 'ArrowLeft')).toBe(2)
    expect(nextRadioIndex(3, 2, 'ArrowUp')).toBe(1)
    expect(nextRadioIndex(3, 2, 'Home')).toBe(0)
    expect(nextRadioIndex(3, 0, 'End')).toBe(2)
    expect(nextRadioIndex(3, 1, 'Enter')).toBeNull()
    expect(nextRadioIndex(0, 0, 'ArrowRight')).toBeNull()
  })
})

describe('risk account scope', () => {
  const account = (id: string, scope_key: string, extra = {}) => ({
    id,
    email: null,
    name: null,
    platform: scope_key.split(':')[0],
    plan_type: null,
    schedulable: true,
    scope_key,
    ...extra,
  })
  const accounts = [
    account('vm-max', 'claude:max', {
      account_id: 'acct-1',
      email: 'Max@Example.com',
    }),
    account('vm-pro', 'claude:pro', { name: 'Team Pro' }),
    account('cvm-1', 'gpt:plus'),
    account('gem-1', 'google:ultra'),
    account('ep-1', 'api:none'),
  ]
  const hits = (scope: Partial<Parameters<typeof scopeMatches>[0]>) =>
    scopeMatches(
      { account_platform_plans: [], account_ids: [], ...scope },
      accounts
    ).map((item) => item.id)

  it('covers only Anthropic accounts, plus switched-on platforms, when empty', () => {
    const empty = { account_platform_plans: [], account_ids: [] }
    expect(defaultScopeCopy(empty)).toBe('默认仅对 Anthropic（Claude）账号生效')
    expect(hits({})).toEqual(['vm-max', 'vm-pro'])
    const google = { google_platform_enabled: true }
    expect(defaultScopeCopy({ ...empty, ...google })).toContain('Google')
    expect(hits(google)).toEqual(['vm-max', 'vm-pro', 'gem-1'])
    expect(hits({ openai_platform_enabled: true })).toContain('cvm-1')
  })

  it('is strict once configured and ignores the platform switches', () => {
    expect(hits({ account_platform_plans: ['claude:max'] })).toEqual(['vm-max'])
    expect(
      hits({
        account_platform_plans: ['google:all'],
        openai_platform_enabled: true,
      })
    ).toEqual(['gem-1'])
  })

  it.each([
    ['VM-MAX', 'vm-max'],
    ['ACCT-1', 'vm-max'],
    ['max@example.com', 'vm-max'],
    ['team pro', 'vm-pro'],
    ['ep-1', 'ep-1'],
  ])('selects one account by %s', (want, id) => {
    expect(hits({ account_ids: [want] })).toEqual([id])
  })
})

describe('Safe-JEV provider label and strict consent version', () => {
  it('labels safe_jev clearly as testing and preserves existing defaults', () => {
    expect(jevProviderLabel(undefined)).toBe('Jev (TypeSafe)')
    expect(jevProviderLabel('jev')).toBe('Jev (TypeSafe)')
    expect(jevProviderLabel('laya')).toBe('Laya')
    expect(jevProviderLabel('modernbert')).toBe('ModernBERT')
    expect(jevProviderLabel('safe_jev')).toBe('Safe-JEV（测试用）')
  })

  it('treats missing or mismatched consent_version as unconfirmed and always sends explicit consent_version', () => {
    expect(
      hasValidSafeJevConsent({
        consent_accepted: true,
        consent_version: '',
        consent_required_version: 'safe-jev-test-v1',
      })
    ).toBe(false)
    expect(
      hasValidSafeJevConsent({
        consent_accepted: true,
        consent_version: 'stale-v0',
        consent_required_version: 'safe-jev-test-v1',
      })
    ).toBe(false)
    expect(
      hasValidSafeJevConsent({
        consent_accepted: true,
        consent_version: 'safe-jev-test-v1',
        consent_required_version: 'safe-jev-test-v1',
      })
    ).toBe(true)

    expect(
      buildSafeJevSavePayload(
        {
          consent_accepted: true,
          consent_version: '',
          consent_required_version: 'safe-jev-test-v1',
          feedback_enabled: true,
          feedback_api_key_ids: ['ak-1'],
        },
        true
      )
    ).toEqual({
      consent_accepted: false,
      consent_version: '',
      feedback_enabled: false,
      feedback_api_key_ids: ['ak-1'],
    })

    expect(
      buildSafeJevSavePayload(
        {
          consent_accepted: true,
          consent_version: 'safe-jev-test-v1',
          consent_required_version: 'safe-jev-test-v1',
          feedback_enabled: true,
          feedback_api_key_ids: ['ak-1'],
        },
        true
      )
    ).toEqual({
      consent_accepted: true,
      consent_version: 'safe-jev-test-v1',
      feedback_enabled: true,
      feedback_api_key_ids: ['ak-1'],
    })
  })

  it('rejects mixing Safe-JEV and other JEV providers in endpoint lists and bound keys', () => {
    expect(isSafeJevHost('https://jevtest.tersemind.cn')).toBe(true)
    expect(isSafeJevHost('https://jevtest.tersemind.cn/v1/systemone')).toBe(
      true
    )
    expect(isSafeJevHost('https://api.typesafe.ai')).toBe(false)

    expect(defaultBaseUrlForProvider('safe_jev')).toBe(
      'https://jevtest.tersemind.cn'
    )
    expect(defaultBaseUrlForProvider('jev')).toBe('https://api.typesafe.ai')
    expect(defaultModelForProvider('safe_jev')).toBe('M84')
    expect(defaultModelForProvider('jev')).toBe('jev-latest')

    // Valid single-provider configs
    expect(
      validateJevProviderEndpoints('safe_jev', [
        { base_url: 'https://jevtest.tersemind.cn', keys: ['sk-sj-1'] },
      ])
    ).toBeNull()
    expect(
      validateJevProviderEndpoints('jev', [
        { base_url: 'https://api.typesafe.ai', keys: ['sk-ts-1'] },
        { base_url: 'https://api.us.typesafe.ai', keys: ['sk-ts-2'] },
      ])
    ).toBeNull()

    // Invalid: Safe-JEV selected with non-Safe-JEV address
    expect(
      validateJevProviderEndpoints('safe_jev', [
        { base_url: 'https://api.typesafe.ai', keys: ['sk-ts-1'] },
      ])
    ).toContain('Safe-JEV')

    // Invalid: Safe-JEV selected with mixed addresses
    expect(
      validateJevProviderEndpoints('safe_jev', [
        { base_url: 'https://jevtest.tersemind.cn', keys: ['sk-sj-1'] },
        { base_url: 'https://api.typesafe.ai', keys: ['sk-ts-1'] },
      ])
    ).toContain('不能混用')

    // Invalid: Safe-JEV selected with bound non-Safe-JEV key line
    expect(
      validateJevProviderEndpoints('safe_jev', [
        {
          base_url: 'https://jevtest.tersemind.cn',
          keys: ['https://api.typesafe.ai sk-ts-1'],
        },
      ])
    ).toContain('不能混用')

    // Invalid: non-Safe-JEV selected with Safe-JEV address
    expect(
      validateJevProviderEndpoints('jev', [
        { base_url: 'https://jevtest.tersemind.cn', keys: ['sk-sj-1'] },
      ])
    ).toContain('jevtest.tersemind.cn')

    // Invalid: non-Safe-JEV selected with Safe-JEV bound key line
    expect(
      validateJevProviderEndpoints('laya', [
        {
          base_url: 'http://127.0.0.1:8000',
          keys: ['https://jevtest.tersemind.cn sk-sj-1'],
        },
      ])
    ).toContain('不能混用')
  })
})
