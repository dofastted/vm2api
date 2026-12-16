/**
 * Graceful shutdown and connection draining coordinator (Issue #376).
 *
 * Sequence on SIGTERM / SIGINT:
 * 1. Mark status as shutting down (isShuttingDown() === true).
 * 2. Stop accepting new connections (server.close()).
 * 3. Health check endpoints (/health, /healthz) immediately degrade to 503 shutting_down.
 * 4. Stop incoming background pollers/schedulers (beforeDrain).
 * 5. Wait for active in-flight requests to complete up to drainTimeoutMs.
 * 6. If timeout is reached, force-close remaining connections.
 * 7. Run teardown: stop cluster relays, watchers, flush & close database (afterDrain).
 * 8. Exit process.
 */

const DEFAULT_DRAIN_TIMEOUT_MS = 25_000
// Rust NodeSupervisor::shutdown() waits 10s between SIGTERM and SIGKILL (handover.rs).
// Default embedded drain to 5s so two-phase afterDrain cleanup always finishes before SIGKILL.
const EMBEDDED_DRAIN_TIMEOUT_MS = 5_000
const DEFAULT_SHUTDOWN_TASK_TIMEOUT_MS = 2_500

export function resolveDrainTimeoutMs(env = process.env) {
  const raw = env?.KIN_SHUTDOWN_DRAIN_TIMEOUT_MS
  if (raw !== undefined && raw !== null && String(raw).trim() !== '') {
    const parsed = Number(raw)
    if (Number.isFinite(parsed) && parsed > 0) return parsed
  }
  return env?.KIN_GATEWAY_EMBEDDED === '1' ? EMBEDDED_DRAIN_TIMEOUT_MS : DEFAULT_DRAIN_TIMEOUT_MS
}

function parseRustDataplanePlatforms(env = process.env) {
  const mode = String(env?.KIN_RUST_DATAPLANE_MODE || '')
    .trim()
    .toLowerCase()
  const platformsRaw = String(env?.KIN_RUST_DATAPLANE_PLATFORMS || '')
    .trim()
    .toLowerCase()

  if (!platformsRaw) {
    if (mode === 'all' || mode === '*') {
      return { anthropic: true, codex: true, gemini: true, api: true }
    }
    if (mode === 'anthropic') {
      return { anthropic: true, codex: false, gemini: false, api: true }
    }
    return { anthropic: false, codex: false, gemini: false, api: false }
  }

  if (platformsRaw === 'off' || platformsRaw === 'none' || platformsRaw === '0' || platformsRaw === 'false') {
    return { anthropic: false, codex: false, gemini: false, api: false }
  }
  if (platformsRaw === 'all' || platformsRaw === '*') {
    return { anthropic: true, codex: true, gemini: true, api: true }
  }

  const out = { anthropic: false, codex: false, gemini: false, api: false }
  for (const tok of platformsRaw.split(',')) {
    switch (tok.trim()) {
      case 'all':
      case '*':
        return { anthropic: true, codex: true, gemini: true, api: true }
      case 'anthropic':
      case 'claude':
      case 'cc':
        out.anthropic = true
        break
      case 'codex':
      case 'openai':
        out.codex = true
        break
      case 'gemini':
      case 'google':
        out.gemini = true
        break
      case 'api':
      case 'api_direct':
      case 'direct':
        out.api = true
        break
      default:
        break
    }
  }
  return out
}

export function resolveEmbeddedControlPlanePolicy(env = process.env) {
  const embedded = env?.KIN_GATEWAY_EMBEDDED === '1'
  const rustPlatforms = parseRustDataplanePlatforms(env)
  const allPlatformsOwned = rustPlatforms.anthropic && rustPlatforms.codex && rustPlatforms.gemini && rustPlatforms.api
  const forceApiKernel =
    env?.KIN_FORCE_API_KERNEL === '1' || env?.KIN_API_KERNEL_FORCE === '1' || env?.KIN_API_KERNEL_ENABLED === '1'
  const forceRedactionPrewarm = env?.KIN_FORCE_REDACTION_PREWARM === '1' || env?.KIN_REDACT_FORCE === '1'
  return {
    embedded,
    rustPlatforms,
    rustOwnsUsageQueue: embedded && allPlatformsOwned,
    skipApiKernelBoot: embedded && rustPlatforms.api && !forceApiKernel,
    skipRedactionPrewarm: embedded && allPlatformsOwned && !forceRedactionPrewarm,
  }
}

export async function runBoundedShutdownPhase(
  tasks,
  { timeoutMs = DEFAULT_SHUTDOWN_TASK_TIMEOUT_MS, logger = console, phase = 'shutdown' } = {},
) {
  const list = Array.isArray(tasks) ? tasks.filter((t) => t && typeof t.fn === 'function') : []
  const settled = await Promise.allSettled(
    list.map(async (task) => {
      const name = String(task.name || 'task')
      const rawLimit = task.timeoutMs ?? timeoutMs
      const limit = Number.isFinite(Number(rawLimit)) && Number(rawLimit) > 0 ? Number(rawLimit) : timeoutMs
      let timer
      let timedOut = false
      try {
        await Promise.race([
          Promise.resolve().then(() => task.fn()),
          new Promise((_, reject) => {
            timer = setTimeout(() => {
              timedOut = true
              reject(new Error(`timed out after ${limit}ms`))
            }, limit)
          }),
        ])
        return { name, status: 'ok' }
      } catch (err) {
        const msg = err?.message || String(err)
        logger.warn(`[${phase}] ${name} ${timedOut ? 'timed out' : 'failed'}:`, msg)
        return { name, status: timedOut ? 'timeout' : 'error', error: msg }
      } finally {
        clearTimeout(timer)
      }
    }),
  )
  return settled.map((r) => (r.status === 'fulfilled' ? r.value : { name: 'unknown', status: 'error' }))
}

export function createGracefulShutdown({
  server: initialServer = null,
  drainTimeoutMs = resolveDrainTimeoutMs(),
  logger = console,
  exit = (code) => process.exit(code),
  beforeDrain,
  afterDrain,
} = {}) {
  let server = initialServer
  let shuttingDown = false
  let shutdownPromise = null
  const activeRequests = new Set()
  let drainResolve = null

  function setServer(srv) {
    server = srv
  }

  function isShuttingDown() {
    return shuttingDown
  }

  function trackRequest(_req, res) {
    if (shuttingDown) {
      return false
    }
    activeRequests.add(res)
    const cleanup = () => {
      if (activeRequests.delete(res)) {
        if (shuttingDown && activeRequests.size === 0 && drainResolve) {
          drainResolve()
        }
      }
    }
    res.once('finish', cleanup)
    res.once('close', cleanup)
    return true
  }

  function getActiveCount() {
    return activeRequests.size
  }

  function shutdown(signal = 'SIGTERM') {
    if (shutdownPromise) return shutdownPromise

    shutdownPromise = (async () => {
      shuttingDown = true
      logger.log(`[shutdown] ${signal} — closing; active in-flight requests: ${activeRequests.size}`)

      // 1. Stop accepting new connections
      try {
        server?.close?.(() => {})
      } catch (err) {
        logger.warn('[shutdown] error closing server listener:', err?.message || err)
      }

      // 2. Stop incoming background pollers and schedulers
      if (typeof beforeDrain === 'function') {
        try {
          await beforeDrain(signal)
        } catch (err) {
          logger.warn('[shutdown] error in beforeDrain:', err?.message || err)
        }
      }

      // 3. Wait for in-flight requests to drain
      if (activeRequests.size > 0) {
        logger.log(`[shutdown] waiting up to ${drainTimeoutMs}ms for ${activeRequests.size} request(s) to drain...`)
        let timer
        const timeoutPromise = new Promise((resolve) => {
          // Keep the timer referenced so await Promise.race(...) stays alive in
          // isolated unit tests and bare event loops until drain or timeout.
          timer = setTimeout(resolve, drainTimeoutMs)
        })
        const drainPromise = new Promise((resolve) => {
          drainResolve = resolve
          if (activeRequests.size === 0) resolve()
        })

        await Promise.race([drainPromise, timeoutPromise])
        clearTimeout(timer)

        if (activeRequests.size > 0) {
          logger.warn(`[shutdown] drain timeout reached; force-closing ${activeRequests.size} remaining request(s)`)
          try {
            server?.closeAllConnections?.()
          } catch {}
          for (const res of activeRequests) {
            try {
              res.destroy()
            } catch {}
          }
          activeRequests.clear()
        } else {
          logger.log('[shutdown] all in-flight requests drained successfully')
        }
      }

      // 4. Run teardown (cluster relays, database close, watchers)
      if (typeof afterDrain === 'function') {
        try {
          await afterDrain(signal)
        } catch (err) {
          logger.warn('[shutdown] error in afterDrain:', err?.message || err)
        }
      }

      logger.log(`[shutdown] ${signal} — graceful shutdown complete`)
      exit(0)
    })()

    return shutdownPromise
  }

  return {
    isShuttingDown,
    trackRequest,
    getActiveCount,
    setServer,
    shutdown,
  }
}
