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
    compatibility.preserve_thinking_signatures
    compatibility.preserve_thinking_signatures_on_switch
    compatibility.preserve_pruned_tool_results
    compatibility.tool_result_prune_cache_mib compatibility.min_max_tokens
    compatibility.min_max_tokens.value`),
  openai: words(`codex.quota.limit_5h codex.quota.limit_7d codex.quota.max_rpm
    codex.quota.max_sessions codex.quota.daily_session_limit
    codex.quota.daily_image_limit codex.quota.new_session_ratio codex.upstream_transport
    codex.session_isolation_by_key codex.convert.completions_to_codex
    codex.convert.chat_to_codex
    codex.media.video codex.media.live codex.media.sound`),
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
      ...[...SCHEDULER, ...only.scheduler].map(
        (key) => `vendors.${v}.scheduler.${key}`
      ),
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

describe('plan capacity', () => {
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
      applySummary('openai', { updated: 3, skipped: 1, failed: 0 })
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

    // routing.json 缺省时对齐后端默认值：入站不剥离(true)、切槽剥离(false)。
    const omitted = docsOf({ compatibility: {} })
    expect(serverValue(omitted, 'anthropic', inbound)).toBe(true)
    expect(serverValue(omitted, 'anthropic', onSwitch)).toBe(false)
    expect(displayValue(inboundRow, true)).toBe('不剥离')
    expect(displayValue(switchRow, false)).toBe('剥离')
    expect(closedParent(omitted, {}, 'anthropic', repair)).toBeNull()
    // 改回缺省值不算改动；改到另一侧只提交该字段的布尔值。
    expect(
      withChange({}, omitted, 'anthropic', inbound, true).anthropic
    ).toEqual({})
    expect(
      buildRequests(
        omitted,
        edit(omitted, 'anthropic', { [inbound]: false }),
        'anthropic'
      ).routing
    ).toEqual({ compatibility: { preserve_thinking_signatures: false } })
    expect(
      buildRequests(
        omitted,
        edit(omitted, 'anthropic', { [onSwitch]: true }),
        'anthropic'
      ).routing
    ).toEqual({
      compatibility: { preserve_thinking_signatures_on_switch: true },
    })

    // 四种显式组合：仅两项都剥离时禁用签名报错自动修复；任一不剥离即解锁。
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
        expect(locked?.hint).toBe(
          '先将「入站请求思考签名」或「切换槽位思考签名」设为不剥离。'
        )
      } else {
        expect(locked).toBeNull()
      }
    }

    // 草稿态即时联动：两项都剥离时，仅把切槽改为不剥离即可立即解锁。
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
        omitted,
        edit(omitted, 'anthropic', { [inbound]: false }),
        'anthropic',
        repair
      )?.hint
    ).toBe('先将「入站请求思考签名」或「切换槽位思考签名」设为不剥离。')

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
