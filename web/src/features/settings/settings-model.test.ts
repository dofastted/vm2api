import { afterEach, describe, expect, it, vi } from 'vitest'
import * as apiModule from '@/lib/api'
import { applySummary } from './capacity-apply'
import { DEFAULT_SETTINGS_TAB, movedSettingsTab } from './navigation'
import { NOTIFY_GROUPS } from './notify-details'
import {
  SCOPES,
  VENDOR_IDS,
  capacityView,
  findRow,
  leafRows,
  type NumRow,
  type ScopeId,
  type VendorId,
} from './registry'
import {
  isPureWildcard,
  newSanitizerRule,
  previewSanitizer,
  redactionRuleProblem,
  sanitizerRuleProblem,
  toRedactionRule,
  toRuleItem,
  type SanitizerRule,
} from './sanitizer-rules'
import {
  buildRequests,
  capacityTable,
  closedParent,
  crossFieldProblem,
  currentPreset,
  displayValue,
  parseNumber,
  planWarmHint,
  pruneDraft,
  saveOutcome,
  serverValue,
  withChange,
  withPreset,
  withoutSaved,
  type Draft,
  type Obj,
  type RoutingReceipt,
  type ServerDocs,
} from './settings-model'
import { findSettingsPage, settingsTab } from './settings-shell'
import {
  MAX_THINKING_SIGNATURES,
  formatSignaturePreview,
  isValidThinkingSignature,
  mergeThinkingSignatures,
  parseThinkingSignatureJson,
  parseThinkingSignatureTextBlock,
} from './thinking-signature-parser'

const pathsOf = (scope: ScopeId) =>
  new Set(
    SCOPES.find((item) => item.id === scope)!.pages.flatMap((page) =>
      leafRows(page).map((row) => row.path)
    )
  )
const words = (text: string) => text.trim().split(/\s+/)

/* docs/vendor-routing.md 里能改的字段，按厂牌列出。 */
const SCHEDULER = words(`strategy reset_priority queue_max queue_timeout_ms
  queue_keepalive_delay_ms stream_keepalive_ms cancel_drain_timeout_ms
  max_primary_sessions credential_health max_account_switches
  max_accounts_per_request max_total_attempts total_retry_deadline_ms
  max_same_account_retries same_account_retry_delay_ms
  same_account_retry_max_hop_ms first_byte_timeout_ms stream_idle_timeout_ms`)
const SESSION = words(`enabled machine_enabled session_ttl_seconds
  machine_ttl_seconds session_queue_max session_busy_wait_ms
  session_overflow_policy session_queue_timeout_ms sticky_escape_enabled
  sticky_escape_ttft_ms sticky_escape_error_rate sticky_escape_cooldown_ms
  session_affinity_first keep_pin_on_model_gate gate_derived_sessions`)
const REDACTION = words(`enabled secrets personal wordsAnyCase words allow rules
  kinds.ssn kinds.passport kinds.iban kinds.birthday kinds.mac kinds.serial
  kinds.home kinds.userhost kinds.ip kinds.bucket`)
const PROBE = words(`enabled models interval_sec cache_ttl_sec realtime_probe
  run_on_start all_models intercept_unofficial cache_models cache_model
  cache_default.enabled cache_default.prefer_live_snapshot cache_default.text
  cache_default.pong_text cache_default.usage.input_tokens
  cache_default.usage.output_tokens cache_default.model_fallback
  match.max_tokens match.max_prompt_chars match.prompts
  match.instructional_probes match.require_no_system match.require_no_tools
  match.require_single_user match.skip_official
  match.allow_missing_max_tokens match.sub2api_account_test match.ua_regex`)
const ONLY: Record<VendorId, Record<string, string[]>> = {
  anthropic: {
    scheduler: words(`signature_repair keep_session_home home_slot_busy_retry_ms
      home_slot_busy_max_wait_ms eager_tool_streaming delivery_mode
      fable_requires_max fable_7d_gate`),
    session: words(
      'outbound_session reject_foreign_session foreign_session_retention_days'
    ),
    probe: words('probe_all_slots fail_closed intercept_warmup'),
  },
  openai: {
    scheduler: words(`max_subagents_per_session account_max_concurrency
      keep_session_home home_slot_busy_retry_ms home_slot_busy_max_wait_ms
      websocket_enabled`),
    session: words('outbound_session skip_session_gate'),
    probe: words('probe_all_slots fail_closed'),
  },
  google: {
    scheduler: words(`max_subagents_per_session attach_native_side_requests
      intercept_side_requests side_request_block_list acp_spec`),
    session: [],
    probe: words('intercept_warmup'),
  },
}
const OWN_PATHS: Record<VendorId, string[]> = {
  anthropic: words(`tiers.pro.limit_5h tiers.max.limit_7d tiers.default.max_rpm
    quota.gate_overshoot quota.exhaustion_guard quota.weekly_split.enabled
    quota.daily_session_gate.tier_limits.pro
    quota.daily_session_gate.hourly_tier_limits.max_5x
    inference.prewarm_enabled inference.mode_b_builder_profile
    inference.mode_b_max_builders inference.session_idle_ttl_seconds
    anthropic.brand_sanitizer.enabled anthropic.brand_sanitizer.custom_rules
    anthropic.third_party_system_prompt_scrub
    anthropic.max_context_tokens
    anthropic.thinking_signature_pool.enabled
    anthropic.thinking_signature_pool.signatures
    anthropic.thinking_signature_pool.account_ids
    compatibility.preserve_thinking_signatures
    compatibility.preserve_thinking_signatures_on_switch
    compatibility.preserve_pruned_tool_results
    compatibility.tool_result_prune_cache_mib compatibility.home_path_unify
    compatibility.min_max_tokens
    compatibility.min_max_tokens.value`),
  openai: words(`codex.quota.limit_5h codex.quota.limit_7d codex.quota.max_rpm
    codex.quota.max_sessions codex.quota.daily_session_limit
    codex.quota.daily_image_limit codex.quota.new_session_ratio codex.upstream_transport
    codex.session_isolation_by_key codex.convert.completions_to_codex
    codex.convert.chat_to_codex
    codex.media.video codex.media.live codex.media.sound codex.workspace_privacy.enabled
    codex.media_prices.video_view codex.media_prices.live_call
    codex.media_prices.sound_generate codex.media_prices.sound_extend`),
  google: words(`gemini.shm gemini.pool.accounts_per_daemon
    gemini.pool.timeout_ms gemini.pool.usage_probe_account_ids
    gemini.waf_sanitizer.enabled gemini.waf_sanitizer.text_data_url_mode
    compatibility.craggemini_preserve_thought_signatures
    compatibility.craggemini_persona_preset`),
}

describe('settings registry', () => {
  it.each(VENDOR_IDS)('lists every contract field of %s', (v) => {
    const paths = pathsOf(v)
    const only = ONLY[v]
    const wanted = [
      ...[...SCHEDULER, ...only.scheduler]
        .filter((key) => v !== 'openai' || key !== 'reset_priority')
        .map((key) => `vendors.${v}.scheduler.${key}`),
      ...[...SESSION, ...only.session].map(
        (key) => `vendors.${v}.session.${key}`
      ),
      ...REDACTION.map((key) => `vendors.${v}.redaction.${key}`),
      ...[...PROBE, ...only.probe].map((key) => `health_probe.${v}.${key}`),
      ...OWN_PATHS[v],
    ]
    expect(wanted.filter((path) => !paths.has(path))).toEqual([])
    // 反过来：厂牌自己的字段里没有契约以外的东西。
    const extra = [...paths].filter(
      (path) => /^(vendors|health_probe)\./.test(path) && !wanted.includes(path)
    )
    expect(extra).toEqual([])
  })

  it('never puts one vendor under another and hides what a vendor cannot do', () => {
    for (const v of VENDOR_IDS) {
      const others = VENDOR_IDS.filter((id) => id !== v)
      for (const path of pathsOf(v)) {
        for (const other of others) {
          expect(path).not.toMatch(
            new RegExp(`^(vendors|health_probe)\\.${other}\\.`)
          )
        }
      }
    }
    expect(pathsOf('google')).not.toContain('health_probe.google.fail_closed')
    // 同一个字段只能在一处修改。
    const all = SCOPES.flatMap((scope) => [...pathsOf(scope.id)])
    expect(new Set(all).size).toBe(all.length)
  })

  it('keeps the same three pages first, in the same order, for every vendor', () => {
    for (const scope of SCOPES.filter((item) => item.id !== 'system')) {
      expect(scope.pages.slice(0, 3).map((page) => page.label)).toEqual([
        '调度',
        '会话',
        '脱敏',
      ])
      // 套餐容量的格子由接口决定，找不到所在页时回到第一页。
      expect(
        scope.pages[0].basic.some((group) =>
          group.rows.some((row) => row.path === 'capacity_defaults')
        )
      ).toBe(true)
    }
  })

  it('drops the retired first-turn hold and keeps wording free of field names', () => {
    const rows = SCOPES.flatMap((scope) => scope.pages.flatMap(leafRows))
    const texts = [
      ...rows,
      ...NOTIFY_GROUPS.flatMap((group) => group.rows),
    ].flatMap((row) => [row.label, row.hint ?? ''])
    for (const text of texts) {
      expect(text).not.toMatch(/占位|保留位置|[a-z]+_[a-z]+/)
    }
    expect(rows.some((row) => row.path.includes('idle_first_window'))).toBe(
      false
    )
  })

  it('sends old tabs to their new place and falls back on unknown ones', () => {
    for (const [tab, next] of [
      ['pool', 'anthropic-scheduler'],
      ['sticky', 'anthropic-session'],
      ['openai', 'openai-scheduler'],
      ['gemini', 'google-host'],
      ['redaction', 'anthropic-redaction'],
    ]) {
      expect(movedSettingsTab(tab)).toBe(next)
      const { scope, page } = findSettingsPage(next)
      expect(settingsTab(scope.id, page.id)).toBe(next)
    }
    expect(movedSettingsTab('constructor')).toBeUndefined()
    const home = findSettingsPage('no-such-tab')
    expect(settingsTab(home.scope.id, home.page.id)).toBe(DEFAULT_SETTINGS_TAB)
  })
})

/* ---------- 数据规则 ---------- */

const plan = (max_concurrency: number, extra: Obj = {}) => ({
  max_concurrency,
  max_sessions: max_concurrency,
  ...extra,
})
const scheduler = () => ({
  strategy: 'balanced',
  queue_timeout_ms: 30000,
  max_account_switches: 3,
})

function routing(extra: Obj = {}): Obj {
  return {
    vendors: Object.fromEntries(
      VENDOR_IDS.map((v) => [
        v,
        {
          scheduler: scheduler(),
          session: { enabled: true, session_ttl_seconds: 86400 },
          redaction: {
            enabled: true,
            secrets: true,
            personal: true,
            kinds: {},
            words: [],
            rules: [],
          },
        },
      ])
    ),
    capacity_defaults: {
      anthropic_pro: plan(2),
      openai_plus: plan(3),
      gemini_pro: plan(4),
    },
    capacity_presets: {
      openai: {
        current: 'standard',
        standard: { openai_plus: plan(3) },
        high_concurrency: { openai_plus: plan(6) },
      },
    },
    ...extra,
  }
}
const docsOf = (extra?: Obj): ServerDocs => ({ routing: routing(extra) })

const edit = (
  docs: ServerDocs,
  scope: ScopeId,
  changes: Record<string, unknown>
): Draft =>
  Object.entries(changes).reduce<Draft>(
    (draft, [path, value]) => withChange(draft, docs, scope, path, value),
    {}
  )

describe('settings requests', () => {
  it('sends only the edited fields of one vendor', () => {
    const docs = docsOf()
    const draft: Draft = {
      ...edit(docs, 'anthropic', {
        'vendors.anthropic.scheduler.strategy': 'cache_first',
      }),
      ...edit(docs, 'openai', {
        'vendors.openai.scheduler.strategy': 'fill',
        'vendors.openai.scheduler.queue_timeout_ms': 45000,
      }),
    }
    expect(buildRequests(docs, draft, 'openai')).toEqual({
      routing: {
        vendors: {
          openai: { scheduler: { strategy: 'fill', queue_timeout_ms: 45000 } },
        },
      },
      capacity: null,
      own: {},
    })
    expect(buildRequests(docs, draft, 'google')).toEqual({
      routing: null,
      capacity: null,
      own: {},
    })
  })

  it('forgets a change that goes back to the saved value', () => {
    const docs = docsOf()
    const path = 'vendors.openai.scheduler.strategy'
    const changed = withChange({}, docs, 'openai', path, 'fill')
    expect(changed.openai).toEqual({ [path]: 'fill' })
    expect(
      withChange(changed, docs, 'openai', path, 'balanced').openai
    ).toEqual({})
    // 别处已经改成同样的值，也不再算改动。
    const fresh = docsOf()
    ;(
      fresh.routing as { vendors: { openai: { scheduler: Obj } } }
    ).vendors.openai.scheduler.strategy = 'fill'
    expect(pruneDraft(changed, fresh).openai).toEqual({})
    // 保存途中又改过的留下。
    expect(withoutSaved(changed, 'openai', { [path]: 'balanced' })).toEqual(
      changed
    )
  })

  it('keeps protocol names with dots in one piece', () => {
    const docs = docsOf({
      codex: {
        protocols: { 'openai.responses': { enabled: true, mode: 'native' } },
      },
      gemini: {
        protocols: {
          'google.gemini.session': { enabled: false, mode: 'reject' },
          'openai.chat': { enabled: false, mode: 'reject' },
        },
      },
    })
    // 这一块后端整个替换，其他键要一起交回。
    expect(
      buildRequests(
        docs,
        edit(docs, 'openai', { 'codex.protocols.openai.responses': false }),
        'openai'
      ).routing
    ).toEqual({
      codex: {
        protocols: { 'openai.responses': { enabled: false, mode: 'native' } },
      },
    })
    // 打开被设成拒绝的入口，要同时换回能用的模式。
    expect(
      buildRequests(
        docs,
        edit(docs, 'google', {
          'gemini.protocols.google.gemini.session': true,
          'gemini.protocols.openai.chat': true,
        }),
        'google'
      ).routing
    ).toEqual({
      gemini: {
        protocols: {
          'google.gemini.session': { enabled: true, mode: 'native' },
          'openai.chat': { enabled: true, mode: 'convert' },
        },
      },
    })
  })

  it('submits whole values where the backend replaces them', () => {
    const docs = docsOf({
      quota: { weekly_split: { enabled: false, fable_share: 0.3 } },
    })
    const { routing: body } = buildRequests(
      docs,
      edit(docs, 'anthropic', {
        'quota.weekly_split.enabled': true,
        'vendors.anthropic.redaction.kinds.ip': true,
      }),
      'anthropic'
    )
    expect(body).toEqual({
      quota: { weekly_split: { enabled: true, fable_share: 0.3 } },
      vendors: {
        anthropic: {
          redaction: {
            kinds: {
              ssn: true,
              passport: true,
              iban: true,
              birthday: true,
              mac: true,
              serial: true,
              home: false,
              userhost: false,
              ip: true,
              bucket: false,
            },
          },
        },
      },
    })
  })

  it('reads and saves the output floor as one switch', () => {
    const path = 'compatibility.min_max_tokens'
    const at = (min_max_tokens: Obj) =>
      docsOf({ compatibility: { min_max_tokens } })
    const off = at({ enabled: true, mode: 'preserve', value: 128 })
    expect(serverValue(off, 'anthropic', path)).toBe(false)
    const on = at({ enabled: true, mode: 'floor', value: 128 })
    expect(serverValue(on, 'anthropic', path)).toBe(true)
    // 两种修改顺序都要得到同一个请求。
    const changes = { [path]: true, [`${path}.value`]: 256 }
    for (const entries of [
      Object.entries(changes),
      Object.entries(changes).reverse(),
    ]) {
      expect(
        buildRequests(
          off,
          edit(off, 'anthropic', Object.fromEntries(entries)),
          'anthropic'
        ).routing
      ).toEqual({
        compatibility: {
          min_max_tokens: { enabled: true, mode: 'floor', value: 256 },
        },
      })
    }
    expect(
      buildRequests(on, edit(on, 'anthropic', { [path]: false }), 'anthropic')
        .routing
    ).toEqual({ compatibility: { min_max_tokens: { enabled: false } } })
  })

  it('routes settings with their own endpoint away from routing', () => {
    const docs: ServerDocs = {
      ...docsOf(),
      backup: { enabled: true, retention: 7 },
      forward: { custom_headers: { 'X-A': '1' }, system_prompt_text: 'a\nb' },
    }
    expect(
      buildRequests(
        docs,
        edit(docs, 'system', { '@backup.retention': 9 }),
        'system'
      )
    ).toEqual({
      routing: null,
      capacity: null,
      own: { backup: { retention: 9 } },
    })
    expect(serverValue(docs, 'google', '@forward.custom_headers')).toEqual([
      'X-A: 1',
    ])
    expect(
      buildRequests(
        docs,
        edit(docs, 'google', {
          '@forward.custom_headers': ['X-A: 1', 'X-B: http://x:1'],
          '@forward.system_prompt_text': ['c'],
        }),
        'google'
      ).own
    ).toEqual({
      forward: {
        custom_headers: { 'X-A': '1', 'X-B': 'http://x:1' },
        system_prompt_text: 'c',
      },
    })
  })

  it('removes a saved secret with its clear flag instead of an empty value', () => {
    const docs = docsOf({
      notify: { feishu: { enabled: true, secret_set: true } },
      oauth: {
        captcha_solver: { base_url: 'https://s.example', client_key_set: true },
      },
    })
    expect(
      buildRequests(
        docs,
        edit(docs, 'system', { 'notify.feishu.secret': null }),
        'system'
      ).routing
    ).toEqual({ notify: { feishu: { clear_secret: true } } })
    expect(
      buildRequests(
        docs,
        edit(docs, 'anthropic', { 'oauth.captcha_solver.base_url': '' }),
        'anthropic'
      ).routing
    ).toEqual({
      oauth: { captcha_solver: { base_url: '', clear_client_key: true } },
    })
  })
})

it.each([0, 10, 128])(
  'saves per-account warm target %i without replacing sibling limits',
  (target) => {
    const docs = docsOf({
      codex: { ws_limits: { warm_target: 30, proxy_connections: 8 } },
      capacity_defaults: { openai_plus: plan(3, { ws_warm_target: 2 }) },
    })
    const draft = edit(docs, 'openai', {
      'capacity_defaults.openai_plus.ws_warm_target': target,
    })
    expect(buildRequests(docs, draft, 'openai')).toEqual({
      routing: null,
      capacity: {
        capacity_action: 'save',
        capacity_vendor: 'openai',
        capacity_defaults: { openai_plus: plan(3, { ws_warm_target: target }) },
        expected_defaults: { openai_plus: plan(3, { ws_warm_target: 2 }) },
      },
      own: {},
    })
  }
)

it('requires a separate kernel acknowledgement for OpenAI warm settings', () => {
  const submitted = { 'codex.quota.max_sessions': 5 }
  const saved = { applied: true, codex: { quota: { max_sessions: 5 } } }
  for (const status of [
    'unsupported',
    'not_running',
    'failed',
    'applied',
  ] as const) {
    const result = saveOutcome('openai', [
      { submitted, receipt: { ...saved, ws_warm_reload: { status } } },
    ])
    expect(result.kind).toBe('partial')
    expect(result.notes.length).toBe(1)
  }
  expect(saveOutcome('openai', [{ submitted, receipt: saved }]).kind).toBe(
    'partial'
  )
  const effective = {
    warm_target: 0,
    sticky_ttl_ms: 3600000,
    warm_account_limit: 0,
  }
  expect(
    saveOutcome('openai', [
      {
        submitted,
        receipt: { ...saved, ws_warm_reload: { status: 'applied', effective } },
      },
    ]).kind
  ).toBe('applied')
})

it('does not report a mixed routing and account update as fully applied', () => {
  const capacity_stats = {
    updated: 1,
    skipped: 0,
    failed: 0,
    ws_warm_status: 'failed' as const,
  }
  const outcome = saveOutcome('openai', [
    { submitted: {}, receipt: { applied: true } },
    { submitted: {}, receipt: { applied: true, capacity_stats } },
  ])
  expect(outcome.kind).toBe('partial')
  expect(applySummary('openai', capacity_stats).ok).toBe(false)
})

describe('plan capacity', () => {
  it('previews a real cap without replacing the plan target or using a legacy pool', () => {
    const path = 'capacity_defaults.openai_pro.ws_warm_target'
    const values: Obj = {
      [path]: 10,
      'codex.ws_limits.warm_target': 1,
      'codex.quota.max_sessions': 0,
    }
    const read = (key: string) => values[key]
    expect(planWarmHint(path, read)).toBeUndefined()
    values['codex.quota.max_sessions'] = 5
    expect(planWarmHint(path, read)).toBe('上限 5 · 账号会话')
    values['vendors.openai.scheduler.websocket_enabled'] = false
    expect(planWarmHint(path, read)).toBe('上限 0 · 只用 HTTP')
    expect(read(path)).toBe(10)
  })
  it('saves one vendor in its own request, with unknown rows and fields untouched', () => {
    const docs = docsOf()
    const table = docs.routing!.capacity_defaults as Obj
    table.openai_future = plan(9, { brand_new: 1 })
    const draft = edit(docs, 'openai', {
      'capacity_defaults.openai_plus.max_concurrency': 5,
      'vendors.openai.scheduler.strategy': 'fill',
    })
    expect(buildRequests(docs, draft, 'openai')).toEqual({
      routing: { vendors: { openai: { scheduler: { strategy: 'fill' } } } },
      capacity: {
        capacity_action: 'save',
        capacity_vendor: 'openai',
        capacity_defaults: {
          openai_plus: { max_concurrency: 5, max_sessions: 3 },
          openai_future: plan(9, { brand_new: 1 }),
        },
        expected_defaults: {
          openai_plus: plan(3),
          openai_future: plan(9, { brand_new: 1 }),
        },
      },
      own: {},
    })
    // 不认识的行不画出来。
    expect(
      capacityView(capacityTable(docs, 'openai')).body.map((row) => row.label)
    ).toEqual(['Plus / Business'])
  })

  it('draws the overflow column and new plans only when the API returns them', () => {
    const before = capacityView({ anthropic_pro: plan(2) })
    expect(before.head).toEqual(['并发', '会话位'])
    expect(before.overflow).toBe(false)

    const docs = docsOf({
      capacity_defaults: {
        anthropic_pro: plan(2, {
          max_subagents_per_session: 2,
          sticky_overflow: 1,
        }),
        anthropic_team_premium: plan(2, {
          max_subagents_per_session: 2,
          sticky_overflow: 3,
        }),
      },
    })
    const after = capacityView(capacityTable(docs, 'anthropic'))
    expect(after.head).toEqual([
      '并发',
      '会话位',
      '每会话子代理',
      '老会话可超出',
    ])
    expect(after.body.map((row) => row.label)).toEqual(['Pro', 'Team Premium'])
    expect(after.overflow).toBe(true)

    // 0 是合法值，保存时每个字段都要带上。
    const path = 'capacity_defaults.anthropic_team_premium.sticky_overflow'
    const cell = findRow('anthropic', path) as NumRow
    expect(parseNumber('0', cell, 1)).toEqual({ ok: true, value: 0 })
    expect(parseNumber('21', cell, 1).ok).toBe(false)
    const { capacity } = buildRequests(
      docs,
      edit(docs, 'anthropic', { [path]: 0 }),
      'anthropic'
    )
    expect(capacity?.capacity_defaults).toEqual({
      anthropic_pro: plan(2, {
        max_subagents_per_session: 2,
        sticky_overflow: 1,
      }),
      anthropic_team_premium: plan(2, {
        max_subagents_per_session: 2,
        sticky_overflow: 0,
      }),
    })
  })

  it('switches presets for one vendor and calls a hand-edited table custom', () => {
    const docs = docsOf()
    expect(currentPreset(docs, {}, 'openai')).toBe('standard')
    const high = withPreset({}, docs, 'openai', 'high_concurrency')
    expect(Object.keys(high)).toEqual(['openai'])
    expect(currentPreset(docs, high, 'openai')).toBe('high_concurrency')
    const custom = withChange(
      high,
      docs,
      'openai',
      'capacity_defaults.openai_plus.max_concurrency',
      7
    )
    expect(currentPreset(docs, custom, 'openai')).toBe('custom')
    // 选「标准」就是恢复默认，和已保存的一样时没有改动。
    expect(withPreset(custom, docs, 'openai', 'standard').openai).toEqual({})
    // 接口没有给默认值时不猜。
    expect(currentPreset(docs, {}, 'google')).toBe('custom')
  })

  it('leaves the overflow column alone when switching presets', () => {
    const row = (n: number, sticky_overflow: number) => ({
      openai_plus: plan(n, { sticky_overflow }),
    })
    const docs = docsOf({
      capacity_defaults: row(3, 0),
      capacity_presets: {
        openai: { standard: row(3, 1), high_concurrency: row(6, 1) },
      },
    })
    const overflow = 'capacity_defaults.openai_plus.sticky_overflow'
    // 已保存的 0 不算自定义，切换后也还是 0。
    expect(currentPreset(docs, {}, 'openai')).toBe('standard')
    const high = withPreset({}, docs, 'openai', 'high_concurrency')
    expect(currentPreset(docs, high, 'openai')).toBe('high_concurrency')
    expect(
      buildRequests(docs, high, 'openai').capacity?.capacity_defaults
    ).toEqual(row(6, 0))
    // 还没保存的改动也留着。
    const edited = edit(docs, 'openai', { [overflow]: 4 })
    expect(withPreset(edited, docs, 'openai', 'standard')).toEqual(edited)
  })

  it('reports what applying to accounts really did', () => {
    expect(
      applySummary('openai', { updated: 3, skipped: 1, failed: 0 }).ok
    ).toBe(false)
    expect(
      applySummary('openai', {
        updated: 3,
        skipped: 1,
        failed: 0,
        ws_warm_status: 'applied',
      })
    ).toEqual({
      ok: true,
      text: '已同步 3 个 OpenAI 账号，1 个单独改过的保留自己的上限。',
    })
    expect(
      applySummary('google', {
        updated: 2,
        skipped: 0,
        failed: 1,
        gemini_synced: false,
      })
    ).toEqual({
      ok: false,
      text: '已同步 2 个 Google 账号，1 个没有同步，本地宿主没有同步。',
    })
  })
})

describe('settings input', () => {
  const num = (scope: ScopeId, path: string) => findRow(scope, path) as NumRow
  const parse = (scope: ScopeId, path: string, text: string) => {
    const row = num(scope, path)
    return parseNumber(text, row, row.scale)
  }

  it('converts units and rejects values the backend would refuse', () => {
    const wait = 'vendors.openai.scheduler.queue_timeout_ms'
    expect(parse('openai', wait, '45')).toEqual({ ok: true, value: 45000 })
    expect(parse('openai', wait, '')).toMatchObject({ ok: false })
    expect(parse('openai', wait, '601')).toMatchObject({ ok: false })
    expect(parse('anthropic', 'tiers.pro.limit_5h', '29').ok).toBe(false)
    expect(parse('anthropic', 'tiers.pro.limit_5h', '57')).toEqual({
      ok: true,
      value: 0.57,
    })
    const start = 'codex.quota.new_session_ratio'
    expect(parse('openai', start, '0')).toEqual({ ok: true, value: 0 })
    expect(parse('openai', start, '29').ok).toBe(false)
    expect(parse('openai', start, '30')).toEqual({ ok: true, value: 0.3 })
    // 留空有意义的字段存 null。
    expect(
      parse('openai', 'vendors.openai.scheduler.account_max_concurrency', '')
    ).toEqual({ ok: true, value: null })
    // 会话类上限只有 OpenAI 放到 256。
    for (const [scope, path, max] of [
      ['openai', 'vendors.openai.scheduler.max_primary_sessions', 256],
      ['openai', 'vendors.openai.scheduler.max_subagents_per_session', 256],
      ['openai', 'capacity_defaults.openai_pro.sticky_overflow', 256],
      ['anthropic', 'vendors.anthropic.scheduler.max_primary_sessions', 20],
      ['google', 'vendors.google.scheduler.max_primary_sessions', 20],
      ['google', 'vendors.google.scheduler.max_subagents_per_session', 20],
      ['google', 'capacity_defaults.gemini_pro.sticky_overflow', 20],
    ] as const) {
      expect(parse(scope, path, String(max))).toEqual({ ok: true, value: max })
      expect(parse(scope, path, String(max + 1)).ok).toBe(false)
    }
  })

  it('saves evidence retention inside the ranges cleanup accepts', () => {
    const cases = [
      ['evidence.refusal_retain_days', '天', 1, 365],
      ['evidence.snapshot_retain_days', '天', 1, 30],
      ['evidence.max_total_mb', 'MiB', 64, 1048576],
    ] as const
    for (const [path, unit, min, max] of cases) {
      expect(num('system', path).unit).toBe(unit)
      expect(parse('system', path, String(min)).ok).toBe(true)
      expect(parse('system', path, String(max)).ok).toBe(true)
      expect(parse('system', path, String(min - 1)).ok).toBe(false)
      expect(parse('system', path, String(max + 1)).ok).toBe(false)
      expect(parse('system', path, '').ok).toBe(false)
    }
    const docs = docsOf({
      evidence: {
        refusal_retain_days: 30,
        snapshot_retain_days: 7,
        max_total_mb: 10240,
      },
    })
    const draft = edit(docs, 'system', { 'evidence.max_total_mb': 2048 })
    expect(buildRequests(docs, draft, 'system').routing).toEqual({
      evidence: { max_total_mb: 2048 },
    })
  })

  it('compares linked settings with the current value of the other one', () => {
    const docs = docsOf({
      quota: {
        exhaustion_guard: true,
        exhaustion_guard_new_session: 0.85,
        exhaustion_guard_stop: 0.95,
      },
    })
    const problem = (changes: Record<string, unknown>) =>
      crossFieldProblem(docs, edit(docs, 'anthropic', changes), 'anthropic')
    expect(problem({ 'quota.exhaustion_guard_new_session': 0.9 })).toBeNull()
    expect(problem({ 'quota.exhaustion_guard_new_session': 0.96 })?.path).toBe(
      'quota.exhaustion_guard_stop'
    )
    expect(problem({ 'quota.exhaustion_guard_stop': 0.8 })?.message).toBe(
      '不能低于「到此不接新会话」。'
    )
    expect(
      problem({
        'vendors.anthropic.redaction.secrets': false,
        'vendors.anthropic.redaction.personal': false,
      })?.message
    ).toBe('至少选一类要替换的内容。')

    const logDocs = docsOf({
      logging: {
        retain_days: 7,
        debug_retain_days: 3,
        attempts_retain_days: 3,
        archive_enabled: true,
        archive_retain_days: 30,
        archive_rows_per_scope: 100,
        archive_scope: 'user',
      },
    })
    const logProblem = (changes: Record<string, unknown>) =>
      crossFieldProblem(logDocs, edit(logDocs, 'system', changes), 'system')
    expect(logProblem({ 'logging.attempts_retain_days': 8 })?.path).toBe(
      'logging.attempts_retain_days'
    )
    expect(logProblem({ 'logging.archive_retain_days': 7 })).toBeNull()
    expect(
      logProblem({
        'logging.retain_days': 14,
        'logging.archive_retain_days': 10,
      })?.path
    ).toBe('logging.archive_retain_days')
  })

  it('locks a setting whose parent is off and says when nothing was read', () => {
    const docs = docsOf({ codex: { enabled: false } })
    const row = findRow('openai', 'codex.convert.completions_to_codex')!
    expect(closedParent(docs, {}, 'openai', row)?.label).toBe(
      '开放 OpenAI 模型'
    )
    // 上级没有读到时不能当成关着。
    expect(closedParent(docsOf(), {}, 'openai', row)).toBeNull()
    expect(serverValue(docsOf(), 'openai', 'codex.enabled')).toBeUndefined()
    expect(displayValue(row, undefined)).toBe('没有读到')
  })

  it('defaults and saves Anthropic thinking signature controls independently', () => {
    const inbound = 'compatibility.preserve_thinking_signatures'
    const onSwitch = 'compatibility.preserve_thinking_signatures_on_switch'
    const repair = findRow(
      'anthropic',
      'vendors.anthropic.scheduler.signature_repair'
    )!
    const inboundRow = findRow('anthropic', inbound)!
    const switchRow = findRow('anthropic', onSwitch)!

    // routing 未加载时不猜默认值。
    const unloaded: ServerDocs = { routing: undefined }
    expect(serverValue(unloaded, 'anthropic', inbound)).toBeUndefined()
    expect(serverValue(unloaded, 'anthropic', onSwitch)).toBeUndefined()
    expect(closedParent(unloaded, {}, 'anthropic', repair)).toBeNull()

    // routing.json 缺省时对齐后端默认值：入站剥离(false)、切槽剥离(false)。
    const lockHint =
      '先将「入站请求思考签名」或「切换槽位思考签名」设为不剥离，或打开「随机替换思考签名」。'
    const omitted = docsOf({ compatibility: {} })
    expect(serverValue(omitted, 'anthropic', inbound)).toBe(false)
    expect(serverValue(omitted, 'anthropic', onSwitch)).toBe(false)
    expect(displayValue(inboundRow, false)).toBe('剥离')
    expect(displayValue(switchRow, false)).toBe('剥离')
    expect(closedParent(omitted, {}, 'anthropic', repair)?.hint).toBe(lockHint)
    // 改回缺省值不算改动；改到另一侧只提交该字段的布尔值。
    expect(
      withChange({}, omitted, 'anthropic', inbound, false).anthropic
    ).toEqual({})
    expect(
      buildRequests(
        omitted,
        edit(omitted, 'anthropic', { [inbound]: true }),
        'anthropic'
      ).routing
    ).toEqual({ compatibility: { preserve_thinking_signatures: true } })
    expect(
      buildRequests(
        omitted,
        edit(omitted, 'anthropic', { [onSwitch]: true }),
        'anthropic'
      ).routing
    ).toEqual({
      compatibility: { preserve_thinking_signatures_on_switch: true },
    })

    // 四种显式组合：仅两项都剥离且随机替换关闭时禁用签名报错自动修复；任一开启即解锁。
    const matrix: readonly [boolean, boolean, boolean][] = [
      [true, false, false],
      [false, true, false],
      [true, true, false],
      [false, false, true],
    ]
    for (const [preserveInbound, preserveOnSwitch, shouldLock] of matrix) {
      const docs = docsOf({
        compatibility: {
          preserve_thinking_signatures: preserveInbound,
          preserve_thinking_signatures_on_switch: preserveOnSwitch,
        },
      })
      expect(serverValue(docs, 'anthropic', inbound)).toBe(preserveInbound)
      expect(serverValue(docs, 'anthropic', onSwitch)).toBe(preserveOnSwitch)
      const locked = closedParent(docs, {}, 'anthropic', repair)
      if (shouldLock) {
        expect(locked?.hint).toBe(lockHint)
      } else {
        expect(locked).toBeNull()
      }
    }

    // 草稿态即时联动：两项都剥离时，把切槽改为不剥离或打开随机替换思考签名均可立即解锁。
    const bothStripped = docsOf({
      compatibility: {
        preserve_thinking_signatures: false,
        preserve_thinking_signatures_on_switch: false,
      },
    })
    expect(
      closedParent(
        bothStripped,
        edit(bothStripped, 'anthropic', { [onSwitch]: true }),
        'anthropic',
        repair
      )
    ).toBeNull()
    expect(
      closedParent(
        bothStripped,
        edit(bothStripped, 'anthropic', {
          'anthropic.thinking_signature_pool.enabled': true,
        }),
        'anthropic',
        repair
      )
    ).toBeNull()
    expect(
      closedParent(
        omitted,
        edit(omitted, 'anthropic', { [inbound]: false }),
        'anthropic',
        repair
      )?.hint
    ).toBe(lockHint)

    // Google 思考签名开关不受影响。
    expect(
      serverValue(
        omitted,
        'google',
        'compatibility.craggemini_preserve_thought_signatures'
      )
    ).toBeUndefined()
  })
})

describe('save outcome', () => {
  const path = 'vendors.google.scheduler.strategy'
  const submitted = { [path]: 'fill' }
  const receipt = (extra: Obj, strategy = 'fill'): RoutingReceipt => {
    const doc = routing()
    ;(doc.vendors as { google: { scheduler: Obj } }).google.scheduler.strategy =
      strategy
    return { ...doc, routing_version: 7, ...extra }
  }

  it('says applied only when the gateway confirms it', () => {
    expect(
      saveOutcome('google', [
        { submitted, receipt: receipt({ applied: true, gemini_sync: null }) },
      ])
    ).toEqual({ kind: 'applied', version: 7, notes: [] })
    // 回执里没有 applied，不能当成生效。
    expect(
      saveOutcome('google', [{ submitted, receipt: receipt({}) }]).kind
    ).toBe('stale')
  })

  it('reports saved-but-not-live with the value still in use', () => {
    expect(
      saveOutcome('google', [
        { submitted, receipt: receipt({ applied: false }, 'balanced') },
      ])
    ).toEqual({
      kind: 'stale',
      mismatches: [{ path, live: 'balanced' }],
      notes: [],
    })
  })

  it('reports Google hosts that did not pick up the change', () => {
    expect(
      saveOutcome('google', [
        {
          submitted,
          receipt: receipt({
            applied: false,
            gemini_sync: { ok: false, shards_updated: 1, shards_total: 2 },
          }),
        },
      ])
    ).toEqual({ kind: 'partial', updated: 1, total: 2, notes: [] })
  })

  it('names the real value when the backend changed what was sent', () => {
    const outcome = saveOutcome('google', [
      { submitted, receipt: receipt({ applied: true }, 'balanced') },
    ])
    expect(outcome).toMatchObject({
      kind: 'applied',
      notes: ['「分配策略」实际是 平衡。'],
    })
  })

  it('only claims saved for endpoints that return no live state', () => {
    expect(saveOutcome('system', [], ['1 个出口没有同步。'])).toEqual({
      kind: 'saved',
      notes: ['1 个出口没有同步。'],
    })
  })
})

describe('text rules', () => {
  afterEach(() => vi.restoreAllMocks())
  const rule = (extra: Partial<SanitizerRule>): SanitizerRule => ({
    ...newSanitizerRule('brand-rules', []),
    pattern: 'Powered by *',
    ...extra,
  })

  it('rejects sanitizer rules the backend would refuse', () => {
    expect(sanitizerRuleProblem(rule({}))).toBeNull()
    expect(sanitizerRuleProblem(rule({ pattern: ' ' }))).toBe(
      '填上要匹配的内容'
    )
    expect(sanitizerRuleProblem(rule({ pattern: '**' }))).toBe('不能只写 *')
    expect(isPureWildcard('\\*')).toBe(false)
    expect(sanitizerRuleProblem(rule({ pattern: 'a'.repeat(8193) }))).toBe(
      '匹配内容最多 8192 个字'
    )
    expect(sanitizerRuleProblem(rule({ replacement: 'a'.repeat(16385) }))).toBe(
      '替换内容最多 16384 个字'
    )
    expect(sanitizerRuleProblem(rule({ label: 'a'.repeat(129) }))).toBe(
      '备注最多 128 个字'
    )
    // 编号不能和已有的重复。
    expect(newSanitizerRule('waf-rules', [rule({ id: 'waf-rule-2' })]).id).toBe(
      'waf-rule-3'
    )
  })

  it('checks redaction rules by bytes and keeps prefix and regex apart', () => {
    const item = toRuleItem({ kind: '工号', prefix: 'EMP-', regex: '' })
    expect(item).toEqual({ name: '工号', mode: 'prefix', text: 'EMP-' })
    expect(
      toRedactionRule({ ...item, mode: 'regex', text: ' E\\d+ ' })
    ).toEqual({ kind: '工号', prefix: '', regex: 'E\\d+' })
    expect(redactionRuleProblem({ ...item, text: 'ab' })).toBe(
      '前缀要 3 到 64 字节'
    )
    // 一个汉字占三个字节。
    expect(redactionRuleProblem({ ...item, text: '工' })).toBeNull()
    expect(
      redactionRuleProblem({ name: '', mode: 'regex', text: '工'.repeat(101) })
    ).toBe('正则最多 300 字节')
  })

  it('previews with the unsaved rules and hides the field-name difference', async () => {
    const text = { prompt: 'p', user_message: 'u', tool_description: 't' }
    const config = { enabled: true, custom_rules: [rule({})] }
    const brand = { system: 'p', user_message: 'u', tool_description: 't' }
    const spy = vi
      .spyOn(apiModule, 'api')
      .mockResolvedValueOnce({ before: brand, after: brand, changed: false })
      .mockResolvedValueOnce({ before: text, after: text, changed: true })
    expect(await previewSanitizer('brand-rules', text, config)).toEqual({
      before: text,
      after: text,
      changed: false,
    })
    await previewSanitizer('waf-rules', text, config)
    const sent = spy.mock.calls.map(([url, init]) => [
      url,
      JSON.parse(String(init?.body)),
    ])
    expect(sent).toEqual([
      [
        '/api/panel/anthropic/brand-sanitizer/preview',
        { channel: 'managed_third_party', ...brand, config },
      ],
      [
        '/api/panel/gemini/waf-sanitizer/preview',
        { channel: 'craggemini', ...text, config },
      ],
    ])
  })
})

describe('Anthropic thinking signature pool parser and settings model', () => {
  it('parses JSON files in common formats and skips invalid entries', () => {
    expect(
      parseThinkingSignatureJson(
        JSON.stringify([
          '  EpMCCos_A1  ',
          'EvUCCos_B2',
          'EpMCCos_A1',
          'bad sig',
        ])
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_A1', 'EvUCCos_B2'],
      ignored: 1,
    })

    expect(
      parseThinkingSignatureJson(
        JSON.stringify({
          anthropic: {
            thinking_signature_pool: {
              enabled: true,
              signatures: ['Sig_Nested_1', 'Sig_Nested_2'],
            },
          },
        })
      )
    ).toEqual({
      ok: true,
      signatures: ['Sig_Nested_1', 'Sig_Nested_2'],
      ignored: 0,
    })

    // Full Anthropic message/response JSON: picks thinking.signature, ignores text/redacted_thinking.data.
    expect(
      parseThinkingSignatureJson(
        JSON.stringify({
          model: 'claude-sonnet-4-6',
          messages: [
            { role: 'user', content: 'hi' },
            {
              role: 'assistant',
              content: [
                {
                  type: 'thinking',
                  thinking: 'secret plan',
                  signature: 'Sig_Msg_1',
                },
                { type: 'redacted_thinking', data: 'REDACTED_BLOB_NOT_SIG' },
                { type: 'text', text: 'hello' },
              ],
            },
          ],
          content: [
            {
              type: 'thinking',
              thinking: 'resp plan',
              signature: 'Sig_Resp_2',
            },
          ],
        })
      )
    ).toEqual({
      ok: true,
      signatures: ['Sig_Msg_1', 'Sig_Resp_2'],
      ignored: 0,
    })

    expect(parseThinkingSignatureJson('{bad json').ok).toBe(false)
    expect(
      parseThinkingSignatureJson(JSON.stringify({ text: 'hello' })).ok
    ).toBe(false)

    // Container wrappers (`entries`, `records`, `data` string arrays, `request`/`response`/`body`).
    expect(
      parseThinkingSignatureJson(
        JSON.stringify({
          entries: ['EpMCCos_ENT_1'],
          records: ['EpMCCos_REC_2'],
        })
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_ENT_1', 'EpMCCos_REC_2'],
      ignored: 0,
    })
    expect(
      parseThinkingSignatureJson(JSON.stringify({ data: ['EpMCCos_DATA_1'] }))
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_DATA_1'],
      ignored: 0,
    })
    expect(
      parseThinkingSignatureJson(
        JSON.stringify({
          request: {
            messages: [
              {
                role: 'assistant',
                content: [
                  {
                    type: 'thinking',
                    thinking: 'req',
                    signature: 'EpMCCos_REQ_1',
                  },
                ],
              },
            ],
          },
          response: {
            content: [
              {
                type: 'thinking',
                thinking: 'resp',
                signature: 'EpMCCos_RESP_2',
              },
            ],
          },
        })
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_REQ_1', 'EpMCCos_RESP_2'],
      ignored: 0,
    })

    // Proxy / capture export wrappers (`choices`, `thinking_blocks`, `reasoning_details`,
    // `blocks`, `list`, `output`, `result`) extract only real signatures and never prose/errors.
    expect(
      parseThinkingSignatureJson(
        JSON.stringify({
          choices: [
            {
              message: {
                content: 'SingleTokenProseShouldBeIgnored',
                thinking_blocks: [
                  {
                    type: 'thinking',
                    thinking: 'InternalPlanWithoutSpaces',
                    signature: 'EpMCCos_CHOICE_TB_1',
                  },
                ],
                reasoning_details: [
                  {
                    type: 'reasoning.text',
                    text: 'ReasoningTextWithoutSpaces',
                    signature: 'EvUCCos_CHOICE_RD_2',
                  },
                  {
                    type: 'reasoning.encrypted',
                    data: 'ENCRYPTED_DATA_NOT_SIGNATURE',
                  },
                ],
              },
            },
          ],
          blocks: [
            { type: 'thinking', thinking: 'blk', signature: 'EswECos_BLK_3' },
            { type: 'text', text: 'PlainBlockText' },
          ],
          list: ['EpMCCos_LIST_4', { signature: 'EvUCCos_LIST_OBJ_5' }],
          output: [
            {
              type: 'reasoning',
              summary: ['SummaryWord'],
              signature: 'EswECos_OUT_6',
            },
          ],
          result: {
            content: [
              {
                type: 'thinking',
                thinking: 'res',
                signature: 'EpMCCos_RES_7',
              },
            ],
          },
          error: {
            message: 'InvalidSignatureError',
            signature: 'IGNORED_INSIDE_ERROR',
          },
        })
      )
    ).toEqual({
      ok: true,
      signatures: [
        'EswECos_BLK_3',
        'EpMCCos_CHOICE_TB_1',
        'EvUCCos_CHOICE_RD_2',
        'EswECos_OUT_6',
        'EpMCCos_RES_7',
        'EpMCCos_LIST_4',
        'EvUCCos_LIST_OBJ_5',
      ],
      ignored: 0,
    })

    // Wrappers containing only prose, errors, encrypted blobs, HAR/KV headers, placeholder words,
    // or bare output/result strings MUST fail.
    for (const negative of [
      {
        choices: [
          {
            message: {
              content: 'PlainReplyToken',
              reasoning_details: [
                { type: 'reasoning.encrypted', data: 'ENCRYPTED_BLOB_ONLY' },
              ],
            },
          },
        ],
      },
      { output: ['plain_output_token'], result: 'ok_status' },
      { result: ['error_code_token'], blocks: ['plain_block_token'] },
      { list: 'single_non_array_string' },
      { error: { message: 'signature_invalid', code: 'bad_request' } },
      {
        error: { type: 'invalid_request_error', message: 'bad' },
        data: ['detail_token'],
      },
      {
        type: 'error',
        error: { message: 'boom' },
        signature: 'ERROR_WEBHOOK_SIG',
      },
      {
        entries: [{ name: 'content-type', value: 'application/json' }],
      },
      {
        data: [{ id: '1', value: 'active' }],
      },
      {
        list: ['null', 'true', 'undefined', 'none'],
      },
      {
        blocks: [
          { type: 'tool_use', name: 'Read', signature: 'NON_THINKING_SIG' },
          {
            type: 'redacted_thinking',
            data: 'opaque',
            signature: 'NON_THINKING_SIG_2',
          },
        ],
      },
    ]) {
      expect(parseThinkingSignatureJson(JSON.stringify(negative)).ok).toBe(
        false
      )
    }

    // Root capture arrays & generic list containers must NEVER scrape unrelated `.value` fields,
    // while explicit `signatures: [{ value }]` still works.
    expect(
      parseThinkingSignatureJson(
        JSON.stringify([
          {
            id: '1',
            value: 'POST',
            response: {
              content: [{ type: 'thinking', signature: 'EpMCCos_ARR_REAL_1' }],
            },
          },
        ])
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_ARR_REAL_1'],
      ignored: 0,
    })
    expect(
      parseThinkingSignatureJson(
        JSON.stringify({
          list: [
            { key: 'model', value: 'claude-sonnet-4-6' },
            { signature: 'EpMCCos_LIST_REAL_2' },
          ],
        })
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_LIST_REAL_2'],
      ignored: 0,
    })
    expect(
      parseThinkingSignatureJson(
        JSON.stringify({
          signatures: [
            { value: 'EpMCCos_EXPLICIT_VAL_1' },
            { signature: 'EvUCCos_EXPLICIT_SIG_2', value: 'IGNORED_META' },
          ],
        })
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_EXPLICIT_VAL_1', 'EvUCCos_EXPLICIT_SIG_2'],
      ignored: 0,
    })
  })

  it('recognizes single fingerprint blocks from raw text, JSON, field snippets, and SSE deltas', () => {
    expect(parseThinkingSignatureTextBlock('EpMCCosBCBAYAipA_RAW_1')).toEqual({
      ok: true,
      signatures: ['EpMCCosBCBAYAipA_RAW_1'],
      source: 'raw',
    })

    expect(
      parseThinkingSignatureTextBlock('"EpMCCosBCBAYAipA_QUOTED_2",')
    ).toEqual({
      ok: true,
      signatures: ['EpMCCosBCBAYAipA_QUOTED_2'],
      source: 'raw',
    })

    expect(
      parseThinkingSignatureTextBlock(
        '```json\n{"type":"thinking","thinking":"plan","signature":"EpMCCos_BLOCK_3"}\n```'
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_BLOCK_3'],
      source: 'json',
    })

    expect(
      parseThinkingSignatureTextBlock('"signature": "EpMCCos_FRAG_4",')
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_FRAG_4'],
      source: 'json',
    })

    // Valid JSON object copied with trailing comma must parse as JSON (not fall back to prose regex).
    expect(
      parseThinkingSignatureTextBlock(
        `${JSON.stringify({
          type: 'thinking',
          thinking: 'example signature: prose_fake',
          signature: 'EpMCCos_TRAILING_COMMA',
        })},`
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_TRAILING_COMMA'],
      source: 'json',
    })

    // Valid JSON thinking block with empty signature must NOT fall through to scrape prose words.
    expect(
      parseThinkingSignatureTextBlock(
        JSON.stringify({
          type: 'thinking',
          thinking: 'Check signature: none before proceeding',
          signature: '',
        })
      ).ok
    ).toBe(false)

    expect(
      parseThinkingSignatureTextBlock(
        'log line prefix signature=EpMCCos_LOG_5 trailing'
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_LOG_5'],
      source: 'field',
    })

    expect(
      parseThinkingSignatureTextBlock(
        'type: thinking\nsignature: EpMCCos_YAML_6'
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_YAML_6'],
      source: 'field',
    })

    // Multi-chunk Anthropic SSE `signature_delta` concatenates back into one signature.
    const sse = [
      'event: content_block_delta',
      'data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EpMCCos_PART1_"}}',
      'event: content_block_delta',
      'data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"PART2=="}}',
    ].join('\n')
    expect(parseThinkingSignatureTextBlock(sse)).toEqual({
      ok: true,
      signatures: ['EpMCCos_PART1_PART2=='],
      source: 'sse',
    })

    // Separate SSE responses/blocks reusing `index: 0` across `content_block_stop` / `message_start`
    // MUST flush separately instead of concatenating two signatures into one corrupted string.
    const multiSse = [
      'data: {"type":"message_start","message":{"id":"msg_1"}}',
      'data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EpMCCos_S1_A"}}',
      'data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"_B"}}',
      'data: {"type":"content_block_stop","index":0}',
      'data: {"type":"message_start","message":{"id":"msg_2"}}',
      'data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EvUCCos_S2_C"}}',
      'data: {"type":"content_block_stop","index":0}',
    ].join('\n')
    expect(parseThinkingSignatureTextBlock(multiSse)).toEqual({
      ok: true,
      signatures: ['EpMCCos_S1_A_B', 'EvUCCos_S2_C'],
      source: 'sse',
    })

    expect(parseThinkingSignatureTextBlock('   ').ok).toBe(false)
    expect(parseThinkingSignatureTextBlock('{invalid block').ok).toBe(false)
    expect(parseThinkingSignatureTextBlock('two words with space').ok).toBe(
      false
    )
    expect(
      parseThinkingSignatureTextBlock(
        'Error: Invalid signature: expected base64'
      ).ok
    ).toBe(false)
    expect(parseThinkingSignatureTextBlock('signature: null').ok).toBe(false)
    expect(parseThinkingSignatureTextBlock('"null"').ok).toBe(false)
    expect(parseThinkingSignatureTextBlock('undefined').ok).toBe(false)
    expect(parseThinkingSignatureTextBlock('none').ok).toBe(false)
    expect(parseThinkingSignatureTextBlock("'true'").ok).toBe(false)
    expect(
      parseThinkingSignatureTextBlock(
        '{"type":"thinking","thinking":"set signature=\'FAKE_PROSE\' first","signature":"EpMCCos_TRUNC_REAL"'
      )
    ).toEqual({
      ok: true,
      signatures: ['EpMCCos_TRUNC_REAL'],
      source: 'field',
    })
  })

  it('merges, deduplicates, caps signatures and builds partial routing PUT payloads', () => {
    expect(isValidThinkingSignature('EpMC_ok')).toBe(true)
    expect(isValidThinkingSignature('bad space')).toBe(false)
    expect(isValidThinkingSignature('bad\nline')).toBe(false)
    // U+0085 (NEL) is Unicode White_Space in Rust char::is_whitespace and must be rejected here too.
    expect(isValidThinkingSignature('EpMC\u0085sig')).toBe(false)
    expect(formatSignaturePreview('short_sig')).toBe('short_sig')
    expect(formatSignaturePreview('A'.repeat(60))).toContain('…')

    const merged = mergeThinkingSignatures(
      ['sig_1'],
      ['sig_1', 'sig_2', 'sig_3', 'sig_2']
    )
    expect(merged).toEqual({
      next: ['sig_1', 'sig_2', 'sig_3'],
      added: 2,
      duplicates: 2,
      truncated: 0,
    })

    const fullExisting = Array.from(
      { length: MAX_THINKING_SIGNATURES },
      (_, i) => `sig_${i}`
    )
    const capped = mergeThinkingSignatures(fullExisting, ['sig_overflow'])
    expect(capped.added).toBe(0)
    expect(capped.truncated).toBe(1)

    const enPath = 'anthropic.thinking_signature_pool.enabled'
    const sigsPath = 'anthropic.thinking_signature_pool.signatures'
    const acctsPath = 'anthropic.thinking_signature_pool.account_ids'
    const omitted = docsOf({ anthropic: {} })
    expect(serverValue(omitted, 'anthropic', enPath)).toBe(false)
    expect(serverValue(omitted, 'anthropic', sigsPath)).toEqual([])
    expect(serverValue(omitted, 'anthropic', acctsPath)).toEqual([])
    expect(
      buildRequests(
        omitted,
        edit(omitted, 'anthropic', {
          [enPath]: true,
          [sigsPath]: ['sig_a', 'sig_b'],
          [acctsPath]: ['cf-pro-1', 'cf-pro-2'],
        }),
        'anthropic'
      ).routing
    ).toEqual({
      anthropic: {
        thinking_signature_pool: {
          enabled: true,
          signatures: ['sig_a', 'sig_b'],
          account_ids: ['cf-pro-1', 'cf-pro-2'],
        },
      },
    })
  })

  it('extracts multi-generation signature formats, omitted thinking blocks, resumed transcripts, and interleaved SSE streams', () => {
    const v0 = 'EvUBGgyfeWS8IC1GGvx8_OPUS45_V0'
    const v16 = 'EoYICosBCBAYAipAGdGDrAKd_SONNET46_V16'
    const v15Empty = 'ErgECokBCA8YAipAw4jPTDPi_OPUS47_V15_EMPTY'
    const v2O5 = 'CAIS3QQKhwEIEBgCKkBO_OPUS5_V2'
    const v2F5 = 'CAISzQQKiAEIEBgCKkCo_FABLE5_V2'

    // 1. Resumed multi-turn conversation JSON mixing all 4 format families + omitted thinking +
    //    `redacted_thinking` (which must be ignored) + tool_use/tool_result turns.
    const resumedTranscript = JSON.stringify({
      model: 'claude-opus-4-7',
      messages: [
        { role: 'user', content: 'turn 1' },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: 'opus 4.5 thought', signature: v0 },
            { type: 'redacted_thinking', data: 'REDACTED_IGNORE_ME' },
            { type: 'text', text: 'ans 1' },
          ],
        },
        { role: 'user', content: 'turn 2' },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: '', signature: v15Empty },
            {
              type: 'tool_use',
              id: 'toolu_01Test',
              name: 'calc',
              input: { expr: '1+1' },
            },
          ],
        },
        {
          role: 'user',
          content: [
            { type: 'tool_result', tool_use_id: 'toolu_01Test', content: '2' },
          ],
        },
        {
          role: 'assistant',
          content: [
            { type: 'thinking', thinking: '', signature: v2O5 },
            { type: 'thinking', thinking: 'sonnet 4.6', signature: v16 },
            { type: 'text', text: '2' },
          ],
        },
      ],
    })
    expect(parseThinkingSignatureJson(resumedTranscript)).toEqual({
      ok: true,
      signatures: [v0, v15Empty, v2O5, v16],
      ignored: 0,
    })

    // 2. Single pasted Opus 4.7 / Opus 5 omitted-thinking JSON block (`thinking: ""`).
    expect(
      parseThinkingSignatureTextBlock(
        JSON.stringify({ type: 'thinking', thinking: '', signature: v2F5 })
      )
    ).toEqual({
      ok: true,
      signatures: [v2F5],
      source: 'json',
    })

    // 3. Interleaved tool-loop SSE stream with split `signature_delta` across indices 0 and 2.
    const interleavedSse = [
      'event: content_block_start',
      'data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}',
      'event: content_block_delta',
      `data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"${v16.slice(0, 14)}"}}`,
      'event: content_block_delta',
      `data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"${v16.slice(14)}"}}`,
      'event: content_block_stop',
      'data: {"type":"content_block_stop","index":0}',
      'event: content_block_start',
      'data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01","name":"lookup","input":{}}}',
      'event: content_block_stop',
      'data: {"type":"content_block_stop","index":1}',
      'event: content_block_start',
      'data: {"type":"content_block_start","index":2,"content_block":{"type":"thinking","thinking":"","signature":""}}',
      'event: content_block_delta',
      `data: {"type":"content_block_delta","index":2,"delta":{"type":"signature_delta","signature":"${v2F5.slice(0, 12)}"}}`,
      'event: content_block_delta',
      `data: {"type":"content_block_delta","index":2,"delta":{"type":"signature_delta","signature":"${v2F5.slice(12)}"}}`,
      'event: content_block_stop',
      'data: {"type":"content_block_stop","index":2}',
    ].join('\n')
    expect(parseThinkingSignatureTextBlock(interleavedSse)).toEqual({
      ok: true,
      signatures: [v16, v2F5],
      source: 'sse',
    })

    // 4. Probe harvester export (`--harvest-out` JSON with `meta`) imports cleanly with zero ignored entries.
    const harvestExport = JSON.stringify({
      signatures: [v0, v16, v15Empty, v2O5],
      meta: {
        harvested_at: '2026-12-25T20:00:00.000Z',
        count: 4,
        schema_filter: 'all',
        schemas: ['v0_legacy', 'v1_env_k16', 'v1_env_k15', 'v2_cais_k16'],
      },
    })
    expect(parseThinkingSignatureJson(harvestExport)).toEqual({
      ok: true,
      signatures: [v0, v16, v15Empty, v2O5],
      ignored: 0,
    })
  })

  it('defaults Anthropic brand / 3P system prompt scrub OFF and validates max_context_tokens', () => {
    const brandPath = 'anthropic.brand_sanitizer.enabled'
    const scrubPath = 'anthropic.third_party_system_prompt_scrub'
    const maxCtxPath = 'anthropic.max_context_tokens'

    // Routing not yet loaded: never guess defaults.
    const unloaded: ServerDocs = { routing: undefined }
    expect(serverValue(unloaded, 'anthropic', brandPath)).toBeUndefined()
    expect(serverValue(unloaded, 'anthropic', scrubPath)).toBeUndefined()
    expect(serverValue(unloaded, 'anthropic', maxCtxPath)).toBeUndefined()

    // Loaded routing omitting `anthropic`: strict opt-in OFF defaults + 1,000,000 context limit.
    const omitted = docsOf({ anthropic: {} })
    expect(serverValue(omitted, 'anthropic', brandPath)).toBe(false)
    expect(serverValue(omitted, 'anthropic', scrubPath)).toBe(false)
    expect(serverValue(omitted, 'anthropic', maxCtxPath)).toBe(1_000_000)

    // Standalone 3P prompt scrub toggle submits cleanly even while brand_sanitizer.enabled stays false.
    expect(
      buildRequests(
        omitted,
        edit(omitted, 'anthropic', { [scrubPath]: true }),
        'anthropic'
      ).routing
    ).toEqual({
      anthropic: { third_party_system_prompt_scrub: true },
    })

    // Copy clearly scopes 3P prompt scrub to Anthropic model + Anthropic slot.
    const scrubRow = findRow('anthropic', scrubPath)!
    expect(scrubRow.label).toContain('Claude Code')
    expect(scrubRow.hint).toContain('Anthropic 模型')
    expect(scrubRow.hint).toContain('Anthropic 托管槽位')

    // Local context limit accepts 0 (disable) and positive integers up to 100M, rejecting invalid inputs.
    const maxCtxRow = findRow('anthropic', maxCtxPath) as NumRow
    expect(parseNumber('0', maxCtxRow, maxCtxRow.scale)).toEqual({
      ok: true,
      value: 0,
    })
    expect(parseNumber('1000000', maxCtxRow, maxCtxRow.scale)).toEqual({
      ok: true,
      value: 1_000_000,
    })
    expect(parseNumber('-1', maxCtxRow, maxCtxRow.scale).ok).toBe(false)
    expect(parseNumber('100000001', maxCtxRow, maxCtxRow.scale).ok).toBe(false)
    expect(parseNumber('100.5', maxCtxRow, maxCtxRow.scale).ok).toBe(false)
    expect(
      buildRequests(
        omitted,
        edit(omitted, 'anthropic', { [maxCtxPath]: 0 }),
        'anthropic'
      ).routing
    ).toEqual({
      anthropic: { max_context_tokens: 0 },
    })
  })

  it('reads, toggles, and checks save receipts for compatibility.home_path_unify under Anthropic', () => {
    const path = 'compatibility.home_path_unify'
    const row = findRow('anthropic', path)
    expect(row?.t).toBe('switch')
    expect(findRow('openai', path)).toBeUndefined()
    expect(findRow('google', path)).toBeUndefined()

    // Routing not yet loaded or older backend omitting the field: never guess defaults.
    expect(
      serverValue({ routing: undefined }, 'anthropic', path)
    ).toBeUndefined()
    expect(
      serverValue(docsOf({ compatibility: {} }), 'anthropic', path)
    ).toBeUndefined()

    const enabled = docsOf({ compatibility: { home_path_unify: true } })
    const disabled = docsOf({ compatibility: { home_path_unify: false } })
    expect(serverValue(enabled, 'anthropic', path)).toBe(true)
    expect(serverValue(disabled, 'anthropic', path)).toBe(false)

    expect(
      buildRequests(
        enabled,
        edit(enabled, 'anthropic', { [path]: false }),
        'anthropic'
      ).routing
    ).toEqual({ compatibility: { home_path_unify: false } })
    expect(
      buildRequests(
        disabled,
        edit(disabled, 'anthropic', { [path]: true }),
        'anthropic'
      ).routing
    ).toEqual({ compatibility: { home_path_unify: true } })

    const applied = saveOutcome('anthropic', [
      {
        submitted: { [path]: false },
        receipt: {
          applied: true,
          routing_version: 9,
          compatibility: { home_path_unify: false },
        },
      },
    ])
    expect(applied).toEqual({ kind: 'applied', version: 9, notes: [] })

    const stale = saveOutcome('anthropic', [
      {
        submitted: { [path]: false },
        receipt: {
          applied: false,
          routing_version: 9,
          compatibility: { home_path_unify: true },
        },
      },
    ])
    expect(stale).toEqual({
      kind: 'stale',
      mismatches: [{ path, live: true }],
      notes: [],
    })
  })
})
