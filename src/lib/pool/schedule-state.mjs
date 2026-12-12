/**
 * One schedule state per slot, shared by the pool picker, the panel and the logs.
 *
 *   on             调度开
 *   off            调度关: operator only (`schedule_off`)
 *   unschedulable  不可调度: a deterministic failure (`unschedulable`); only an
 *                  operator action brings it back
 *   restricted     受限: clears by itself (quota, cooldown, circuit, hold, seats)
 *
 * vm.json keeps three owned fields. `schedulable` / `schedule_disabled_reason` /
 * `schedule_manual` are derived on every write so older readers keep working.
 */

/** Deterministic failures. Text is the panel label after 「不可调度 ·」. */
const UNSCHEDULABLE_REASONS = Object.freeze({
  no_credential: '无凭证',
  account_missing: '账号不存在',
  account_disabled: '账号已禁用',
  oauth_revoked: '凭证吊销',
  oauth_invalid_grant: '凭证失效',
  oauth_no_refresh: '无刷新令牌',
  oauth_cleared: '凭证已清空',
  oauth_expired: '凭证过期',
  credential_refresh_failed: '刷新失败',
  credential_blocked: '凭证不可用',
  organization_disabled: '组织禁用',
  account_verification: '需账号验证',
  proxy_required: '未绑代理',
  proxy_desynced: '代理失配',
  runtime_start_failed: '启动失败',
  maintenance_failed: '自动维护失败',
  circuit_escalated: '熔断升级',
  legacy_unknown: '待确认',
  vm_stopped: '已关机',
  vm_dead: '进程已退出',
  vm_error: '槽位错误',
  vm_disabled: '已禁用',
  quarantined: '已隔离',
})

/** System holds: written and cleared by the system itself (受限 · slot). */
export const HOLD_MAINTENANCE = 'maintenance'
export const HOLD_PROXY = 'proxy_cooldown'
const HOLD_REASONS = Object.freeze({
  [HOLD_MAINTENANCE]: '维护中',
  [HOLD_PROXY]: '代理异常',
})

/**
 * 受限 · slot, most specific first. `match` is a prefix / exact test on the
 * reason code the pool, the error policy or evaluateAccount emits.
 */
const RESTRICTED_SLOT = [
  { match: /^quota_5h/, text: '5h 限制' },
  { match: /^quota_7d/, text: '7d 限制' },
  { match: /^quota_(\d+[mhd])/, text: (reason) => `${reason.match(/^quota_(\d+[mhd])/)[1]} 限制` },
  { match: /^(account_quota_exhausted|rate_limited|rate_limited_unknown|rpm_limited)$/, text: '限流中' },
  { match: /^[a-z]+_rate_limited$/, text: '限流中' },
  { match: /^(weekly_split_|fable_split|regular_split|fable_quota)/, text: '周额度切分' },
  {
    match: /^(auth_cooldown|authentication_failed_after_refresh|permission_denied|oauth_refresh_required)$/,
    text: '鉴权冷却',
  },
  { match: /^circuit_(open|probe)$/, text: '熔断中' },
  { match: /^(overloaded|provider_overloaded)$/, text: '过载冷却' },
  {
    match:
      /^(proxy_cooldown|proxy_transport_failure|proxy_or_edge_forbidden|egress_down|proxy_probe_failed|worker_proxy_missing)$/,
    text: '代理异常',
  },
  { match: /^node_offline$/, text: '节点离线' },
  { match: /^kernel_faulted$/, text: '内核故障' },
  { match: /^license_crag_host_over_quota$/, text: '宿主订阅满额' },
  { match: /^worker_unhealthy$/, text: '槽服务异常' },
  { match: /^maintenance$/, text: '维护中' },
  { match: /^rest_period$/, text: '休息时段' },
  { match: /^(cooldown|account_cooldown|restricted)$/, text: '冷却中' },
]

/** 受限 · new sessions only. Seated work keeps running on the slot. */
const RESTRICTED_NEW_SESSION = [
  { match: /^gate_(5h|7d)_draining$/, text: '临近闸线', soft: true },
  { match: /^seats_full$/, text: '席位满', soft: false },
  { match: /^sessions_full$/, text: '对话窗口满', soft: false },
  { match: /^daily_session_limit$/, text: '今日新会话上限', soft: false },
  // Machine memory (host-memory-pressure.mjs): tight still takes new conversations when no machine has room.
]

/**
 * Codes that never change the slot state: the gateway's own risk gates (they
 * run before a slot is picked), upstream request-level refusals, single
 * request waits, and local transport errors.
 */
const STATELESS = [
  /^(distill_blocked|policy_blocked|crag_policy_blocked|crag_opaque_429|refusal_guard|hard_regex.*|jev.*|decision_model.*)$/,
  /^(content_filter_refusal|content_policy_refusal|usage_policy_refusal|third_party_client|invalid_request|invalid_request_schema|thinking_incompatible|entitlement_required|http_\d+)$/,
  /_repairable$/,
  /^(concurrency_limit|concurrency_disabled|rpm_limit|slot_busy|quota_band_inflight|refresh_pending)$/,
  /^(model_cooldown|fable_cooldown|fable_concurrency|fable_timeout|fable_plan_denied|fable_credits_required|fable_rate_limited|fable_requires_max|model_not_allowed|platform_mismatch|codex_vm)$/,
  /^(quota_guard_request_too_large|no_eligible_accounts|pool_overload_cooldown|pool_rate_limited|rate_limited_request|vm_unschedulable|runtime_missing)$/,
  /^(wrap_connection_error|worker_transport_failure|worker_timeout|worker_process_exit|upstream_network_error|stream_interrupted|empty_response|incomplete_assistant|downstream_committed_or_incomplete|provider_timeout|client_cancelled|oauth_unconfirmed)$/,
  // Quota reset-boundary write-guard rejections (stale pre-reset samples ignored; never restrict a slot).
  /^(pre_reset_generation|pre_reset_started_at|pre_reset_probed_at|missing_reset_timing)$/,
  // Worker answers that move the request to another slot without cooling the account down
  // (continueWithoutCooldown, or worker-local circuit failover such as CRAG principal_identity_drift).
  /^(license_invalid|crag_prompt_replace_empty_unsupported|principal_identity_drift)$/,
  // Seat placement labels (why this VM was picked), not a slot condition.
  /^sticky$/,
]

/**
 * @returns {{ state: string, scope: 'slot'|'new_session'|null, soft: boolean, text: string } | null}
 *   null = unknown code (tests treat that as a missing table row).
 */
export function stateOfReason(reason) {
  const code = String(reason || '').trim()
  if (!code) return null
  if (Object.hasOwn(UNSCHEDULABLE_REASONS, code)) {
    return { state: 'unschedulable', scope: 'slot', soft: false, text: UNSCHEDULABLE_REASONS[code] }
  }
  if (Object.hasOwn(HOLD_REASONS, code)) {
    return { state: 'restricted', scope: 'slot', soft: false, text: HOLD_REASONS[code] }
  }
  for (const row of RESTRICTED_SLOT) {
    if (row.match.test(code)) {
      const text = typeof row.text === 'function' ? row.text(code) : row.text
      return { state: 'restricted', scope: 'slot', soft: false, text }
    }
  }
  for (const row of RESTRICTED_NEW_SESSION) {
    if (row.match.test(code)) return { state: 'restricted', scope: 'new_session', soft: row.soft, text: row.text }
  }
  if (STATELESS.some((pattern) => pattern.test(code))) return { state: 'on', scope: null, soft: false, text: '' }
  return null
}

export function isUnschedulableReason(reason) {
  return stateOfReason(reason)?.state === 'unschedulable'
}

/** Statuses isVmScheduleReady refuses. `paused` is a soft mark and stays out. */
const HARD_DOWN_REASON = Object.freeze({
  stopped: 'vm_stopped',
  dead: 'vm_dead',
  error: 'vm_error',
  disabled: 'vm_disabled',
})

function hardDownReason(status) {
  return HARD_DOWN_REASON[String(status || '').toLowerCase()] || null
}

/**
 * Operator actions allowed to clear 不可调度. Background refresh / probe are not.
 * `credential_present` is the one system exception: a slot parked only for
 * having no ticket reopens once a ticket is on disk (a fact, not a verdict).
 */
/** Parks that only say "no ticket on disk"; `credential_present` may lift them. */
const NO_TICKET_REASONS = new Set(['no_credential', 'oauth_cleared'])

export const CLEAR_BY = Object.freeze([
  'lifecycle',
  'operator',
  'credential_import',
  'proxy_rebind',
  'recover_ok',
  'credential_present',
  // A stale runtime_start_failed lock while the kernel probes healthy is a
  // leftover from a start attempt that timed out on a flaky node link — the
  // container never died. Health is a fact, not a verdict, same as above.
  'runtime_recovered',
])

// ---------------------------------------------------------------------------
// Record mutators (pure: callers own the file write)

function stamp(vm, now) {
  vm.schedule_updated_at = new Date(now).toISOString()
  vm.updated_at = vm.schedule_updated_at
}

/**
 * Re-derive the legacy trio from the owned fields. `paused` is only the UI
 * mark of a running slot out of the pool: it always clears once the slot is
 * schedulable again, and is set only when the caller does not preserve status.
 */
export function deriveScheduleFields(vm, { preserveStatus = true } = {}) {
  const off = vm.schedule_off === true
  const bad = vm.unschedulable?.reason || null
  const hold = vm.schedule_hold?.reason || null
  const schedulable = !off && !bad && !hold
  vm.schedulable = schedulable
  vm.schedule_manual = off
  vm.schedule_disabled_reason = bad || (off ? vm.schedule_off_reason || 'disabled' : hold || null)
  const status = String(vm.status || '').toLowerCase()
  if (schedulable && status === 'paused') vm.status = 'running'
  if (!preserveStatus && !schedulable && status === 'running') vm.status = 'paused'
  return vm
}

/**
 * A quarantined or retiring slot (docs/slot-lifecycle-design.zh.md §2) keeps its 不可调度 against every path but
 * the lifecycle judge itself and an operator credential import (which re-verifies the account).
 */
export function lifecycleLocked(vm, by = null) {
  const state = vm?.lifecycle?.state
  if (state === 'retiring') return true
  if (state !== 'quarantined') return false
  return by !== 'lifecycle' && by !== 'credential_import'
}

/** 调度关 / 调度开 by the operator. Turning on also clears 不可调度 (decision 6), except under quarantine. */
export function applyScheduleOff(vm, off, { reason = null, now = Date.now(), preserveStatus = true } = {}) {
  if (off) {
    vm.schedule_off = true
    if (reason && reason !== 'disabled') vm.schedule_off_reason = String(reason).slice(0, 64)
    else delete vm.schedule_off_reason
  } else {
    delete vm.schedule_off
    delete vm.schedule_off_reason
    if (!lifecycleLocked(vm)) {
      delete vm.unschedulable
      if (vm.auto_stop?.state === 'pending') delete vm.auto_stop
    }
  }
  stamp(vm, now)
  return deriveScheduleFields(vm, { preserveStatus })
}

export function applyUnschedulable(vm, reason, detail = null, { now = Date.now() } = {}) {
  const code = String(reason || '')
  if (!isUnschedulableReason(code)) throw new Error(`not an unschedulable reason: ${code}`)
  vm.unschedulable = { reason: code, detail: detail || null, at: new Date(now).toISOString() }
  stamp(vm, now)
  return deriveScheduleFields(vm)
}

/**
 * A fresh credential imported by an operator ends a quarantine (docs/slot-lifecycle-design.zh.md §2), whatever the import
 * path (Claude, Codex) and whether or not the slot still carries an unschedulable reason.
 */
function endQuarantineOnImport(vm, now) {
  if (vm?.lifecycle?.state !== 'quarantined') return false
  vm.lifecycle = {
    state: 'active',
    since: new Date(now).toISOString(),
    reason: 'reimported',
    evidence: vm.lifecycle.evidence || [],
  }
  return true
}

export function applyClearUnschedulable(vm, { by, now = Date.now() } = {}) {
  if (!CLEAR_BY.includes(by)) throw new Error(`clearUnschedulable not allowed by: ${by}`)
  if (by === 'credential_import' && endQuarantineOnImport(vm, now) && !vm.unschedulable) {
    stamp(vm, now)
    return deriveScheduleFields(vm)
  }
  if (!vm.unschedulable) return vm
  if (lifecycleLocked(vm, by)) return vm
  if (by === 'credential_present' && !NO_TICKET_REASONS.has(vm.unschedulable.reason)) return vm
  delete vm.unschedulable
  if (vm.auto_stop?.state === 'pending') delete vm.auto_stop
  stamp(vm, now)
  return deriveScheduleFields(vm)
}

export function applyHold(vm, reason, detail = null, { now = Date.now() } = {}) {
  if (!Object.hasOwn(HOLD_REASONS, reason)) throw new Error(`not a hold reason: ${reason}`)
  vm.schedule_hold = { reason, detail: detail || null, at: new Date(now).toISOString() }
  stamp(vm, now)
  return deriveScheduleFields(vm)
}

/** Clears only a hold whose reason (and, when given, detail tag) matches. */
export function applyClearHold(vm, reason, { tag = null, now = Date.now() } = {}) {
  const hold = vm.schedule_hold
  if (!hold || hold.reason !== reason) return vm
  if (tag != null && hold.detail?.tag !== tag) return vm
  delete vm.schedule_hold
  stamp(vm, now)
  return deriveScheduleFields(vm)
}

// ---------------------------------------------------------------------------
// Migration of records written before the four-state model

const LEGACY_HOLD = /^(kernel_update|[a-z_]*_worker_reload)$/
const LEGACY_PROXY_HOLD = /(egress_down|proxy_probe_failed|\|proxy=)/
const LEGACY_DROP = /^(quota_\d+[mhd]|account_quota_exhausted|rate_limited|quota_refresh_failed)/
const LEGACY_START_FAILED = /runtime start failed|start|boot|container|docker|kernel/i

/**
 * One-shot, idempotent. Keeps the legacy fields (rollback reads them) and only
 * adds the owned ones. Returns whether anything changed.
 */
export function migrateScheduleRecord(vm) {
  if (!vm || typeof vm !== 'object') return false
  if (vm.schedule_off === true || vm.unschedulable || vm.schedule_hold) return false
  if (vm.schedulable !== false) return false
  const reason = String(vm.schedule_disabled_reason || '').trim()
  if (vm.schedule_manual === true || reason === 'disabled' || reason === 'stopped' || !reason) {
    vm.schedule_off = true
    if (reason && reason !== 'disabled') vm.schedule_off_reason = reason.slice(0, 64)
  } else if (isUnschedulableReason(reason)) {
    vm.unschedulable = { reason, detail: vm.schedule_disabled_detail || null, at: vm.schedule_updated_at || null }
  } else if (reason === 'slot SOCKS5 proxy is required') {
    vm.unschedulable = { reason: 'proxy_required', detail: { message: reason }, at: vm.schedule_updated_at || null }
  } else if (LEGACY_HOLD.test(reason)) {
    vm.schedule_hold = { reason: HOLD_MAINTENANCE, detail: { tag: reason }, at: vm.schedule_updated_at || null }
  } else if (LEGACY_PROXY_HOLD.test(reason)) {
    const proxyId = /\|proxy=([^|\s]+)/.exec(reason)?.[1] || null
    vm.schedule_hold = {
      reason: HOLD_PROXY,
      detail: { tag: proxyId, message: reason },
      at: vm.schedule_updated_at || null,
    }
  } else if (LEGACY_DROP.test(reason)) {
    // Quota parks live on temp_unschedulable_* and are re-derived live.
  } else if (LEGACY_START_FAILED.test(reason)) {
    vm.unschedulable = {
      reason: 'runtime_start_failed',
      detail: { message: reason.slice(0, 240) },
      at: vm.schedule_updated_at || null,
    }
  } else {
    vm.unschedulable = {
      reason: 'legacy_unknown',
      detail: { raw: reason.slice(0, 240) },
      at: vm.schedule_updated_at || null,
    }
  }
  deriveScheduleFields(vm)
  return true
}

/** Owned schedule fields of a record (migrated copy), for writers that rebuild a record. */
export function pickScheduleFields(vm = {}) {
  const copy = {
    schedulable: vm.schedulable,
    schedule_manual: vm.schedule_manual,
    schedule_disabled_reason: vm.schedule_disabled_reason,
    schedule_disabled_detail: vm.schedule_disabled_detail,
    schedule_updated_at: vm.schedule_updated_at,
  }
  for (const key of ['schedule_off', 'schedule_off_reason', 'unschedulable', 'schedule_hold']) {
    if (vm[key] != null) copy[key] = structuredClone(vm[key])
  }
  migrateScheduleRecord(copy)
  const out = {}
  for (const key of ['schedule_off', 'schedule_off_reason', 'unschedulable', 'schedule_hold']) {
    if (copy[key] != null) out[key] = copy[key]
  }
  return out
}

// ---------------------------------------------------------------------------
// Resolution

/** Account availability keys (evaluateAccount) that mean 受限. */
const AVAILABILITY_RESTRICTED = new Set(['quota', 'cool', 'rest'])

/**
 * The single verdict for one slot.
 *
 * @param {object} input
 * @param {object} input.vm            vm.json record (owned + legacy fields)
 * @param {object} [input.availability] evaluateAccount result
 * @param {string|null} [input.restrictionReason]
 * @param {number|null} [input.restrictionUntil]
 * @param {{ state?: string, open_until?: number|null }|null} [input.circuit]
 * @param {{ used?: number, max?: number }|null} [input.seats]     Claude seat book
 * @param {{ active?: number, max?: number }|null} [input.sessions] GPT conversation windows
 */
/**
 * A proxy hold tagged for an exit this slot no longer uses.
 *
 * Re-binding and a successful probe each reconcile an automatic proxy hold away
 * (#1395), so a tag that is not the current binding means no automatic path will
 * lift this one -- a manual disable, or a message the reconcile does not treat as
 * automatic. Reporting it as 代理异常 sends the operator to inspect an exit that
 * is healthy, which is how one slot sat restricted for six days.
 */
function staleProxyHoldText(vm) {
  const hold = vm.schedule_hold
  if (hold?.reason !== HOLD_PROXY) return null
  const tag = String(hold.detail?.tag || '').trim()
  const bound = String(vm.proxy?.id || '').trim()
  // No tag is a pre-migration hold, and no binding is a different fault.
  if (!tag || !bound || tag === bound) return null
  return '历史代理遗留'
}

const CANONICAL_RESTRICT_REASONS = new Set([
  'seats_full',
  'rate_limited_429',
  'quota_gate_reached',
  'new_sessions_blocked',
  'active_hours_rest',
])

const CANONICAL_UNAVAILABLE_REASONS = new Set([
  'disabled',
  'permanent_ban',
  'ban_suspected',
  'auth_dead',
  'offline',
  'proxy_not_ready',
  'license_invalid',
  'hard_fault_cooldown',
])

export function mapRestrictReasonCode(rawReason, scope = null) {
  const code = String(rawReason || '')
    .trim()
    .toLowerCase()
  if (!code) return scope === 'new_session' ? 'new_sessions_blocked' : null
  if (CANONICAL_RESTRICT_REASONS.has(code)) return code
  if (code === 'seats_full' || code === 'sessions_full') return 'seats_full'
  if (code === 'rest_period' || code.includes('active_hours')) return 'active_hours_rest'
  if (code === 'daily_session_limit' || code === 'new_sessions_blocked' || scope === 'new_session') {
    if (/^(quota_|gate_)/.test(code)) return 'quota_gate_reached'
    return 'new_sessions_blocked'
  }
  if (/^(quota_|gate_|weekly_split|fable_split|regular_split|fable_quota|account_quota_exhausted)/.test(code)) {
    return 'quota_gate_reached'
  }
  if (
    /^(rate_limited|rpm_limited|overloaded|provider_overloaded|cooldown|account_cooldown|node_cooldown|circuit_|restricted|auth_cooldown|maintenance|proxy_cooldown|kernel_faulted|worker_unhealthy|node_offline|license_)/.test(
      code,
    ) ||
    /_rate_limited$/.test(code)
  ) {
    return 'rate_limited_429'
  }
  return 'rate_limited_429'
}

export function mapUnavailableReasonCode(rawReason, scheduleState = null) {
  if (scheduleState === 'off') return 'disabled'
  const code = String(rawReason || '')
    .trim()
    .toLowerCase()
  if (!code) return 'disabled'
  if (CANONICAL_UNAVAILABLE_REASONS.has(code)) return code
  if (/^(disabled|schedulable_false|account_disabled|vm_disabled|schedule_off)$/.test(code)) return 'disabled'
  if (/ban_suspected/.test(code)) return 'ban_suspected'
  if (/permanent_ban|account_suspended|organization_disabled|account_tos_disabled|tos_disabled/.test(code)) {
    return 'permanent_ban'
  }
  if (/^(no_credential|account_missing|oauth_|credential_|auth_|reauth_required|account_verification)/.test(code)) {
    return 'auth_dead'
  }
  if (/^(vm_stopped|vm_dead|vm_error|node_offline|worker_unhealthy|runtime_start_failed|env_not_ready)/.test(code)) {
    return 'offline'
  }
  if (/^proxy_/.test(code)) return 'proxy_not_ready'
  if (/license/.test(code)) return 'license_invalid'
  if (/^(circuit_escalated|maintenance_failed|kernel_faulted|hard_fault)/.test(code)) return 'hard_fault_cooldown'
  return 'hard_fault_cooldown'
}

/**
 * Project canonical 2-state API fields (`availability_state`, `restricted`,
 * `restrict_reasons`, `unavailable_reasons`, and transitional `schedule_state`)
 * from Rust live node SSOT merged with local `resolveSlotState` verdict.
 */
export function projectTwoStateStatus({ triad = {}, liveNode = null } = {}) {
  const localUnavailable = triad.schedule_state === 'off' || triad.schedule_state === 'unschedulable'
  const localRestricted = !localUnavailable && triad.schedule_state === 'restricted'
  const rustState =
    liveNode && (liveNode.availability_state === 'available' || liveNode.availability_state === 'unavailable')
      ? liveNode.availability_state
      : null
  const availability_state = localUnavailable || rustState === 'unavailable' ? 'unavailable' : 'available'

  if (availability_state === 'unavailable') {
    const reasons = new Set()
    if (Array.isArray(liveNode?.unavailable_reasons)) {
      for (const r of liveNode.unavailable_reasons) {
        if (r) reasons.add(String(r))
      }
    }
    if (localUnavailable || reasons.size === 0) {
      reasons.add(
        mapUnavailableReasonCode(triad.unschedulable_reason || liveNode?.unschedulable_reason, triad.schedule_state),
      )
    }
    const transitionalState = triad.schedule_state === 'off' ? 'off' : 'unschedulable'
    return {
      availability_state: 'unavailable',
      restricted: false,
      restrict_reasons: [],
      unavailable_reasons: [...reasons],
      schedule_state: transitionalState,
    }
  }

  const rReasons = new Set()
  if (Array.isArray(liveNode?.restrict_reasons)) {
    for (const r of liveNode.restrict_reasons) {
      if (r) rReasons.add(String(r))
    }
  }
  if (localRestricted) {
    const mapped = mapRestrictReasonCode(triad.restriction_reason, triad.restriction_scope)
    if (mapped) rReasons.add(mapped)
  }
  const restricted = Boolean(liveNode?.restricted === true || localRestricted || rReasons.size > 0)
  return {
    availability_state: 'available',
    restricted,
    restrict_reasons: [...rReasons],
    unavailable_reasons: [],
    // Transitional `schedule_state`: `'on'` whenever `available` (including restricted),
    // while `restricted`, `restrict_reasons`, `restriction_reason`, `restriction_text`,
    // `restriction_label`, and `restriction_until` carry the inline restriction badges.
    schedule_state: 'on',
  }
}

export function resolveSlotState({
  vm = {},
  availability = {},
  restrictionReason = null,
  kernelFaulted = false,
  restrictionUntil = null,
  circuit = null,
  seats = null,
  sessions = null,
  dailySessions = null,
  now = Date.now(),
} = {}) {
  const textOf = (reason) => stateOfReason(reason)?.text || null
  const base = {
    availability_state: 'available',
    restricted: false,
    restrict_reasons: [],
    unavailable_reasons: [],
    restriction_reason: null,
    restriction_text: null,
    restriction_until: null,
    restriction_scope: null,
    restriction_soft: false,
    unschedulable_reason: vm.unschedulable?.reason || null,
    unschedulable_text: textOf(vm.unschedulable?.reason),
    unschedulable_detail: vm.unschedulable?.detail || null,
  }
  const off = () => ({
    ...base,
    availability_state: 'unavailable',
    restricted: false,
    restrict_reasons: [],
    unavailable_reasons: ['disabled'],
    schedule_state: 'off',
  })
  const unschedulable = (reason) => ({
    ...base,
    availability_state: 'unavailable',
    restricted: false,
    restrict_reasons: [],
    unavailable_reasons: [mapUnavailableReasonCode(reason, 'unschedulable')],
    schedule_state: 'unschedulable',
    unschedulable_reason: reason,
    unschedulable_text: textOf(reason),
  })
  // A recorded deterministic failure (revoked, org disabled, …) outranks the
  // operator's 调度关: a dead slot parked in 关闭调用 looks like a healthy one
  // waiting to be switched back on.
  if (vm.unschedulable?.reason) return unschedulable(vm.unschedulable.reason)
  if (vm.schedule_off === true || (vm.schedulable === false && vm.schedule_manual === true)) {
    return off()
  }
  // A record not yet migrated: its legacy reason decides.
  if (vm.schedulable === false && !vm.schedule_hold) {
    const legacy = stateOfReason(vm.schedule_disabled_reason)
    if (legacy?.state === 'unschedulable') return unschedulable(vm.schedule_disabled_reason)
    if (!legacy || legacy.state !== 'restricted') return off()
  }
  if (availability?.key === 'none' || availability?.key === 'bad') {
    const reason = availability.reason || (availability.key === 'none' ? 'no_credential' : 'credential_refresh_failed')
    return unschedulable(isUnschedulableReason(reason) ? reason : 'credential_refresh_failed')
  }
  // A down slot is not in the pool. 受限 also paints the switch as 调度开, so
  // this has to win over quota, cooldown, and the final on.
  const down = hardDownReason(vm.status)
  if (down) return unschedulable(down)
  const restricted = (reason, until, scope = 'slot', soft = false) => {
    const mapped = mapRestrictReasonCode(reason, scope)
    return {
      ...base,
      availability_state: 'available',
      restricted: true,
      restrict_reasons: mapped ? [mapped] : [],
      unavailable_reasons: [],
      schedule_state: 'restricted',
      restriction_reason: reason,
      restriction_text: textOf(reason),
      restriction_until: Number(until) > 0 ? Number(until) : null,
      restriction_scope: scope,
      restriction_soft: soft,
    }
  }
  if (vm.schedule_hold?.reason) {
    const stale = staleProxyHoldText(vm)
    const held = restricted(vm.schedule_hold.reason, null)
    return stale ? { ...held, restriction_text: stale } : held
  }
  const until = Number(restrictionUntil) || Number(availability?.until) || 0
  const live = until > now
  if (!live && availability?.key === 'rest') {
    return restricted(availability.reason || 'rest_period', availability.until)
  }
  if (live || AVAILABILITY_RESTRICTED.has(availability?.key)) {
    return restricted(restrictionReason || availability?.reason || 'cooldown', live ? until : availability?.until)
  }
  if (circuit?.state === 'open') return restricted('circuit_open', circuit.open_until)
  if (availability?.key === 'drain') {
    return restricted(availability.reason || 'gate_5h_draining', null, 'new_session', true)
  }
  // A spent kernel-recovery budget parks the slot in memory only. It wins over
  // the final 开 so the panel shows what the scheduler already enforces, but it
  // stays 受限 (self-clearing): the watchdog keeps a low-frequency retry and
  // clears the fault once the kernel is healthy again.
  if (kernelFaulted) return restricted('kernel_faulted', null)
  const seatMax = Number(seats?.max) || 0
  if (seatMax > 0 && (Number(seats?.used) || 0) >= seatMax) return restricted('seats_full', null, 'new_session')
  const sessionMax = Number(sessions?.max) || 0
  if (sessionMax > 0 && (Number(sessions?.active) || 0) >= sessionMax) {
    return restricted('sessions_full', null, 'new_session')
  }
  const dailyLimit = Number(dailySessions?.limit) || 0
  const dailyBlocked =
    dailySessions?.blocked === true ||
    (dailyLimit > 0 && (Number(dailySessions?.used) || 0) + (Number(dailySessions?.pending) || 0) >= dailyLimit)
  if (dailyBlocked) {
    return restricted('daily_session_limit', dailySessions?.reset_at_ms || null, 'new_session', false)
  }
  return { ...base, schedule_state: 'on' }
}
