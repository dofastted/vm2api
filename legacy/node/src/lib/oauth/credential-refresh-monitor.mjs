/**
 * Periodic OAuth refresh for every slot that still has a refresh token,
 * including operator 调度关. Inference no longer reaches those workers, so
 * Go Ensure never runs unless Node asks. Fatal refresh is written onto
 * vm.json as refresh_error → evaluateAccount shows 无效凭证.
 */
import { isLocalEgressProxy } from '../vm/egress.mjs'
import { proxyBlockedReason } from '../vm/proxy-policy.mjs'
import { isCodexVm } from '../vm/vm-kind.mjs'
import {
  PROACTIVE_REFRESH_SKEW_MS,
  classifyCredentialRefresh,
  hasCredentialPresence,
  hasRefreshPresence,
  needsRefresh,
} from './oauth-credentials.mjs'

export const DEFAULT_CREDENTIAL_REFRESH = Object.freeze({
  enabled: true,
  interval_sec: 300,
  run_on_start: true,
  concurrency: 3,
  timeout_ms: 60_000,
})

const HARD_DOWN = new Set(['stopped', 'dead', 'error', 'disabled'])

function clampInt(value, min, max, fallback) {
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return fallback
  return Math.min(max, Math.max(min, Math.round(n)))
}

function asBool(value, fallback) {
  if (value == null) return fallback
  if (typeof value === 'boolean') return value
  const s = String(value).trim().toLowerCase()
  if (s === 'true' || s === '1' || s === 'yes' || s === 'on') return true
  if (s === 'false' || s === '0' || s === 'no' || s === 'off') return false
  return fallback
}

export function normalizeCredentialRefreshConfig(raw = {}) {
  const src = raw && typeof raw === 'object' ? raw : {}
  return {
    enabled: asBool(src.enabled, DEFAULT_CREDENTIAL_REFRESH.enabled),
    interval_sec: clampInt(src.interval_sec, 60, 3600, DEFAULT_CREDENTIAL_REFRESH.interval_sec),
    run_on_start: asBool(src.run_on_start, DEFAULT_CREDENTIAL_REFRESH.run_on_start),
    concurrency: clampInt(src.concurrency, 1, 32, DEFAULT_CREDENTIAL_REFRESH.concurrency),
    timeout_ms: clampInt(src.timeout_ms, 10_000, 180_000, DEFAULT_CREDENTIAL_REFRESH.timeout_ms),
  }
}

export function vmHasProxyPath(vm) {
  if (!vm) return false
  if (proxyBlockedReason(vm.proxy)) return false
  if (isLocalEgressProxy(vm.proxy)) return true
  if (vm.proxy_cli_enabled && (vm.proxy?.url || vm.proxy?.host || vm.proxy_id)) return true
  return !!(vm.proxy?.url || (vm.proxy?.host && vm.proxy?.port))
}

export function isCredentialRefreshTarget(vm) {
  if (!vm?.id) return false
  // Codex 槽明确挡在网外：OpenAI 协议 AT TTL=240h、RT 可重复使用且不轮换，
  // 流量随路（rotateIfNeeded）天然覆盖——本网对它只会把 RT 送去 slot-oauth
  // 路径空撞（codex 槽无 kin-worker，必回 credential_required 落脏标）。
  if (isCodexVm(vm)) return false
  if (!hasRefreshPresence(vm.claude) && !vm.has_refresh) return false
  const status = String(vm.status || '').toLowerCase()
  if (HARD_DOWN.has(status)) return false
  if (!vmHasProxyPath(vm)) return false
  return true
}

const REVOKED_ACCESS =
  /access token has been revoked|token has been revoked|token_revoked|invalidated oauth token|oauth_revoked/i

/** Operator hint only. Scheduled Ensure must not auto-force a still-unexpired ticket. */
export function shouldForceRefresh(vm) {
  const probe = vm?.last_probe || vm?.claude?.last_probe || null
  if (!probe || probe.ok === true) return false
  const blob = `${probe.error || ''} ${probe.message || ''}`
  if (!REVOKED_ACCESS.test(blob)) return false
  const probeAt = Date.parse(probe.at || probe.probed_at || '')
  const refreshedAt = Date.parse(vm?.claude?.refreshed_at || vm?.refreshed_at || '')
  if (Number.isFinite(probeAt) && Number.isFinite(refreshedAt) && probeAt < refreshedAt) return false
  return true
}

// Legacy usage parks can auto-close before the normal early refresh window.
export function needsGrantVerification(vm) {
  return (
    (vm?.unschedulable?.reason || vm?.schedule_disabled_reason) === 'oauth_revoked' &&
    !vm?.unschedulable?.detail?.grant_rejected
  )
}

/** Due 15 minutes ahead so the host refresh always beats the in-slot CLI's 5-minute refresh. */
export function needsScheduledRefresh(vm, now = Date.now(), skewMs = PROACTIVE_REFRESH_SKEW_MS) {
  // Older versions persisted transport failures as credential errors. Retry
  // those at the ordinary monitor cadence; actual grant rejection stays parked.
  const errors = [vm?.refresh_error, vm?.claude?.refresh_error].filter(Boolean)
  const legacyPark = needsGrantVerification(vm)
  for (const code of errors) {
    if (legacyPark && code === 'oauth_revoked') continue
    if (classifyCredentialRefresh({ error: { code } }) !== 'retryable') return false
  }
  return legacyPark || needsRefresh(vm?.expires_at || vm?.claude?.expires_at, now, skewMs)
}

/** Parked because the node's worker could not guard refresh retries; only a worker upgrade ends that. */
export function isUpgradeParked(vm) {
  // Only where clearUpgradeRequired can clear it: markVmRefreshError writes claude.refresh_error and nothing
  // writes the top-level field. Looking at both would probe a slot every pass that could never be released.
  return vm?.claude?.refresh_error === 'worker_upgrade_required'
}

/**
 * Local Claude slots whose `.credentials.json` alias must stay a symlink. The CLI
 * saves by write-then-rename, which turns the alias back into a regular file;
 * until it is relinked the CLI and the host each hold their own refresh token.
 */
export function isLocalCredentialLinkTarget(vm) {
  if (!vm?.id || vm.node_id) return false
  if (isCodexVm(vm)) return false
  if (HARD_DOWN.has(String(vm.status || '').toLowerCase())) return false
  return hasCredentialPresence(vm.claude) || hasCredentialPresence(vm)
}

function mapPool(items, concurrency, fn) {
  const out = new Array(items.length)
  let cursor = 0
  const n = Math.max(1, Math.min(Number(concurrency) || 1, items.length || 1))
  async function worker() {
    while (cursor < items.length) {
      const index = cursor++
      out[index] = await fn(items[index], index)
    }
  }
  return Promise.all(Array.from({ length: Math.min(n, items.length || 1) }, () => worker())).then(() => out)
}

export function createCredentialRefreshMonitor(opts = {}) {
  let config = normalizeCredentialRefreshConfig(opts.config)
  let timer = null
  let inflight = null
  let lastRun = null
  const nowFn = opts.now || (() => Date.now())

  const runOnce = async () => {
    if (inflight) return inflight
    inflight = (async () => {
      const started = nowFn()
      const vms = opts.listTargets?.() || []
      // Codex 槽不进本网：OpenAI 的 AT TTL=10 天、RT 不轮换且可重复使用，
      // 流量随路（rotateIfNeeded）天然覆盖；持续保活只会高频暴露 token 端点
      // （风控关联信号，撞封号三铁律）。isCredentialRefreshTarget 的
      // hasRefreshPresence(vm.claude) 门天然把 codex 槽挡在外面。
      const due = vms.filter((vm) => isCredentialRefreshTarget(vm) && needsScheduledRefresh(vm, started))
      const items = []
      if (due.length && typeof opts.refreshOne === 'function') {
        await mapPool(due, config.concurrency, async (vm) => {
          try {
            const result = await opts.refreshOne(vm, config)
            const refreshClass = result?.refresh_class || (result?.ok ? 'already_fresh' : 'failed')
            items.push({
              vm_id: vm.id,
              schedulable: vm.schedulable !== false,
              ok: !!result?.ok,
              refresh_class: refreshClass,
            })
            if (opts.lifecycleTracker) {
              try {
                if (refreshClass === 'refreshed') {
                  opts.lifecycleTracker.onCredentialRefresh?.({
                    slotId: vm.id,
                    provider: 'anthropic',
                    ok: true,
                  })
                } else if (!result?.ok) {
                  opts.lifecycleTracker.onCredentialRefresh?.({
                    slotId: vm.id,
                    provider: 'anthropic',
                    ok: false,
                  })
                  if (refreshClass === 'fatal') {
                    opts.lifecycleTracker.onCredentialEnded?.({
                      slotId: vm.id,
                      provider: 'anthropic',
                      status: 'revoked',
                      reason: result?.error_code || result?.error?.code || 'oauth_revoked',
                    })
                  }
                }
              } catch {}
            }
          } catch (error) {
            items.push({
              vm_id: vm.id,
              schedulable: vm.schedulable !== false,
              ok: false,
              refresh_class: 'retryable',
              error: String(error?.message || error).slice(0, 200),
            })
            try {
              opts.lifecycleTracker?.onCredentialRefresh?.({
                slotId: vm.id,
                provider: 'anthropic',
                ok: false,
              })
            } catch {}
          }
        })
      }
      // Slots parked on an old worker: ask the node whether it has been upgraded. A yes clears the park and
      // the next pass refreshes through the guarded path; nothing is sent to the upstream here.
      const revived = []
      if (typeof opts.reviveOne === 'function') {
        const waiting = vms.filter((vm) => isCredentialRefreshTarget(vm) && isUpgradeParked(vm))
        await mapPool(waiting, config.concurrency, async (vm) => {
          try {
            const result = await opts.reviveOne(vm)
            if (result?.revived) revived.push(vm.id)
          } catch {
            /* probe failed: stay parked, try again next pass */
          }
        })
      }
      const linkFailures = []
      if (opts.ensureLocalLink) {
        // Refresh above relinks the slots it touched; this keeps idle slots on one store too.
        const local = vms.filter(isLocalCredentialLinkTarget)
        await mapPool(local, config.concurrency, async (vm) => {
          try {
            const result = await opts.ensureLocalLink(vm)
            if (!result?.linked) linkFailures.push({ vm_id: vm.id, reason: 'local_credential_link_failed' })
          } catch {
            linkFailures.push({ vm_id: vm.id, reason: 'local_credential_link_failed' })
          }
        })
      }
      if (opts.ensureLink) {
        const running = vms.filter(
          (vm) =>
            vm.node_id &&
            vm.status === 'running' &&
            !isCodexVm(vm) &&
            (hasCredentialPresence(vm.claude) || hasCredentialPresence(vm)),
        )
        await mapPool(running, config.concurrency, async (vm) => {
          try {
            const result = await opts.ensureLink(vm)
            if (!result.linked) linkFailures.push({ vm_id: vm.id, reason: result.reason })
          } catch {
            linkFailures.push({ vm_id: vm.id, reason: 'credential_link_failed' })
          }
        })
      }
      lastRun = {
        at: new Date(nowFn()).toISOString(),
        duration_ms: nowFn() - started,
        due: due.length,
        revived,
        link_failures: linkFailures,
        items,
      }
      return lastRun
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
    }, config.interval_sec * 1000)
    if (typeof timer.unref === 'function') timer.unref()
    if (immediate && config.run_on_start) {
      queueMicrotask(() => {
        runOnce().catch(() => {})
      })
    }
    return { started: true, interval_sec: config.interval_sec, run_on_start: config.run_on_start }
  }

  const setConfig = (next, { restart = true } = {}) => {
    config = normalizeCredentialRefreshConfig(next)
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
