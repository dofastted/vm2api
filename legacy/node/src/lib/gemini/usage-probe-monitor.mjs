/**
 * Periodic & on-demand Gemini `/usage` quota probe monitor.
 *
 * Uses dynamic `setTimeout` scheduling driven by `gemini.pool`:
 *   - `usage_probe_interval_secs` (default 60s; 0 disables auto polling; non-zero 15..3600s)
 *   - `usage_probe_concurrency` (default 2; 1..8)
 *   - `usage_probe_timeout_ms` (default 20_000; 5_000..60_000)
 *   - `usage_probe_account_ids` (default []; empty = all eligible OAuth slots; non-empty = whitelist)
 *
 * Guarantees:
 *   - Single-flight per account (`inFlight` Map shared across timer and manual `probeAccount`)
 *   - Bounded concurrency semaphore
 *   - Exponential backoff on failures for automatic ticks (never hammers dead accounts/proxies)
 *   - Manual `probeAccount(envId)` bypasses whitelist, clears backoff, and runs immediately
 *   - Hot `reconfigure()` applies interval/whitelist/concurrency changes without restart
 */

import { DEFAULT_GEMINI_ROUTING, normalizeGeminiRouting } from './routing-config.mjs'

const BACKOFF_BASE_MS = 30_000
const BACKOFF_MAX_MS = 30 * 60_000
const HARD_DOWN_STATES = new Set(['stopped', 'dead', 'error', 'disabled'])

function runWithAbortTimeout(taskFn, ms) {
  const controller = new AbortController()
  let timer
  const expired = new Promise((_, reject) => {
    timer = setTimeout(() => {
      const err = Object.assign(new Error('gemini usage probe timed out'), { code: 'gemini_usage_probe_timeout' })
      controller.abort(err)
      reject(err)
    }, ms)
    timer.unref?.()
  })
  const task = Promise.resolve().then(() => taskFn(controller.signal))
  // Swallow late rejections (e.g. ABORT_ERR) after timeout has already won the race.
  task.catch(() => {})
  return Promise.race([task, expired]).finally(() => clearTimeout(timer))
}

function readUsageProbePolicy(getPolicy) {
  const raw = typeof getPolicy === 'function' ? getPolicy() : null
  const normalized = normalizeGeminiRouting(raw?.gemini || raw || {})
  const pool = normalized.pool || DEFAULT_GEMINI_ROUTING.pool
  return {
    interval_secs: pool.usage_probe_interval_secs,
    concurrency: pool.usage_probe_concurrency,
    timeout_ms: pool.usage_probe_timeout_ms,
    account_ids: Array.isArray(pool.usage_probe_account_ids) ? [...pool.usage_probe_account_ids] : [],
  }
}

/**
 * Determine whether a Gemini environment is eligible for automatic `/usage` polling.
 * @param {Record<string, any>} env
 * @param {{ accountIds?: string[], ignoreWhitelist?: boolean }} [options]
 */
export function isGeminiUsageProbeTarget(env, { accountIds = [], ignoreWhitelist = false } = {}) {
  if (!env || typeof env !== 'object') return false
  const id = typeof env.id === 'string' ? env.id.trim() : ''
  if (!id) return false
  const authMethod = String(env.auth_method || 'oauth').toLowerCase()
  if (authMethod !== 'oauth') return false
  if (String(env.auth_state || '').toLowerCase() !== 'authorized') return false
  if (env.disabled === true) return false
  if (env.schedulable === false) return false
  if (
    (env.unschedulable && typeof env.unschedulable === 'object' && env.unschedulable.reason) ||
    (typeof env.unschedulable === 'string' && env.unschedulable.trim())
  ) {
    return false
  }
  const status = String(env.status || '').toLowerCase()
  if (status && HARD_DOWN_STATES.has(status)) return false
  if (env.proxy_ready === false) return false
  if (typeof env.proxy_id !== 'string' || !env.proxy_id.trim()) return false
  const eligibility = String(env.eligibility || env.account?.eligibility || '').toLowerCase()
  if (env.account?.ineligible === true || eligibility === 'ineligible' || eligibility === 'verification_required') {
    return false
  }
  if (!ignoreWhitelist && Array.isArray(accountIds) && accountIds.length > 0 && !accountIds.includes(id)) {
    return false
  }
  return true
}

function extractEnvironments(raw) {
  if (Array.isArray(raw)) return raw
  if (Array.isArray(raw?.environments)) return raw.environments
  return []
}

function errorCodeOf(error, fallback = 'gemini_usage_probe_failed') {
  if (typeof error?.code === 'string' && error.code.trim()) return error.code.trim()
  return fallback
}

/**
 * Create the Gemini `/usage` periodic & on-demand probe monitor.
 *
 * @param {{
 *   getPolicy?: () => any,
 *   listEnvironments?: () => Promise<any> | any,
 *   getEnvironment?: (envId: string) => Promise<any> | any,
 *   probeOne?: (env: any, opts: { timeoutMs: number, manual: boolean, reason: string }) => Promise<any>,
 *   hostClient?: { usageProbe: Function, list?: Function, get?: Function },
 *   resolveProxy?: (env: any) => Promise<{ proxyUrl?: string, proxy_url?: string, egressOptions?: any, egress_options?: any } | string | null> | any,
 *   onResult?: (envId: string, result: any, env: any) => void,
 *   logger?: { info?: Function, warn?: Function, debug?: Function },
 *   now?: () => number,
 *   setTimeoutFn?: typeof setTimeout,
 *   clearTimeoutFn?: typeof clearTimeout,
 * }} [deps]
 */
export function createGeminiUsageProbeMonitor(deps = {}) {
  const nowFn = typeof deps.now === 'function' ? deps.now : () => Date.now()
  const scheduleTimeout = typeof deps.setTimeoutFn === 'function' ? deps.setTimeoutFn : setTimeout
  const cancelTimeout = typeof deps.clearTimeoutFn === 'function' ? deps.clearTimeoutFn : clearTimeout

  let started = false
  let timer = null
  let nextRunAtMs = null
  let activeRun = null
  let lastRun = null
  let activeWorkers = 0

  /** @type {Map<string, Promise<any>>} */
  const inFlight = new Map()
  /** @type {Map<string, { failures: number, until: number, last_error: string | null }>} */
  const backoff = new Map()
  /** @type {Array<() => void>} */
  const waitQueue = []

  const currentPolicy = () => readUsageProbePolicy(deps.getPolicy)

  const acquireWorker = () => {
    const { concurrency } = currentPolicy()
    if (activeWorkers < concurrency) {
      activeWorkers += 1
      return Promise.resolve()
    }
    return new Promise((resolve) => {
      waitQueue.push(() => {
        activeWorkers += 1
        resolve()
      })
    })
  }

  const releaseWorker = () => {
    activeWorkers = Math.max(0, activeWorkers - 1)
    const { concurrency } = currentPolicy()
    while (activeWorkers < concurrency && waitQueue.length > 0) {
      const next = waitQueue.shift()
      next()
    }
  }

  const fetchEnvironments = async () => {
    if (typeof deps.listEnvironments === 'function') {
      return extractEnvironments(await deps.listEnvironments())
    }
    if (typeof deps.hostClient?.list === 'function') {
      return extractEnvironments(await deps.hostClient.list())
    }
    return []
  }

  const resolveEnvById = async (envId) => {
    if (typeof deps.getEnvironment === 'function') {
      const env = await deps.getEnvironment(envId)
      if (env) return env
    }
    const envs = await fetchEnvironments()
    const match = envs.find((item) => item?.id === envId)
    if (match) return match
    if (typeof deps.hostClient?.get === 'function') {
      return (await deps.hostClient.get(envId)) || null
    }
    return null
  }

  const executeProbe = async (env, { timeoutMs, manual, reason, signal }) => {
    if (typeof deps.probeOne === 'function') {
      return await deps.probeOne(env, { timeoutMs, manual, reason, signal })
    }
    if (typeof deps.hostClient?.usageProbe === 'function') {
      let proxyUrl
      let egressOptions
      if (typeof deps.resolveProxy === 'function') {
        const resolved = await deps.resolveProxy(env)
        if (typeof resolved === 'string') {
          proxyUrl = resolved
        } else if (resolved && typeof resolved === 'object') {
          proxyUrl = resolved.proxyUrl || resolved.proxy_url
          egressOptions = resolved.egressOptions || resolved.egress_options
        }
      }
      return await deps.hostClient.usageProbe(env.id, {
        ...(proxyUrl ? { proxyUrl } : {}),
        ...(egressOptions ? { egressOptions } : {}),
        timeoutMs,
        ...(signal ? { signal } : {}),
      })
    }
    throw Object.assign(new Error('no usage prober configured'), { code: 'gemini_usage_prober_missing' })
  }

  const recordFailureBackoff = (id, errorCode) => {
    const prev = backoff.get(id)
    const failures = (prev?.failures || 0) + 1
    const delayMs = Math.min(BACKOFF_MAX_MS, BACKOFF_BASE_MS * 2 ** (failures - 1))
    const until = nowFn() + delayMs
    backoff.set(id, { failures, until, last_error: errorCode })
    return { failures, until }
  }

  const runSingleProbe = (env, { manual = false, reason = manual ? 'manual' : 'scheduled', timeoutMs = null } = {}) => {
    const id = env?.id
    if (!id) {
      return Promise.resolve({
        id: null,
        ok: false,
        reason,
        error: 'gemini_invalid_environment_id',
      })
    }
    if (inFlight.has(id)) {
      return inFlight.get(id)
    }
    if (manual) {
      backoff.delete(id)
    } else {
      const parked = backoff.get(id)
      if (parked && parked.until > nowFn()) {
        return Promise.resolve({
          id,
          ok: false,
          skipped: true,
          reason: 'backoff',
          backoff_until: new Date(parked.until).toISOString(),
          failures: parked.failures,
          error: parked.last_error,
        })
      }
    }

    const policy = currentPolicy()
    const effectiveTimeoutMs =
      Number.isFinite(Number(timeoutMs)) && Number(timeoutMs) > 0 ? Math.round(Number(timeoutMs)) : policy.timeout_ms

    const promise = (async () => {
      await acquireWorker()
      const startedAt = nowFn()
      try {
        const raw = await runWithAbortTimeout(
          (signal) => executeProbe(env, { timeoutMs: effectiveTimeoutMs, manual, reason, signal }),
          effectiveTimeoutMs,
        )
        const ok = raw?.ok !== false
        if (ok) {
          backoff.delete(id)
          const outcome = {
            id,
            ok: true,
            manual,
            reason,
            duration_ms: nowFn() - startedAt,
            data: raw,
          }
          if (typeof deps.onResult === 'function') {
            try {
              deps.onResult(id, outcome, env)
            } catch (err) {
              deps.logger?.warn?.(`[gemini-usage-probe] onResult failed for ${id}: ${err?.message || err}`)
            }
          }
          return outcome
        }
        const errCode = errorCodeOf(raw?.error || raw, 'gemini_usage_probe_failed')
        const state = recordFailureBackoff(id, errCode)
        const outcome = {
          id,
          ok: false,
          manual,
          reason,
          duration_ms: nowFn() - startedAt,
          error: errCode,
          failures: state.failures,
          backoff_until: new Date(state.until).toISOString(),
          ...(typeof raw?.stage === 'string' && raw.stage ? { stage: raw.stage } : {}),
          data: raw,
        }
        if (typeof deps.onResult === 'function') {
          try {
            deps.onResult(id, outcome, env)
          } catch (err) {
            deps.logger?.warn?.(`[gemini-usage-probe] onResult failed for ${id}: ${err?.message || err}`)
          }
        }
        return outcome
      } catch (error) {
        const errCode = errorCodeOf(error)
        const state = recordFailureBackoff(id, errCode)
        const outcome = {
          id,
          ok: false,
          manual,
          reason,
          duration_ms: nowFn() - startedAt,
          error: errCode,
          failures: state.failures,
          backoff_until: new Date(state.until).toISOString(),
          ...(typeof error?.stage === 'string' && error.stage ? { stage: error.stage } : {}),
        }
        if (typeof deps.onResult === 'function') {
          try {
            deps.onResult(id, outcome, env)
          } catch (err) {
            deps.logger?.warn?.(`[gemini-usage-probe] onResult failed for ${id}: ${err?.message || err}`)
          }
        }
        return outcome
      } finally {
        releaseWorker()
      }
    })().finally(() => {
      inFlight.delete(id)
    })

    inFlight.set(id, promise)
    return promise
  }

  const clearTimer = () => {
    if (timer != null) {
      cancelTimeout(timer)
      timer = null
    }
    nextRunAtMs = null
  }

  const scheduleNext = () => {
    clearTimer()
    if (!started) return
    const { interval_secs } = currentPolicy()
    if (!interval_secs || interval_secs <= 0) return
    const delayMs = interval_secs * 1000
    nextRunAtMs = nowFn() + delayMs
    timer = scheduleTimeout(() => {
      timer = null
      nextRunAtMs = null
      runNow({ reason: 'scheduled' })
        .catch((err) => {
          deps.logger?.warn?.(`[gemini-usage-probe] scheduled run failed: ${err?.message || err}`)
        })
        .finally(() => {
          if (started) scheduleNext()
        })
    }, delayMs)
    timer?.unref?.()
  }

  const runNow = async (opts = {}) => {
    if (activeRun) return activeRun
    const reason = opts.reason || 'manual_batch'
    const manual = opts.manual === true
    activeRun = (async () => {
      const startedAt = nowFn()
      const policy = currentPolicy()
      const accountIds = Array.isArray(opts.accountIds) ? opts.accountIds : policy.account_ids
      const allEnvs = await fetchEnvironments()
      const allIds = new Set(allEnvs.map((e) => e?.id).filter(Boolean))
      for (const [id, entry] of backoff) {
        if (!allIds.has(id) && (!entry || entry.until <= startedAt)) {
          backoff.delete(id)
        }
      }
      const targets = allEnvs.filter((env) =>
        isGeminiUsageProbeTarget(env, {
          accountIds,
          ignoreWhitelist: opts.ignoreWhitelist === true,
        }),
      )
      const items = await Promise.all(
        targets.map((env) =>
          runSingleProbe(env, {
            manual,
            reason,
            timeoutMs: opts.timeoutMs ?? policy.timeout_ms,
          }),
        ),
      )
      const summary = {
        at: new Date(nowFn()).toISOString(),
        reason,
        duration_ms: nowFn() - startedAt,
        total_targets: targets.length,
        probed: items.filter((item) => !item.skipped).length,
        succeeded: items.filter((item) => item.ok).length,
        failed: items.filter((item) => !item.ok && !item.skipped).length,
        skipped: items.filter((item) => item.skipped).length,
        items,
      }
      lastRun = summary
      return summary
    })().finally(() => {
      activeRun = null
    })
    return activeRun
  }

  const probeAccount = (envId, opts = {}) => {
    const id = typeof envId === 'string' ? envId.trim() : ''
    if (!id) {
      return Promise.resolve({
        id: null,
        ok: false,
        manual: true,
        reason: 'manual',
        error: 'gemini_invalid_environment_id',
      })
    }
    if (inFlight.has(id)) {
      return inFlight.get(id)
    }
    if (opts.env) {
      return runSingleProbe(opts.env, {
        manual: opts.force !== false,
        reason: opts.reason || 'manual',
        timeoutMs: opts.timeoutMs ?? null,
      })
    }
    // Register in-flight immediately so concurrent manual/scheduled calls share lookup + execution.
    const manual = opts.force !== false
    const reason = opts.reason || 'manual'
    if (manual) backoff.delete(id)
    const pending = (async () => {
      let env
      try {
        env = await resolveEnvById(id)
      } catch (error) {
        return {
          id,
          ok: false,
          manual,
          reason,
          ...(typeof error?.stage === 'string' && error.stage ? { stage: error.stage } : {}),
          error: errorCodeOf(error, 'gemini_environment_not_found'),
        }
      }
      if (!env) {
        return { id, ok: false, manual, reason, error: 'gemini_environment_not_found' }
      }
      const policy = currentPolicy()
      const effectiveTimeoutMs =
        Number.isFinite(Number(opts.timeoutMs)) && Number(opts.timeoutMs) > 0
          ? Math.round(Number(opts.timeoutMs))
          : policy.timeout_ms
      await acquireWorker()
      const startedAt = nowFn()
      try {
        const raw = await runWithAbortTimeout(
          (signal) => executeProbe(env, { timeoutMs: effectiveTimeoutMs, manual, reason, signal }),
          effectiveTimeoutMs,
        )
        const ok = raw?.ok !== false
        if (ok) {
          backoff.delete(id)
          const outcome = { id, ok: true, manual, reason, duration_ms: nowFn() - startedAt, data: raw }
          if (typeof deps.onResult === 'function') {
            try {
              deps.onResult(id, outcome, env)
            } catch (err) {
              deps.logger?.warn?.(`[gemini-usage-probe] onResult failed for ${id}: ${err?.message || err}`)
            }
          }
          return outcome
        }
        const errCode = errorCodeOf(raw?.error || raw, 'gemini_usage_probe_failed')
        const state = recordFailureBackoff(id, errCode)
        const outcome = {
          id,
          ok: false,
          manual,
          reason,
          duration_ms: nowFn() - startedAt,
          error: errCode,
          failures: state.failures,
          backoff_until: new Date(state.until).toISOString(),
          ...(typeof raw?.stage === 'string' && raw.stage ? { stage: raw.stage } : {}),
          data: raw,
        }
        if (typeof deps.onResult === 'function') {
          try {
            deps.onResult(id, outcome, env)
          } catch (err) {
            deps.logger?.warn?.(`[gemini-usage-probe] onResult failed for ${id}: ${err?.message || err}`)
          }
        }
        return outcome
      } catch (error) {
        const errCode = errorCodeOf(error)
        const state = recordFailureBackoff(id, errCode)
        const outcome = {
          id,
          ok: false,
          manual,
          reason,
          duration_ms: nowFn() - startedAt,
          error: errCode,
          failures: state.failures,
          backoff_until: new Date(state.until).toISOString(),
          ...(typeof error?.stage === 'string' && error.stage ? { stage: error.stage } : {}),
        }
        if (typeof deps.onResult === 'function') {
          try {
            deps.onResult(id, outcome, env)
          } catch (err) {
            deps.logger?.warn?.(`[gemini-usage-probe] onResult failed for ${id}: ${err?.message || err}`)
          }
        }
        return outcome
      } finally {
        releaseWorker()
      }
    })().finally(() => {
      if (inFlight.get(id) === pending) inFlight.delete(id)
    })
    inFlight.set(id, pending)
    return pending
  }

  const start = ({ immediate = false } = {}) => {
    started = true
    const policy = currentPolicy()
    if (!policy.interval_secs || policy.interval_secs <= 0) {
      clearTimer()
      return { started: true, polling: false, interval_secs: 0 }
    }
    if (immediate) {
      clearTimer()
      queueMicrotask(() => {
        if (!started) return
        runNow({ reason: 'startup' })
          .catch((err) => {
            deps.logger?.warn?.(`[gemini-usage-probe] startup run failed: ${err?.message || err}`)
          })
          .finally(() => {
            if (started) scheduleNext()
          })
      })
    } else {
      scheduleNext()
    }
    return {
      started: true,
      polling: true,
      interval_secs: policy.interval_secs,
      concurrency: policy.concurrency,
      timeout_ms: policy.timeout_ms,
      account_ids: policy.account_ids,
    }
  }

  const stop = () => {
    started = false
    clearTimer()
  }

  const reconfigure = () => {
    const policy = currentPolicy()
    if (started) {
      if (policy.interval_secs > 0) {
        scheduleNext()
      } else {
        clearTimer()
      }
    }
    return {
      started,
      polling: started && policy.interval_secs > 0,
      ...policy,
    }
  }

  const getStatus = () => {
    const policy = currentPolicy()
    const now = nowFn()
    const activeBackoffs = []
    for (const [id, entry] of backoff) {
      if (entry && entry.until > now) {
        activeBackoffs.push({
          id,
          failures: entry.failures,
          until: new Date(entry.until).toISOString(),
          last_error: entry.last_error,
        })
      }
    }
    return {
      started,
      polling: started && policy.interval_secs > 0,
      running: activeRun !== null || inFlight.size > 0,
      active_workers: activeWorkers,
      in_flight_ids: [...inFlight.keys()],
      interval_secs: policy.interval_secs,
      concurrency: policy.concurrency,
      timeout_ms: policy.timeout_ms,
      account_ids: policy.account_ids,
      next_run_at: nextRunAtMs != null ? new Date(nextRunAtMs).toISOString() : null,
      last_run: lastRun,
      backoff_count: activeBackoffs.length,
      backoff: activeBackoffs,
    }
  }

  return {
    start,
    stop,
    reconfigure,
    probeAccount,
    runNow,
    getStatus,
  }
}
