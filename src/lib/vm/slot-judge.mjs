/**
 * Slot death judge, quarantine and self-heal (docs/slot-lifecycle-design.zh.md §3, phase 5).
 *
 * `classifySlot` is pure: from the signals already on the record (and the Rust node view) it
 * returns one class. The leader runs `createSlotJudge().tick()` every minute:
 *
 *   terminal     an official terminal death reason → quarantined at once (stays out of
 *                scheduling; dead_slot_reap stops it later), early recheck after 7 minutes
 *   control_lock Rust holds a hard auth reason while the record says the slot is fine and has a
 *                fresh credential → degraded, `unrest` the node (capped; a relock stops it)
 *   proxy / runtime / quota_long → degraded (the existing loops heal them; we only record)
 *   quota        → nothing (it clears by itself)
 *   refresh_failing a Claude refresh failing for over an hour with an expired credential or a Rust
 *                auth verdict → degraded (counts for the breaker), one forced refresh per 6 hours
 *   unavailable  switched on but the scheduler cannot use it → nothing; listed with since when
 *   unknown      → nothing; listed for a person
 *
 * Quarantine is separate from the schedule switch: while quarantined (or retiring) no operator
 * switch, push or background refresh clears the slot's `unschedulable` (schedule-state.mjs).
 * It ends only by an early recheck that finds the slot alive, an operator credential import, or
 * the restore call (which rechecks first).
 *
 * Gemini environments are not judged here (§10-6: their own phase).
 */
import fs from 'node:fs'
import path from 'node:path'
import { createLeaderLoop } from './leader-loop.mjs'
import { TERMINAL_DEATH_REASONS } from './dead-slot-reaper.mjs'
import { lifecycleView } from './slot-retire.mjs'
import { atomicWriteJson } from './vm-file.mjs'
import { normalizeVmKind } from './vm-kind.mjs'

export const JUDGE_INTERVAL_MS = 60_000
export const RECHECK_AFTER_MS = 7 * 60_000
export const HEAL_MAX_PER_DAY = 6
export const RELOCK_WINDOW_MS = 2 * 60_000
export const QUOTA_LONG_MS = 8 * 86_400_000
export const KEEPALIVE_MS = 24 * 3600_000
export const GRACE_DAYS_DEFAULT = 7
export const RETIRE_MAX_PER_HOUR = 6
/** Rechecks and refresh checks per tick; the rest wait for the next tick (a migration makes many due at once). */
export const MAX_CHECKS_PER_TICK = 10
/** A refresh that keeps failing for this long, with an expired credential or a Rust auth verdict, is checked. */
export const REFRESH_FAILING_AFTER_MS = 3600_000
/** At most one refresh check per slot in this window. */
export const REFRESH_FAILING_EVERY_MS = 6 * 3600_000
/** A slot released by a recheck twice within this window stays quarantined for a person (it flaps). */
export const FLAP_WINDOW_MS = 24 * 3600_000
const EVIDENCE_MAX = 10
const DAY = 86_400_000
const HOUR = 3600_000

const RUNTIME_REASONS = new Set([
  'runtime_start_failed',
  'vm_dead',
  'vm_error',
  'maintenance_failed',
  'circuit_escalated',
  // A ban-looking 401/403 parked until its own short recheck: that path owns it, not the judge.
  'ban_suspected',
])
/**
 * Rust keeps `auth_dead` after the control plane re-allowed the slot (a reason it took from the control plane
 * and will not drop, see the lock fixed upstream in the scheduler). Only this exact code is a lock: cooldowns
 * stay with Rust.
 */
const RUST_HARD = /(^|\s)auth_dead(\s|$)/
const RUST_RUNTIME = /kernel_faulted|worker_unhealthy|kernel_timeout|vm_dead/i
/** A Rust ban the control plane has not confirmed (its reason matches request text too broadly to act on). */
const RUST_BANNED = /(^|\s)(permanent_ban|account_banned)(\s|$)/
const PROXY = /proxy|egress/i
const QUOTA = /quota|rate_limited|weekly_split|fable_split/i
/** Reasons whose death a refresh can disprove (request-path text matches). */
const REFRESH_CHECKED = new Set(['oauth_invalid_grant', 'oauth_revoked'])
const ACCOUNT_LEVEL = new Set(['organization_disabled'])
/** What a probe answer has to say to confirm each death (the upstream wording, not only our reason code). */
const DEATH_TEXT = {
  organization_disabled:
    /organization_disabled|not allowed for this organization|organization (has been )?(disabled|suspended)/i,
  oauth_revoked: /revoked/i,
  oauth_invalid_grant: /invalid_grant/i,
  oauth_no_refresh: /no_refresh|refresh[ _]token/i,
}

/**
 * A Claude slot whose refresh has failed (not transiently) for over an hour, with an expired credential or a
 * Rust auth verdict: it cannot serve, and nothing else will tell us why. Returns the evidence, or null.
 */
function refreshFailing(vm, { rust, freshCredential, now }) {
  if (providerOf(vm) !== 'anthropic') return null
  const code = String(vm?.claude?.refresh_error || '')
  if (!code || code === 'worker_upgrade_required') return null
  const d = vm.claude.refresh_error_detail || {}
  const since = Date.parse(d.since || d.at || '')
  if (!Number.isFinite(since) || now - since < REFRESH_FAILING_AFTER_MS) return null
  if (freshCredential && !/(^|\s)(auth_dead|permanent_ban)(\s|$)/.test(rust || '')) return null
  return {
    source: 'refresh',
    code,
    status: d.status ?? null,
    upstream_code: d.code ?? null,
    detail: d.message ? String(d.message).slice(0, 512) : null,
    since: new Date(since).toISOString(),
  }
}

/** The refresh path's own upstream rejection, proven to be the only guarded send of its run. */
export function finalRefreshDeath(vm) {
  const d = vm?.claude?.refresh_error_detail
  return Boolean(d?.exclusive === true && /^(invalid_grant|invalid_refresh_token)$/.test(String(d.code || '')))
}

/**
 * A panel probe answer as a recheck result. Passive headers, or a rate-limited answer filled from cached
 * windows, say nothing about the account now: inconclusive, never alive.
 */
export function probeOutcome(data) {
  const d = data || {}
  const inconclusive = d.via === 'passive-headers' || d.rate_limited === true
  return { ok: d.ok !== false && !inconclusive, inconclusive, code: d.error_code || null, error: d.error || null }
}

const providerOf = (vm) => normalizeVmKind(vm).platform // anthropic | openai
const isGemini = (vm) => /^gemini[-:]/.test(String(vm?.id || ''))

export const isQuarantined = (vm) => vm?.lifecycle?.state === 'quarantined'

function liveReasons(liveNode) {
  if (!liveNode) return ''
  return [
    liveNode.unschedulable_reason,
    ...(liveNode.unavailable_reasons || []).map((r) => (typeof r === 'string' ? r : r?.code || r?.reason)),
  ]
    .filter(Boolean)
    .join(' ')
}
function restrictReasons(liveNode) {
  return (liveNode?.restrict_reasons || [])
    .map((r) => (typeof r === 'string' ? r : r?.code || r?.reason))
    .filter(Boolean)
    .join(' ')
}

/**
 * @param {object} vm raw slot record
 * @param {{ liveNode?: object|null, now?: number }} [opts]
 * @returns {{ class: string, reason: string|null, evidence: object|null }}
 */
export function classifySlot(vm, { liveNode = null, now = Date.now() } = {}) {
  const at = new Date(now).toISOString()
  const bad = vm?.unschedulable?.reason || null
  const provider = providerOf(vm)
  if (bad && TERMINAL_DEATH_REASONS[provider]?.has(bad))
    return {
      class: 'terminal',
      reason: bad,
      evidence: {
        at,
        source: 'record',
        code: bad,
        since: vm.unschedulable.at || null,
        detail: String(vm.unschedulable.detail || vm.claude?.refresh_error || '').slice(0, 512) || null,
      },
    }
  if (bad === 'no_credential') return { class: 'no_credential', reason: bad, evidence: null }
  if (bad && RUNTIME_REASONS.has(bad))
    return { class: 'runtime', reason: bad, evidence: { at, source: 'record', code: bad } }
  if (bad) return { class: 'unknown', reason: bad, evidence: { at, source: 'record', code: bad } }

  const rust = liveReasons(liveNode)
  const expires = Date.parse(vm?.claude?.expires_at || vm?.codex?.expires_at || '')
  // No expiry on the record (a long-lived token) counts as fresh; an expired one does not.
  const freshCredential = !Number.isFinite(expires) || expires > now
  const failing = refreshFailing(vm, { rust, freshCredential, now })
  if (failing) return { class: 'refresh_failing', reason: failing.code, evidence: { at, ...failing } }
  if (rust && RUST_HARD.test(rust) && vm?.schedule_off !== true && !vm?.schedule_hold && freshCredential)
    return {
      class: 'control_lock',
      reason: 'rust_hard_lock',
      evidence: { at, source: 'rust', code: rust.slice(0, 200) },
    }
  if (rust && RUST_BANNED.test(rust))
    return {
      class: 'unknown',
      reason: 'rust_permanent_ban',
      evidence: { at, source: 'rust', code: rust.slice(0, 200) },
    }
  if (rust && RUST_RUNTIME.test(rust))
    return { class: 'runtime', reason: rust.slice(0, 64), evidence: { at, source: 'rust', code: rust.slice(0, 200) } }
  if (PROXY.test(vm?.schedule_hold?.reason || '') || PROXY.test(restrictReasons(liveNode)))
    return { class: 'proxy', reason: vm?.schedule_hold?.reason || 'proxy', evidence: null }
  if (QUOTA.test(restrictReasons(liveNode)))
    return { class: 'quota', reason: restrictReasons(liveNode), evidence: null }
  // 「开着但用不了」: switched on, nothing above explains it, but the scheduler will not use it.
  const avail = slotAvailability(vm, liveNode)
  if (!avail.available && vm?.schedule_off !== true)
    return {
      class: 'unavailable',
      reason: avail.reasons[0] || null,
      evidence: { at, source: 'rust', reasons: avail.reasons },
    }
  return { class: 'healthy', reason: null, evidence: null }
}

/**
 * Whether the scheduler can use the slot right now (the panel's 「当前可用」), apart from the operator switch
 * (「调度开关」, `schedule_off`). Without a live node the record decides.
 */
export function slotAvailability(vm, liveNode = null) {
  const reasons = []
  if (vm?.unschedulable?.reason) reasons.push(String(vm.unschedulable.reason))
  if (vm?.schedule_hold?.reason) reasons.push(String(vm.schedule_hold.reason))
  if (liveNode?.availability_state === 'unavailable') {
    for (const r of liveNode.unavailable_reasons || []) {
      const code = typeof r === 'string' ? r : r?.code || r?.reason
      if (code && !reasons.includes(code)) reasons.push(String(code))
    }
    if (!reasons.length) reasons.push(String(liveNode.unschedulable_reason || 'unavailable'))
  }
  return { available: reasons.length === 0, reasons }
}

export function createSlotJudge(deps) {
  const {
    listVmIds,
    getVm,
    patchVm,
    liveNodes = async () => new Map(),
    refreshCredential,
    probe,
    unrest,
    clearUnschedulable,
    setUnschedulable,
    beginRetire = null,
    recordEvent = null,
    getSettings = () => ({}),
    isLeader = () => true,
    stateFile,
    now = () => Date.now(),
    log = console,
  } = deps
  let startedAt = null
  let lastTick = null
  // Bumped by resetBreaker: a tick that was running keeps the reset instead of writing its own copy back.
  let resetGeneration = 0

  const readState = () => {
    try {
      return JSON.parse(fs.readFileSync(stateFile, 'utf8'))
    } catch {
      return {}
    }
  }
  const writeState = (s) => {
    fs.mkdirSync(path.dirname(stateFile), { recursive: true, mode: 0o700 })
    atomicWriteJson(stateFile, s, { mode: 0o600 })
  }
  const settings = () => {
    const s = getSettings() || {}
    const grace = Number(s.quarantine_grace_days)
    return {
      enabled: s.enabled !== false,
      autoRetire: s.auto_retire === 'account_level' ? 'account_level' : 'off',
      graceMs: (Number.isFinite(grace) && grace >= 1 ? grace : GRACE_DAYS_DEFAULT) * DAY,
    }
  }
  const iso = (ms = now()) => new Date(ms).toISOString()

  function event(vm, type, extra = {}) {
    try {
      recordEvent?.({
        slotId: vm.id,
        provider: providerOf(vm),
        slotCode: vm.slot_code || null,
        eventType: type,
        actor: extra.actor || 'system',
        reason: extra.reason || null,
        meta: extra.meta || null,
        idempotencyKey: extra.idempotencyKey || null,
      })
    } catch {}
  }

  /** Write a lifecycle state change and its event. */
  function transition(id, to, fields = {}, { actor = 'system', meta = {} } = {}) {
    let from = null
    let saved = null
    patchVm(id, (rec) => {
      if (rec.lifecycle?.state === 'retiring') return false
      from = rec.lifecycle?.state || 'active'
      const evidence = [...(fields.evidence ? [fields.evidence] : []), ...(rec.lifecycle?.evidence || [])].slice(
        0,
        EVIDENCE_MAX,
      )
      const { evidence: _e, ...rest } = fields
      rec.lifecycle = {
        ...(to === from ? rec.lifecycle : {}),
        state: to,
        since: to === from ? rec.lifecycle?.since || iso() : iso(),
        ...rest,
        evidence,
      }
      saved = rec
    })
    if (saved && from !== to)
      event(saved, `lifecycle_${to}`, {
        actor,
        reason: fields.reason || null,
        meta: { from, to, ...meta },
        idempotencyKey: `lifecycle:${id}:${to}:${saved.lifecycle.since}`,
      })
    return saved
  }

  /** Recheck a quarantined slot by the method its death reason allows. */
  async function recheck(vm) {
    const reason = vm.lifecycle?.reason || vm.unschedulable?.reason
    const manual = Boolean(vm.lifecycle?.manual)
    const method = !manual && providerOf(vm) === 'anthropic' && REFRESH_CHECKED.has(reason) ? 'refresh' : 'probe'
    // A rejection the refresh itself got, on the only guarded send of its run, is final: the same refresh
    // token is not sent again. Any other invalid_grant may be a rotation race and gets a forced refresh.
    if (method === 'refresh' && finalRefreshDeath(vm))
      return {
        method,
        result: 'dead',
        done_at: iso(),
        death_level: 'token',
        detail: `refresh_error: ${vm.claude.refresh_error_detail.code} ${vm.claude.refresh_error_detail.message || ''}`
          .trim()
          .slice(0, 512),
      }
    let r
    try {
      r = method === 'refresh' ? await refreshCredential(vm) : await probe(vm)
    } catch (e) {
      r = { ok: false, error: String(e?.message || e) }
    }
    const text = `${r?.code || ''} ${r?.error || ''}`.slice(0, 512)
    let result
    // Only a real answer from upstream counts: a cached or passive-header result says nothing about now.
    if (r?.ok && !r.inconclusive) result = 'alive'
    else if (r?.inconclusive) result = 'inconclusive'
    else if (method === 'refresh' && /invalid_grant|revoked|refresh_token/i.test(text))
      result = r?.exclusive === true ? 'dead' : 'inconclusive'
    else if (
      method === 'probe' &&
      reason &&
      (DEATH_TEXT[reason] || new RegExp(reason.replace(/^oauth_/, ''), 'i')).test(text)
    )
      result = 'dead'
    else result = 'inconclusive'
    return {
      method,
      result,
      done_at: iso(),
      ...(result === 'dead' ? { death_level: ACCOUNT_LEVEL.has(reason) ? 'account' : 'token' } : {}),
      detail: text.trim() || null,
    }
  }

  /** Leave quarantine: lifecycle back to active and the slot schedulable again (if nothing else holds it). */
  function release(id, why, actor = 'system') {
    const saved = transition(id, 'active', { reason: why, recheck: null }, { actor })
    clearUnschedulable(id)
    unrest(id)
    return saved
  }

  /**
   * Release after a recheck found the slot alive, unless it was released once already in the last day: a slot
   * that keeps dying and coming back stays quarantined and is listed for a person.
   */
  function releaseAlive(vm, why, res, st, at) {
    const released = (st.released?.[vm.id] || []).filter((t) => at - t < FLAP_WINDOW_MS)
    if (released.length) {
      transition(vm.id, 'quarantined', { recheck: { ...vm.lifecycle.recheck, ...res }, review: 'flapping' })
      log.warn?.(`[slot-judge] ${vm.id} alive again but released within a day already: kept for a person`)
      return false
    }
    st.released = { ...(st.released || {}), [vm.id]: [...released, at] }
    release(vm.id, why)
    return true
  }

  async function onQuarantined(vm, st, cfg, at, ctx) {
    const lc = vm.lifecycle
    if (lc.review) return
    const due = Date.parse(lc.recheck?.due_at || '')
    if (!lc.recheck?.done_at && Number.isFinite(due) && at >= due) {
      if (!ctx.take()) return
      const res = await recheck(vm)
      st.rechecks = (st.rechecks || 0) + 1
      if (res.result === 'alive') {
        st.false_death = (st.false_death || 0) + 1
        if (releaseAlive(vm, 'recheck_alive', res, st, at))
          log.warn?.(`[slot-judge] ${vm.id} recheck found it alive: released`)
        return
      }
      transition(vm.id, 'quarantined', { recheck: { ...lc.recheck, ...res } })
      return
    }
    // Keep-alive for a slot nobody could confirm dead (or quarantined by hand): one check a day.
    if (lc.recheck?.done_at && lc.recheck.result !== 'dead') {
      const last = Date.parse(lc.recheck.done_at)
      if (at - last >= KEEPALIVE_MS) {
        if (!ctx.take()) return
        const res = await recheck(vm)
        if (res.result === 'alive' && !lc.manual) {
          releaseAlive(vm, 'keepalive_alive', res, st, at)
          return
        }
        transition(vm.id, 'quarantined', { recheck: { ...lc.recheck, ...res } })
      }
      return
    }
    // Automatic retirement: off unless switched on, and then only for account-level deaths.
    if (
      cfg.autoRetire === 'account_level' &&
      beginRetire &&
      !st.breaker?.tripped &&
      lc.recheck?.death_level === 'account' &&
      at - Date.parse(lc.since) >= cfg.graceMs
    ) {
      const recent = (st.retired || []).filter((t) => at - t < HOUR)
      if (recent.length >= RETIRE_MAX_PER_HOUR || !ctx.take()) return
      const res = await recheck(vm)
      if (res.result !== 'dead') {
        transition(vm.id, 'quarantined', { recheck: { ...lc.recheck, pre_retire: res } })
        return
      }
      const r = await beginRetire(vm.id)
      if (r?.ok !== false) st.retired = [...recent, at]
    }
  }

  async function heal(vm, verdict, st, at) {
    const h = st.heal?.[vm.id] || { attempts: [], stopped: null }
    h.attempts = h.attempts.filter((t) => at - t < DAY)
    if (h.stopped) return
    const last = h.attempts[h.attempts.length - 1]
    if (last && at - last < RELOCK_WINDOW_MS) {
      h.stopped = 'relocked'
      log.warn?.(`[slot-judge] ${vm.id} locked again right after unrest: self-heal stopped, needs a person`)
    } else if (h.attempts.length >= HEAL_MAX_PER_DAY) {
      h.stopped = 'daily_limit'
    } else {
      unrest(vm.id)
      h.attempts.push(at)
    }
    st.heal = { ...(st.heal || {}), [vm.id]: h }
    const view = {
      action: 'unrest',
      attempts: h.attempts.length,
      last_at: h.attempts.length ? iso(h.attempts[h.attempts.length - 1]) : null,
      stopped: h.stopped,
    }
    if (vm.lifecycle?.state === 'degraded' && JSON.stringify(vm.lifecycle.heal) === JSON.stringify(view)) return
    transition(vm.id, 'degraded', {
      reason: verdict.reason,
      class: verdict.class,
      evidence: verdict.evidence,
      heal: view,
    })
  }

  async function judgeOne(vm, live, st, cfg, at, ctx, unavailable = {}) {
    const state = vm.lifecycle?.state || 'active'
    if (state === 'retiring' || isGemini(vm)) return null
    const verdict = classifySlot(vm, { liveNode: live, now: at })
    if (state === 'quarantined') {
      await onQuarantined(vm, st, cfg, at, ctx)
      return verdict
    }
    if (verdict.class === 'terminal') {
      // A death from before the judge first ran is a migration, not a new incident: it does not count for the
      // breaker. The first run is kept in the state file, so a blue/green handover does not move it.
      const since = Date.parse(vm.unschedulable?.at || '')
      const migrated = Number.isFinite(since) && since < Date.parse(st.first_run_at) - 2 * 60_000
      if (!migrated) countIncident(st, vm.id, at)
      transition(vm.id, 'quarantined', {
        reason: verdict.reason,
        class: 'terminal',
        evidence: verdict.evidence,
        recheck: { due_at: iso(at + RECHECK_AFTER_MS) },
        ...(migrated ? { migrated: true } : {}),
      })
      return verdict
    }
    if (verdict.class === 'control_lock') {
      await heal(vm, verdict, st, at)
      return verdict
    }
    if (verdict.class === 'refresh_failing') return onRefreshFailing(vm, verdict, st, at, ctx)
    // Quota that has not cleared for longer than a weekly cycle plus a day.
    let cls = verdict.class
    if (cls === 'quota') {
      const first = st.quota?.[vm.id] || at
      st.quota = { ...(st.quota || {}), [vm.id]: first }
      if (at - first > QUOTA_LONG_MS) cls = 'quota_long'
    } else if (st.quota?.[vm.id]) delete st.quota[vm.id]
    if (cls === 'proxy' || cls === 'runtime' || cls === 'quota_long') {
      if (state !== 'degraded' || vm.lifecycle?.class !== cls)
        transition(vm.id, 'degraded', { reason: verdict.reason, class: cls, evidence: verdict.evidence })
      return { ...verdict, class: cls }
    }
    if (cls === 'healthy' && state === 'degraded') {
      transition(vm.id, 'active', { reason: 'healed', class: null, heal: null })
      if (st.heal?.[vm.id]) delete st.heal[vm.id]
    }
    // 「开着但用不了」: listed with how long, not acted on.
    if (cls === 'unavailable') {
      unavailable[vm.id] = st.unavailable?.[vm.id] || at
      return { ...verdict, evidence: { ...verdict.evidence, unavailable_since: iso(unavailable[vm.id]) } }
    }
    return verdict
  }

  /** A new incident for the breaker, once per slot per hour. */
  function countIncident(st, id, at) {
    const recent = (st.quarantines || []).filter((q) => at - (q?.at ?? q) < HOUR)
    if (!recent.some((q) => q?.id === id)) recent.push({ id, at })
    st.quarantines = recent
  }

  /**
   * refresh_failing: one forced refresh per slot every 6 hours, run here (the slot need not be running). Its
   * answer settles the rest: success clears the error; a rejection parks the slot and the next tick quarantines
   * it (final only for the single guarded send); anything else stays listed with the upstream status.
   */
  async function onRefreshFailing(vm, verdict, st, at, ctx) {
    const state = vm.lifecycle?.state || 'active'
    if (state !== 'degraded' || vm.lifecycle?.class !== 'refresh_failing') {
      countIncident(st, vm.id, at)
      transition(vm.id, 'degraded', { reason: verdict.reason, class: 'refresh_failing', evidence: verdict.evidence })
    }
    const last = st.refresh_checks?.[vm.id] || 0
    if (at - last < REFRESH_FAILING_EVERY_MS || !ctx.take()) return verdict
    st.refresh_checks = { ...(st.refresh_checks || {}), [vm.id]: at }
    let r
    try {
      r = await refreshCredential(vm)
    } catch (e) {
      r = { ok: false, error: String(e?.message || e) }
    }
    const evidence = {
      at: iso(at),
      source: 'refresh_check',
      ok: Boolean(r?.ok),
      code: r?.code || null,
      exclusive: r?.exclusive === true,
      detail: r?.error ? String(r.error).slice(0, 512) : null,
    }
    if (r?.ok) {
      delete st.refresh_checks[vm.id]
      transition(vm.id, 'active', { reason: 'refresh_recovered', class: null, evidence })
      return { class: 'healthy', reason: null, evidence }
    }
    transition(vm.id, 'degraded', { reason: verdict.reason, class: 'refresh_failing', evidence })
    return verdict
  }

  async function tickOnce() {
    const at = now()
    const cfg = settings()
    const generation = resetGeneration
    const st = readState()
    st.first_run_at ||= iso(startedAt ?? at)
    const ids = listVmIds()
    const live = await Promise.resolve(liveNodes()).catch(() => new Map())
    const unavailable = {}
    let budget = MAX_CHECKS_PER_TICK
    const ctx = { take: () => budget > 0 && budget-- > 0, deferred: 0 }
    const classes = {}
    for (const id of ids) {
      // A blue/green handover mid-tick: the new leader carries on from here; this copy stops and writes nothing.
      if (!isLeader()) return null
      const vm = getVm(id)
      if (!vm) continue
      try {
        const v = await judgeOne(vm, live?.get?.(id) || null, st, cfg, at, ctx, unavailable)
        if (v) classes[v.class] = (classes[v.class] || 0) + 1
      } catch (e) {
        log.warn?.(`[slot-judge] ${id}: ${e?.message || e}`)
      }
    }
    if (!isLeader()) return null
    st.unavailable = unavailable
    // A breaker reset while this tick ran wins over the copy read at its start.
    if (generation !== resetGeneration) {
      const fresh = readState()
      st.breaker = fresh.breaker
      st.quarantines = fresh.quarantines || []
    }
    // §10-11: more than max(5, 10% of slots) new incidents (slots, not events) within an hour pauses every
    // automatic action.
    const recent = (st.quarantines || []).filter((q) => at - (q?.at ?? q) < HOUR)
    const limit = Math.max(5, Math.ceil(ids.length * 0.1))
    if (!st.breaker?.tripped && recent.length > limit) {
      st.breaker = { tripped: true, at: iso(at), count: recent.length, limit }
      log.warn?.(`[slot-judge] breaker tripped: ${recent.length} new quarantines in an hour (limit ${limit})`)
    }
    st.last_tick = { at: iso(at), duration_ms: now() - at, classes, checks: MAX_CHECKS_PER_TICK - budget }
    writeState(st)
    lastTick = st.last_tick
    return st.last_tick
  }

  const loop = createLeaderLoop({
    run: tickOnce,
    intervalMs: JUDGE_INTERVAL_MS,
    isLeader,
    enabled: () => settings().enabled,
    onError: (e) => log.warn?.(`[slot-judge] ${e?.message || e}`),
  })

  return {
    runNow: () => loop.runNow(),
    tick: () => loop.tick(),
    start() {
      if (loop.start()) startedAt = now()
    },
    stop: () => loop.stop(),
    breaker: () => readState().breaker || null,
    breakerTripped: () => readState().breaker?.tripped === true,
    resetBreaker(actor = 'operator') {
      resetGeneration++
      const st = readState()
      st.breaker = { tripped: false, reset_at: iso(), reset_by: actor }
      st.quarantines = []
      writeState(st)
      return st.breaker
    },
    stats() {
      const st = readState()
      return {
        rechecks: st.rechecks || 0,
        false_death: st.false_death || 0,
        breaker: st.breaker || null,
        last_tick: st.last_tick || lastTick,
        first_run_at: st.first_run_at || null,
        heal_stopped: Object.entries(st.heal || {})
          .filter(([, h]) => h.stopped)
          .map(([id, h]) => ({ id, stopped: h.stopped })),
      }
    },
    /** Operator: quarantine by hand (with a note). */
    quarantine(id, { actor = 'operator', note = null } = {}) {
      const vm = getVm(id)
      if (!vm) return { ok: false, status: 404, code: 'vm_not_found' }
      if (vm.lifecycle?.state === 'retiring') return { ok: false, status: 409, code: 'slot_retiring' }
      setUnschedulable(id, 'quarantined', note)
      const saved = transition(
        id,
        'quarantined',
        {
          reason: 'manual',
          class: 'manual',
          manual: { by: actor, at: iso(), note: note ? String(note).slice(0, 500) : null },
          evidence: { at: iso(), source: 'operator', code: 'manual', detail: note ? String(note).slice(0, 512) : null },
          recheck: null,
        },
        { actor },
      )
      return { ok: true, lifecycle: lifecycleView(saved) }
    },
    /** Operator: back to active, but only if a recheck finds the slot alive. */
    async restore(id, { actor = 'operator', dryRun = false } = {}) {
      const vm = getVm(id)
      if (!vm) return { ok: false, status: 404, code: 'vm_not_found' }
      if (vm.lifecycle?.state !== 'quarantined') return { ok: false, status: 409, code: 'not_quarantined' }
      const res = await recheck(vm)
      if (res.result !== 'alive' && !(vm.lifecycle.manual && res.result !== 'dead'))
        return { ok: false, status: 409, code: 'recheck_failed', recheck: res }
      if (dryRun) return { ok: true, dry_run: true, recheck: res }
      const saved = release(id, 'operator_restore', actor)
      return { ok: true, recheck: res, lifecycle: lifecycleView(saved) }
    },
    /** id → since (ms) of slots the scheduler cannot use although nothing switched them off. */
    unavailableSince: () => readState().unavailable || {},
    get running() {
      return loop.running
    },
    get lastTick() {
      return lastTick
    },
  }
}
