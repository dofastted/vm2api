import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { EventEmitter } from 'node:events'
import path from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  buildGeminiFailureReport,
  classifyGeminiFailure,
  isGeminiMaintenanceRecoveryFailure,
  shouldTripGeminiCircuit,
} from '../../src/lib/gemini/error-policy.mjs'
import { createGeminiScheduler } from '../../src/lib/gemini/scheduler.mjs'

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../..')

function makeEnv(id = 'gemini-aabbccddeeff001122334455') {
  return {
    id,
    name: 'test-env',
    proxy_id: 'px-1',
    auth_method: 'oauth',
    auth_state: 'authorized',
    runtime_ready: true,
    billing_ready: true,
    models_discovered: true,
    models: ['gemini-3.8-flash-medium'],
    call_models: ['gemini-3.8-flash-medium'],
    max_concurrency: 4,
    account: { email: 'u@example.com' },
  }
}

function makeFakeSchedulerRuntime(envId) {
  const releases = []
  let leaseSeq = 0
  return {
    releases,
    async acquireNode() {
      leaseSeq += 1
      return {
        lease_id: `lease-${leaseSeq}`,
        resolved_pool_id: 'gemini',
        selected_node: { node_id: envId, node_key: `gemini_env:${envId}` },
        explain: null,
      }
    },
    async commitLease() {},
    async releaseLease(leaseId, payload) {
      releases.push({ leaseId, payload })
    },
    async switchNode() {
      throw new Error('switchNode must not be called during single-account maintenance wait')
    },
  }
}

function makeJsonResponse(statusCode, obj) {
  const res = new EventEmitter()
  res.statusCode = statusCode
  res.headers = { 'content-type': 'application/json' }
  res.readableEnded = false
  res.destroy = () => {}
  res[Symbol.asyncIterator] = async function* () {
    yield Buffer.from(JSON.stringify(obj), 'utf8')
    res.readableEnded = true
  }
  return res
}

function makeSseResponse(frames, { errorAfterFrames = null } = {}) {
  const res = new EventEmitter()
  res.statusCode = 200
  res.headers = { 'content-type': 'text/event-stream; charset=utf-8' }
  res.readableEnded = false
  res.destroy = () => {
    res.readableEnded = true
  }
  res[Symbol.asyncIterator] = async function* () {
    for (const frame of frames) {
      yield Buffer.from(frame, 'utf8')
    }
    if (errorAfterFrames) {
      throw errorAfterFrames
    }
    res.readableEnded = true
  }
  return res
}

const VALID_SSE_FRAMES = [
  `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [{ text: 'hello' }] } }] })}\n\n`,
  `data: ${JSON.stringify({ candidates: [{ content: { role: 'model', parts: [] }, finishReason: 'STOP' }] })}\n\n`,
]

test('error-policy classifies gemini_maintenance_draining with zero circuit/cooldown/health penalty', () => {
  const err = Object.assign(new Error('draining'), {
    status: 503,
    code: 'gemini_maintenance_draining',
    maintenanceDraining: true,
    localError: true,
  })
  assert.equal(isGeminiMaintenanceRecoveryFailure(err), true)
  const preCommit = classifyGeminiFailure(err, { committed: false })
  assert.equal(preCommit.action, 'continue')
  assert.equal(preCommit.circuit, false)
  assert.equal(preCommit.cooldownUntil, null)
  assert.equal(preCommit.exemptAccountHealth, true)
  assert.equal(preCommit.exemptAttemptError, true)
  assert.equal(preCommit.schedulerErrorClass, 'kernel_busy')
  assert.equal(shouldTripGeminiCircuit(err, preCommit), false)

  const report = buildGeminiFailureReport(err, 503, preCommit)
  assert.equal(report.error_class, 'kernel_busy')
  assert.equal(report.retry_after_sec, undefined)
  assert.equal(report.cooldown_scope, undefined)

  // Post-TTFB (committed: true) MUST never retry.
  const postCommit = classifyGeminiFailure(err, { committed: true })
  assert.equal(postCommit.action, 'stop')
  assert.equal(postCommit.retrySameAccount, false)
  assert.equal(postCommit.circuit, false)
})

test('scheduler waits across pre-TTFB maintenance drain + socket restart and replays cleanly with zero health pollution', async () => {
  const env = makeEnv()
  const rt = makeFakeSchedulerRuntime(env.id)
  const attemptErrors = []
  const unschedulable = []
  let inferCalls = 0
  let invalidated = 0

  const scheduler = createGeminiScheduler({
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: [env] }
      if (op === 'get') return env
      if (op === 'infer-cancel') return { cancelled: true }
      return {}
    },
    callHostStream: async () => {
      inferCalls += 1
      if (inferCalls === 1) {
        return makeJsonResponse(503, {
          code: 'gemini_maintenance_draining',
          message: 'Gemini host is draining for maintenance; retry shortly.',
        })
      }
      if (inferCalls === 2) {
        throw Object.assign(new Error('socket restarting'), {
          code: 'gemini_host_socket_refused',
          rawSocketCode: 'ECONNREFUSED',
          status: 503,
        })
      }
      return makeSseResponse(VALID_SSE_FRAMES)
    },
    resolveProxy: () => 'http://127.0.0.1:8080',
    schedulerRuntime: rt,
    directClient: {
      resolveTarget: async () => null,
      invalidate: () => {
        invalidated += 1
      },
      close: () => {},
    },
    slotPrefs: {
      get: () => ({}),
      markUnschedulable: (...args) => unschedulable.push(args),
    },
    lifecycleTracker: {
      recordAttemptError: (e) => attemptErrors.push(e),
    },
    maintenanceRetryWindowMs: 2000,
    maintenanceRetryDelaysMs: [10, 15, 20],
  })

  const chunks = []
  const result = await scheduler.stream({
    model: 'gemini-3.8-flash-medium',
    geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
    requestId: 'req-maint-pre-ttfb',
    onEvent: (event) => {
      if (event?.kind === 'text') chunks.push(event.text)
    },
  })

  assert.equal(inferCalls, 3)
  assert.ok(invalidated >= 2)
  assert.deepEqual(chunks, ['hello'])
  assert.equal(result.text, 'hello')
  assert.equal(attemptErrors.length, 0, 'maintenance retries must not record account attempt errors')
  assert.equal(unschedulable.length, 0, 'maintenance retries must not mark account unschedulable')
  // Every intermediate release during maintenance wait must be 'aborted', final release 'ok'.
  assert.equal(rt.releases.length, 3)
  assert.equal(rt.releases[0].payload.outcome, 'aborted')
  assert.equal(rt.releases[1].payload.outcome, 'aborted')
  assert.equal(rt.releases[2].payload.outcome, 'ok')
})

test('scheduler NEVER retries after first byte is committed (post-TTFB) and still avoids health pollution', async () => {
  const env = makeEnv()
  const rt = makeFakeSchedulerRuntime(env.id)
  const attemptErrors = []
  let inferCalls = 0

  const scheduler = createGeminiScheduler({
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: [env] }
      if (op === 'get') return env
      if (op === 'infer-cancel') return { cancelled: true }
      return {}
    },
    callHostStream: async () => {
      inferCalls += 1
      const midStreamDrain = Object.assign(new Error('maintenance interrupted mid-stream'), {
        code: 'gemini_maintenance_draining',
        maintenanceDraining: true,
        status: 503,
      })
      return makeSseResponse([VALID_SSE_FRAMES[0]], { errorAfterFrames: midStreamDrain })
    },
    resolveProxy: () => 'http://127.0.0.1:8080',
    schedulerRuntime: rt,
    directClient: {
      resolveTarget: async () => null,
      invalidate: () => {},
      close: () => {},
    },
    lifecycleTracker: {
      recordAttemptError: (e) => attemptErrors.push(e),
    },
    maintenanceRetryWindowMs: 2000,
    maintenanceRetryDelaysMs: [10, 15],
  })

  const emitted = []
  await assert.rejects(
    scheduler.stream({
      model: 'gemini-3.8-flash-medium',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      requestId: 'req-maint-post-ttfb',
      onEvent: (event, markCommitted) => {
        if (event?.kind === 'text') {
          emitted.push(event.text)
          markCommitted()
        }
      },
    }),
    { code: 'gemini_maintenance_draining' },
  )

  assert.equal(emitted.length, 1)
  assert.equal(inferCalls, 1, 'post-TTFB stream interrupted by maintenance MUST NOT retry')
  assert.equal(attemptErrors.length, 0)
  assert.equal(rt.releases.length, 1)
  assert.equal(rt.releases[0].payload.outcome, 'aborted')
})

test('scheduler aborts maintenance wait immediately on client disconnect without stalling', async () => {
  const env = makeEnv()
  const rt = makeFakeSchedulerRuntime(env.id)
  const controller = new AbortController()
  let inferCalls = 0

  const scheduler = createGeminiScheduler({
    callHost: async (op) => {
      if (op === 'list') return { payload_state: 'installed', environments: [env] }
      if (op === 'get') return env
      return {}
    },
    callHostStream: async () => {
      inferCalls += 1
      setTimeout(() => controller.abort(), 30)
      return makeJsonResponse(503, { code: 'gemini_maintenance_draining' })
    },
    resolveProxy: () => 'http://127.0.0.1:8080',
    schedulerRuntime: rt,
    directClient: {
      resolveTarget: async () => null,
      invalidate: () => {},
      close: () => {},
    },
    maintenanceRetryWindowMs: 18_000,
    maintenanceRetryDelaysMs: [5000],
  })

  const startedAt = Date.now()
  await assert.rejects(
    scheduler.stream({
      model: 'gemini-3.8-flash-medium',
      geminiBody: { contents: [{ role: 'user', parts: [{ text: 'hi' }] }] },
      requestId: 'req-maint-abort',
      signal: controller.signal,
    }),
    (err) => err?.name === 'AbortError' || err?.code === 'ABORT_ERR',
  )
  const elapsedMs = Date.now() - startedAt
  assert.equal(inferCalls, 1)
  assert.ok(elapsedMs < 1000, `expected immediate cancel, took ${elapsedMs}ms`)
  assert.equal(rt.releases.length, 1)
  assert.equal(rt.releases[0].payload.outcome, 'aborted')
})

test('Python host force-update, drain/interrupt, and auto-rollback suite passes', { timeout: 30_000 }, () => {
  execFileSync('python3', ['-B', path.join(REPO_ROOT, 'legacy/node/test/unit/gemini-maintenance-force-update.py')], {
    cwd: REPO_ROOT,
    stdio: 'pipe',
    timeout: 25_000,
  })
})
