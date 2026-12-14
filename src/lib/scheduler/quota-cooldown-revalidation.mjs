/**
 * Quota cooldown revalidation for Codex slots.
 *
 * A Codex slot that hits its weekly window gets a Rust node penalty
 * (`node_cooldown`, `reason=quota_exhausted`) whose `cooldown_until` is whatever
 * reset the upstream reply announced — often days out, with no cap
 * (`scheduler/crates/scheduler-core/src/health.rs`, QuotaExhausted branch).
 * Cooled nodes are excluded from admission and the penalty is only deleted by
 * healthy traffic for that node (`record_healthy_recovery`), so a slot whose
 * upstream account got a fresh weekly window early stays frozen until the
 * announced time — with the panel showing 0% for it.
 *
 * This monitor revalidates such penalties out of band, with the same read-only
 * Codex usage probe the panel uses (`POST /api/panel/vms/:id/probe` →
 * `queryOpenaiQuota`). It clears a penalty ONLY when a fresh sample proves both
 * windows are below 100%. Probe failure, a stale or incomplete sample, a full
 * window, any other reason, a permanent ban, and non-Codex nodes (Gemini envs
 * forbid probing by design) are all left untouched.
 *
 * No user request is involved and dispatch is unchanged: this only removes a
 * node cooldown the scheduler would otherwise hold for days.
 */
/** Config defaults; see `normalizeQuotaCooldownRevalidationConfig` for the clamps. */
export const DEFAULT_QUOTA_COOLDOWN_REVALIDATION = Object.freeze({
  enabled: true,
  interval_secs: 600,
  // Leave freshly issued penalties alone: the scheduler may clear them itself.
  min_penalty_age_secs: 1800,
  // Penalties expiring this soon expire on their own; no probe needed.
  min_remaining_secs: 900,
  // After a probe that says "still full", wait this long before asking again.
  recheck_backoff_secs: 1800,
  max_per_tick: 3,
  concurrency: 1,
})

const CODEX_NODE_TYPE = 'codex_vm'
const QUOTA_REASON = 'quota_exhausted'
/** Probe answers that settle the question for now: the window is still exhausted. */
const CONCLUSIVE_NEGATIVE = new Set(['window_full', 'window_limited'])
/** Same constant as SchedulerRuntime#activeNodePenalties, which does not export it. */
const PERMANENT_PENALTY_UNTIL_MS = 8e15
/** Safety net so one hung probe can never wedge the tick forever. */
const PROBE_TIMEOUT_MS = 60_000
const MAX_INTERVAL_SECS = 3600
const MAX_AGE_SECS = 86_400
const MAX_PER_TICK_CAP = 50

function asBool(value, fallback) {
  if (value == null) return fallback
  if (typeof value === 'boolean') return value
  const s = String(value).trim().toLowerCase()
  if (s === 'true' || s === '1' || s === 'yes' || s === 'on') return true
  if (s === 'false' || s === '0' || s === 'no' || s === 'off') return false
  return fallback
}

function clampInt(value, min, max, fallback) {
  const n = Number(value)
  if (value == null || value === '' || !Number.isFinite(n)) return fallback
  return Math.min(max, Math.max(min, Math.round(n)))
}

function num(value) {
  if (value == null || value === '') return null
  const n = Number(value)
  return Number.isFinite(n) ? n : null
}

function toMs(value) {
  if (value == null || value === '') return null
  const n = typeof value === 'number' ? value : Date.parse(String(value))
  return Number.isFinite(n) ? n : null
}

export function normalizeQuotaCooldownRevalidationConfig(raw = {}) {
  const src = raw && typeof raw === 'object' ? raw : {}
  return {
    enabled: asBool(src.enabled, DEFAULT_QUOTA_COOLDOWN_REVALIDATION.enabled),
    interval_secs: clampInt(
      src.interval_secs,
      60,
      MAX_INTERVAL_SECS,
      DEFAULT_QUOTA_COOLDOWN_REVALIDATION.interval_secs,
    ),
    min_penalty_age_secs: clampInt(
      src.min_penalty_age_secs,
      0,
      MAX_AGE_SECS,
      DEFAULT_QUOTA_COOLDOWN_REVALIDATION.min_penalty_age_secs,
    ),
    min_remaining_secs: clampInt(
      src.min_remaining_secs,
      0,
      MAX_AGE_SECS,
      DEFAULT_QUOTA_COOLDOWN_REVALIDATION.min_remaining_secs,
    ),
    recheck_backoff_secs: clampInt(
      src.recheck_backoff_secs,
      0,
      MAX_AGE_SECS,
      DEFAULT_QUOTA_COOLDOWN_REVALIDATION.recheck_backoff_secs,
    ),
    max_per_tick: clampInt(src.max_per_tick, 1, MAX_PER_TICK_CAP, DEFAULT_QUOTA_COOLDOWN_REVALIDATION.max_per_tick),
    // Serial on purpose: one probe at a time, so a slow exit never fans out.
    concurrency: 1,
  }
}

/**
 * Active node penalties as `{ id, penalty }` rows, from either the
 * `activeNodePenalties()` Map (vm id -> penalty) or a row array.
 */
function penaltyEntries(input) {
  const out = []
  if (input instanceof Map) {
    for (const [key, value] of input)
      out.push({ id: String(key), penalty: value && typeof value === 'object' ? value : {} })
    return out
  }
  if (!Array.isArray(input)) return out
  for (const value of input) {
    if (!value || typeof value !== 'object') continue
    const rawKey = String(value.node_key ?? value.nodeKey ?? '')
    const idx = rawKey.indexOf(':')
    const id = value.node_id ?? value.nodeId ?? (idx > 0 ? rawKey.slice(idx + 1) : rawKey)
    if (id == null || String(id).trim() === '') continue
    out.push({ id: String(id).trim(), penalty: value })
  }
  return out
}

function penaltyView(id, penalty = {}) {
  const until = Number(penalty.until ?? penalty.cooldown_until_ms ?? penalty.node_cooldown_until_ms ?? 0)
  return {
    id,
    until: Number.isFinite(until) ? until : 0,
    reason: String(penalty.reason ?? penalty.node_cooldown_reason ?? 'cooldown'),
    nodeType: String(penalty.node_type ?? penalty.nodeType ?? ''),
    permanent:
      Boolean(penalty.permanent ?? penalty.permanent_unschedulable) ||
      (Number.isFinite(until) && until >= PERMANENT_PENALTY_UNTIL_MS),
    updatedAtMs: toMs(penalty.updated_at ?? penalty.created_at ?? penalty.updatedAtMs ?? null),
  }
}

/**
 * Normalize whatever the injected prober returned into the fields the decision
 * reads: `usage.snapshot` (raw primary/secondary windows + `updated_at`) and
 * `quota` (`status_5h` / `status_7d`), both as `queryOpenaiQuota` returns them.
 */
export function extractQuotaSample(result) {
  if (!result || typeof result !== 'object') return { ok: false, reason: 'probe_failed' }
  if (result.ok !== true) return { ok: false, reason: String(result.error || result.code || 'probe_failed') }
  const usage = result.usage && typeof result.usage === 'object' ? result.usage : null
  const data = result.data && typeof result.data === 'object' ? result.data : null
  const snapshot = usage?.snapshot ?? result.snapshot ?? data?.usage?.snapshot ?? null
  const quota = result.quota ?? usage?.quota ?? data?.quota ?? null
  const updatedAtMs = toMs(snapshot?.updated_at ?? result.fetched_at ?? data?.probed_at ?? null)
  return { ok: true, snapshot, quota, updatedAtMs }
}

/**
 * The whole decision rule. Clear only when every one of these holds:
 *   - the probe succeeded and carried a snapshot,
 *   - the snapshot has a parseable `updated_at` strictly newer than the
 *     penalty's first-seen/updated time (never act on a pre-penalty sample),
 *   - `primary_used_percent` and `secondary_used_percent` are both present
 *     and both < 100,
 *   - neither `status_5h` nor `status_7d` says `limited`.
 * Anything else returns `clear: false` with the reason it was left alone.
 */
export function evaluateQuotaCooldownSample({ snapshot, quota, updatedAtMs, penaltySinceMs } = {}) {
  if (!snapshot || typeof snapshot !== 'object') return { clear: false, reason: 'sample_missing' }
  const primary = num(snapshot.primary_used_percent)
  const secondary = num(snapshot.secondary_used_percent)
  if (primary == null || secondary == null) return { clear: false, reason: 'window_missing' }
  if (!Number.isFinite(updatedAtMs)) return { clear: false, reason: 'sample_time_missing' }
  if (Number.isFinite(penaltySinceMs) && updatedAtMs <= penaltySinceMs) return { clear: false, reason: 'sample_stale' }
  if (primary >= 100 || secondary >= 100) return { clear: false, reason: 'window_full' }
  if (String(quota?.status_5h || '') === 'limited' || String(quota?.status_7d || '') === 'limited') {
    return { clear: false, reason: 'window_limited' }
  }
  return { clear: true, reason: 'windows_recovered' }
}

function withTimeout(promise, ms) {
  let timer
  const expired = new Promise((_, reject) => {
    timer = setTimeout(() => reject(Object.assign(new Error('quota probe timed out'), { code: 'probe_timeout' })), ms)
    timer.unref?.()
  })
  return Promise.race([promise, expired]).finally(() => clearTimeout(timer))
}

/**
 * @param {object} opts
 * @param {object} [opts.config] routing `quota_cooldown_revalidation` fragment
 * @param {(nowMs:number)=>Map|Array} opts.listPenalties active node penalties
 * @param {(vmId:string)=>Promise<object>} opts.probeOne read-only Codex usage probe
 * @param {(nodeKey:string, vmId:string, ctx?:{until?:number})=>Promise<unknown>} opts.unrest clears the node cooldown;
 *   must reject when the clear did not happen
 * @param {(vmId:string)=>string} [opts.nodeKey] defaults to `codex_vm:<id>`
 * @param {()=>number} [opts.now]
 * @param {{info?:Function,warn?:Function}} [opts.logger]
 */
export function createQuotaCooldownRevalidationMonitor(opts = {}) {
  let config = normalizeQuotaCooldownRevalidationConfig(opts.config)
  let timer = null
  let inflight = null
  let lastRun = null
  const nowFn = typeof opts.now === 'function' ? opts.now : () => Date.now()
  // node key -> { firstSeenMs, until, lastAttemptMs } for penalties without a timestamp.
  const tracked = new Map()

  const log = (line) => {
    try {
      opts.logger?.info?.(line)
    } catch {}
  }
  const warn = (line) => {
    try {
      opts.logger?.warn?.(line)
    } catch {}
  }
  const nodeKeyOf = (vmId) => {
    try {
      const key = typeof opts.nodeKey === 'function' ? opts.nodeKey(vmId) : `${CODEX_NODE_TYPE}:${vmId}`
      return String(key || '')
    } catch {
      return ''
    }
  }
  const record = (payload) => {
    log(`[quota-cooldown-revalidation] ${JSON.stringify({ event: 'quota_cooldown_revalidation', ...payload })}`)
  }

  const probe = async (vmId) => {
    if (typeof opts.probeOne !== 'function') return { ok: false, reason: 'no_prober' }
    try {
      return await withTimeout(Promise.resolve(opts.probeOne(vmId)), PROBE_TIMEOUT_MS)
    } catch (err) {
      return { ok: false, reason: err?.code === 'probe_timeout' ? 'probe_timeout' : 'probe_failed' }
    }
  }

  const runOnce = async () => {
    if (inflight) return inflight
    inflight = (async () => {
      const started = nowFn()
      const items = []
      const counts = { penalties: 0, quota_penalties: 0, candidates: 0, probed: 0, cleared: 0 }
      const finish = (extra = {}) => {
        lastRun = {
          at: new Date(started).toISOString(),
          duration_ms: nowFn() - started,
          ...counts,
          items,
          ...extra,
        }
        return lastRun
      }
      if (!config.enabled) return finish({ skipped: 'disabled' })
      try {
        const raw = typeof opts.listPenalties === 'function' ? opts.listPenalties(started) : null
        const entries = penaltyEntries(raw)
        counts.penalties = entries.length
        const seen = new Set()
        const candidates = []
        const minAgeMs = config.min_penalty_age_secs * 1000
        const minRemainingMs = config.min_remaining_secs * 1000
        for (const { id, penalty } of entries) {
          const view = penaltyView(id, penalty)
          // Never touch other reasons, permanent bans, or non-Codex nodes
          // (Gemini envs forbid probing by design: `strict_no_probe`).
          if (view.nodeType !== CODEX_NODE_TYPE || view.reason !== QUOTA_REASON || view.permanent) continue
          counts.quota_penalties += 1
          const nodeKey = nodeKeyOf(view.id)
          if (!nodeKey) {
            record({ node_key: null, vm_id: view.id, action: 'skipped', reason: 'node_key_unavailable' })
            items.push({ node_key: null, vm_id: view.id, action: 'skipped', reason: 'node_key_unavailable' })
            continue
          }
          seen.add(nodeKey)
          const prev = tracked.get(nodeKey)
          // A penalty carries no created/updated timestamp: remember when this
          // cooldown was first seen, and treat a changed `until` as a new one
          // (resetting any backoff carried over from an earlier cooldown).
          const samePenalty = Boolean(prev && prev.until === view.until)
          const firstSeenMs = Number.isFinite(view.updatedAtMs)
            ? view.updatedAtMs
            : samePenalty
              ? prev.firstSeenMs
              : started
          tracked.set(nodeKey, {
            firstSeenMs,
            until: view.until,
            lastAttemptMs: samePenalty ? (prev?.lastAttemptMs ?? 0) : 0,
            nextEligibleMs: samePenalty ? (prev?.nextEligibleMs ?? 0) : 0,
          })
          if (view.until - started <= minRemainingMs) {
            record({ node_key: nodeKey, vm_id: view.id, action: 'skipped', reason: 'expiring_soon' })
            items.push({ node_key: nodeKey, vm_id: view.id, action: 'skipped', reason: 'expiring_soon' })
            continue
          }
          if (samePenalty && prev.nextEligibleMs > started) {
            // A recent probe said this window is still full: leave it be for a while.
            continue
          }
          if (started - firstSeenMs < minAgeMs) {
            record({ node_key: nodeKey, vm_id: view.id, action: 'skipped', reason: 'penalty_too_young' })
            items.push({ node_key: nodeKey, vm_id: view.id, action: 'skipped', reason: 'penalty_too_young' })
            continue
          }
          candidates.push({ vmId: view.id, nodeKey, firstSeenMs })
        }
        for (const key of [...tracked.keys()]) {
          if (!seen.has(key)) tracked.delete(key)
        }
        counts.candidates = candidates.length
        // Oldest attempt first, so a slot that keeps failing to revalidate
        // cannot starve the others behind it.
        candidates.sort((a, b) => {
          const la = tracked.get(a.nodeKey)?.lastAttemptMs ?? 0
          const lb = tracked.get(b.nodeKey)?.lastAttemptMs ?? 0
          if (la !== lb) return la - lb
          if (a.firstSeenMs !== b.firstSeenMs) return a.firstSeenMs - b.firstSeenMs
          return a.nodeKey < b.nodeKey ? -1 : a.nodeKey > b.nodeKey ? 1 : 0
        })
        for (const candidate of candidates.slice(0, config.max_per_tick)) {
          const entry = tracked.get(candidate.nodeKey)
          if (entry) entry.lastAttemptMs = started
          counts.probed += 1
          const sample = extractQuotaSample(await probe(candidate.vmId))
          const decision = sample.ok
            ? evaluateQuotaCooldownSample({
                snapshot: sample.snapshot,
                quota: sample.quota,
                updatedAtMs: sample.updatedAtMs,
                penaltySinceMs: candidate.firstSeenMs,
              })
            : { clear: false, reason: sample.reason }
          let action = 'skipped'
          let reason = decision.reason
          if (decision.clear) {
            if (typeof opts.unrest !== 'function') {
              reason = 'no_unrest'
            } else {
              try {
                await opts.unrest(candidate.nodeKey, candidate.vmId, { until: entry?.until })
                action = 'cleared'
                counts.cleared += 1
                tracked.delete(candidate.nodeKey)
              } catch (err) {
                reason = 'unrest_failed'
                warn(`[quota-cooldown-revalidation] unrest(${candidate.nodeKey}) failed: ${err?.message || err}`)
              }
            }
          }
          if (entry && CONCLUSIVE_NEGATIVE.has(reason)) {
            entry.nextEligibleMs = started + config.recheck_backoff_secs * 1000
          }
          record({
            node_key: candidate.nodeKey,
            vm_id: candidate.vmId,
            action,
            reason,
            penalty_since: new Date(candidate.firstSeenMs).toISOString(),
            penalty_until: entry ? new Date(entry.until).toISOString() : null,
            sample_at:
              sample.ok && Number.isFinite(sample.updatedAtMs) ? new Date(sample.updatedAtMs).toISOString() : null,
            primary_used_percent: sample.ok ? num(sample.snapshot?.primary_used_percent) : null,
            secondary_used_percent: sample.ok ? num(sample.snapshot?.secondary_used_percent) : null,
          })
          items.push({ node_key: candidate.nodeKey, vm_id: candidate.vmId, action, reason })
        }
      } catch (err) {
        // A broken tick must never take the server (or the next tick) down.
        warn(`[quota-cooldown-revalidation] tick failed: ${err?.message || err}`)
        return finish({ error: String(err?.message || err) })
      }
      if (counts.quota_penalties > 0) {
        record({ action: 'tick', ...counts })
      }
      return finish()
    })().finally(() => {
      inflight = null
    })
    return inflight
  }

  const stop = () => {
    if (timer) {
      clearInterval(timer)
      timer = null
    }
  }

  const start = ({ immediate = false } = {}) => {
    stop()
    if (!config.enabled) return { started: false, reason: 'disabled' }
    timer = setInterval(() => {
      runOnce().catch(() => {})
    }, config.interval_secs * 1000)
    if (typeof timer.unref === 'function') timer.unref()
    if (immediate) {
      queueMicrotask(() => {
        runOnce().catch(() => {})
      })
    }
    return { started: true, interval_secs: config.interval_secs }
  }

  const setConfig = (next, { restart = true } = {}) => {
    config = normalizeQuotaCooldownRevalidationConfig(next)
    if (restart) start({ immediate: false })
    return config
  }

  return {
    getConfig: () => config,
    setConfig,
    getSnapshot: () => lastRun,
    runOnce,
    start,
    stop,
  }
}

/**
 * Server wiring over the pure monitor: real penalties from the scheduler runtime
 * and an unrest that only removes the penalty it just verified. The usage probe
 * itself is injected (`probeOne`), so this module stays free of runtime imports.
 *
 * Everything is resolved lazily (the scheduler runtime is built after the monitors).
 * A missing runtime simply yields no work; nothing here throws to the caller.
 *
 * @param {object} deps
 * @param {object} [deps.config] routing `quota_cooldown_revalidation` fragment
 * @param {() => object} [deps.getSchedulerRuntime] `SchedulerRuntime`
 * @param {(vmId:string)=>Promise<object>} [deps.probeOne] read-only Codex usage probe
 *   (what `queryOpenaiQuota` returns)
 * @param {{recordLastProbe?:Function}} [deps.accountQuota]
 * @param {(nodeType:string, vmId:string)=>string} [deps.formatNodeKey] defaults to `codex_vm:<id>`
 * @param {() => number} [deps.now]
 * @param {{info?:Function,warn?:Function}} [deps.logger]
 */
export function createCodexQuotaCooldownRevalidation(deps = {}) {
  const {
    config,
    getSchedulerRuntime,
    probeOne,
    accountQuota = null,
    formatNodeKey: formatKey = (type, id) => `${type}:${id}`,
    now,
    logger,
  } = deps
  const nowFn = typeof now === 'function' ? now : () => Date.now()
  const runtimeOf = () => {
    if (typeof getSchedulerRuntime !== 'function') return null
    try {
      return getSchedulerRuntime() || null
    } catch {
      return null
    }
  }
  const listPenalties = (nowMs) => {
    const rt = runtimeOf()
    if (typeof rt?.activeNodePenalties !== 'function') return new Map()
    return rt.activeNodePenalties(nowMs, { nodeTypes: [CODEX_NODE_TYPE] })
  }
  const probe = async (vmId) => {
    if (typeof probeOne !== 'function') return { ok: false, error: 'no_prober' }
    const result = await probeOne(vmId)
    // Record it like any other probe, so the panel shows it and a failure is attributable
    // (same call as the panel's `POST /api/panel/vms/:id/probe`).
    try {
      accountQuota?.recordLastProbe?.(vmId, {
        ok: !!result?.ok,
        source: 'vm-oauth-usage',
        at: result?.fetched_at || new Date(nowFn()).toISOString(),
        ...(result?.ok
          ? {}
          : { error: result?.message || result?.error || 'GPT quota probe failed', status: result?.status || null }),
      })
    } catch {}
    return result
  }
  const unrest = async (nodeKey, vmId, { until: expectedUntil } = {}) => {
    const rt = runtimeOf()
    if (typeof rt?.unrestNode !== 'function') throw new Error('scheduler runtime unavailable')
    // `unrestNode` clears every cooldown a node has, and the probe took up to a minute:
    // re-read first and only proceed while this is still the exact quota penalty we verified
    // (it may have expired, been cleared by an operator, turned into another reason, or been
    // replaced by a fresher quota penalty with a different `until`).
    const current = listPenalties(nowFn()).get(String(vmId))
    if (!current || String(current.reason) !== QUOTA_REASON) {
      throw Object.assign(new Error('penalty changed during probe'), { code: 'penalty_changed' })
    }
    if (Number.isFinite(expectedUntil) && Number(current.until) !== expectedUntil) {
      throw Object.assign(new Error('penalty replaced during probe'), { code: 'penalty_changed' })
    }
    const res = await rt.unrestNode(nodeKey)
    // unrestNode reports a rejected clear in its result instead of throwing.
    if (!res?.unrested) throw Object.assign(new Error('scheduler rejected unrest'), { code: 'unrest_rejected' })
  }
  return createQuotaCooldownRevalidationMonitor({
    config,
    listPenalties,
    probeOne: probe,
    unrest,
    nodeKey: (vmId) => formatKey(CODEX_NODE_TYPE, vmId),
    now,
    logger,
  })
}
