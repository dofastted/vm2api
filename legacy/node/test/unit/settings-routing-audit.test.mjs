import assert from 'node:assert/strict'
import { once } from 'node:events'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { createPanelHandler } from '../../src/lib/admin/panel-routes.mjs'
import { createRoutingRuntime } from '../../src/lib/admin/routing-runtime.mjs'
import { normalizeLoggingConfig, validateLoggingRoutingPatch } from '../../src/lib/admin/request-log.mjs'
import { validateQuotaRoutingPatch } from '../../src/lib/pool/pool-scheduler.mjs'
import { validateInferenceWebsocketPatch } from '../../src/lib/protocol/codex-route.mjs'
import { applyEagerToolStreaming, eagerToolStreamingEnabled } from '../../src/lib/protocol/eager-tool-streaming.mjs'
import { normalizeRedaction, validateRedactionPatch } from '../../src/lib/redaction/policy.mjs'
import { ensureRedaction, publishRedactionForTests, redactionStatus } from '../../src/lib/redaction/runtime.mjs'

function writeSyntheticRedactBin(binPath, { rejectInvalidRegex = false } = {}) {
  fs.mkdirSync(path.dirname(binPath), { recursive: true })
  fs.writeFileSync(
    binPath,
    `#!${process.execPath}
import fs from 'node:fs'
import http from 'node:http'
const arg = (name) => process.argv[process.argv.indexOf(name) + 1]
const rejectInvalidRegex = ${JSON.stringify(rejectInvalidRegex)}
const server = http.createServer((req, res) => {
  req.resume()
  if (req.url === '/health') {
    res.setHeader('content-type', 'application/json')
    res.end(JSON.stringify({ protocol: 1, request_body_limit: true }))
    return
  }
  if (req.url === '/v1/validate') {
    const raw = String(req.headers['x-kin-redact-policy'] || '')
    const policy = raw ? JSON.parse(Buffer.from(raw, 'base64').toString('utf8')) : {}
    if (rejectInvalidRegex) {
      for (const rule of policy.rules || []) {
        if (rule.regex && rule.regex.includes('[')) {
          res.statusCode = 400
          res.end('invalid_redaction_config')
          return
        }
      }
    }
    res.statusCode = 204
    res.end()
    return
  }
  res.statusCode = 200
  res.end('{}')
})
server.listen(arg('-sock'), () => {
  fs.writeFileSync(arg('-capability'), 'synthetic-cap-' + process.pid)
})
process.on('SIGTERM', () => {
  server.close(() => process.exit(0))
})
`,
    { mode: 0o700 },
  )
}

function makePanelHarness({
  routingConfig = {},
  maxBodyBytes = 32 * 1024 * 1024,
  persistRoutingPatch,
  projectRoot,
} = {}) {
  const response = {}
  const ctx = {
    cfg: { paths: { project: projectRoot || os.tmpdir() }, limits: { max_body_bytes: maxBodyBytes } },
    routingConfig,
    stickyRouter: { stats: () => ({}), reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
    persistRoutingPatch:
      persistRoutingPatch ||
      (() => {
        throw new Error('must not persist invalid patch')
      }),
    requireAuth(req) {
      req.apiKeyKind = 'master'
      req.panelRole = 'admin'
      return true
    },
    json(_res, status, payload) {
      response.status = status
      response.body = payload
      return true
    },
  }
  const invoke = async (method, body = {}) => {
    const handlePanel = createPanelHandler({
      ...ctx,
      readBody: async () => body,
    })
    await handlePanel({ method }, {}, new URL('http://localhost/api/panel/routing'))
    return { status: response.status, body: response.body }
  }
  return { invoke, ctx }
}

test('thinking signature switches default off and persist independently of signature repair', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-thinking-signature-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'))
  const routingConfigPath = path.join(root, 'routing.json')
  fs.writeFileSync(routingConfigPath, '{}')
  const { invoke, ctx } = makePanelHarness({ projectRoot: root })
  const runtime = createRoutingRuntime({ ...ctx, routingConfigPath })
  ctx.persistRoutingPatch = (body) => runtime.persistRoutingPatch(body)
  const initial = (await invoke('GET')).body.data
  assert.equal(initial.compatibility.preserve_thinking_signatures, false)
  assert.equal(initial.compatibility.craggemini_preserve_thought_signatures, false)
  assert.equal(initial.failover.signature_repair, false)
  for (const patch of [
    { compatibility: { preserve_thinking_signatures: 'true' } },
    { compatibility: { preserve_thinking_signatures: null } },
    { failover: { signature_repair: 'false' } },
  ]) {
    assert.equal((await invoke('PUT', patch)).status, 400)
  }
  assert.equal(fs.readFileSync(routingConfigPath, 'utf8'), '{}')
  for (const enabled of [true, false]) {
    assert.equal((await invoke('PUT', { compatibility: { preserve_thinking_signatures: enabled } })).status, 200)
    const updated = await invoke('PUT', { compatibility: { craggemini_preserve_thought_signatures: !enabled } })
    assert.equal(updated.status, 200)
    assert.equal(updated.body.data.compatibility.preserve_thinking_signatures, enabled)
    assert.equal((await invoke('GET')).body.data.failover.signature_repair, false)
    const saved = runtime.loadRoutingConfig().compatibility
    assert.equal(saved.preserve_thinking_signatures, enabled)
    assert.equal(saved.craggemini_preserve_thought_signatures, !enabled)
  }
  assert.equal((await invoke('PUT', { failover: { signature_repair: true } })).status, 200)
  assert.equal((await invoke('GET')).body.data.failover.signature_repair, true)
})

test('P1-04: ensureRedaction terminates old helper on policy replacement and disable, resetting redactionStatus', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-p1-04-runtime-'))
  const bin = path.join(root, 'bin', 'kin-redact')
  writeSyntheticRedactBin(bin)
  const children = []
  t.after(async () => {
    for (const child of children) {
      if (child && child.exitCode === null && child.signalCode === null) {
        const closed = once(child, 'close')
        child.kill()
        await closed
      }
    }
    publishRedactionForTests(null)
    fs.rmSync(root, { recursive: true, force: true })
  })

  publishRedactionForTests(null)
  const first = await ensureRedaction(
    { redaction: { enabled: true, secrets: true, personal: false, words: ['alpha'], rules: [] } },
    { projectRoot: root, binPath: bin },
  )
  children.push(first.child)
  assert.equal(redactionStatus().enabled, true)
  assert.equal(redactionStatus().ready, true)
  assert.equal(first.child.exitCode, null)

  // Policy replacement must terminate the previous helper before spawning the new one.
  const second = await ensureRedaction(
    { redaction: { enabled: true, secrets: true, personal: false, words: ['beta'], rules: [] } },
    { projectRoot: root, binPath: bin },
  )
  children.push(second.child)
  assert.notEqual(second.child.pid, first.child.pid)
  assert.ok(first.child.exitCode !== null || first.child.signalCode !== null)
  assert.equal(redactionStatus().enabled, true)
  assert.equal(redactionStatus().ready, true)

  // Disabling redaction must terminate the live helper and flip redactionStatus to disabled.
  await ensureRedaction(
    { redaction: { enabled: false, secrets: true, personal: false, words: ['beta'], rules: [] } },
    { projectRoot: root, binPath: bin },
  )
  assert.ok(second.child.exitCode !== null || second.child.signalCode !== null)
  assert.deepEqual(redactionStatus(), { enabled: false, ready: true, error: null })
})

test('P1-04: persistRoutingPatch disables live redaction runtime and PUT /api/panel/routing preserves 400 and rolls back on validate error', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-p1-04-panel-'))
  const bin = path.join(root, 'bin', 'kin-redact')
  const routingFile = path.join(root, 'routing.json')
  const previousBin = process.env.KIN_REDACT_BIN
  writeSyntheticRedactBin(bin, { rejectInvalidRegex: true })
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const routingConfig = {
    concurrency: {},
    tiers: {},
    redaction: { enabled: false, secrets: true, personal: true, words: [], rules: [], kinds: {}, allow: [] },
  }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  process.env.KIN_REDACT_BIN = bin

  t.after(async () => {
    try {
      await ensureRedaction(
        { redaction: { enabled: false, secrets: true, personal: true } },
        { projectRoot: root, binPath: bin },
      )
    } finally {
      publishRedactionForTests(null)
      if (previousBin === undefined) delete process.env.KIN_REDACT_BIN
      else process.env.KIN_REDACT_BIN = previousBin
      fs.rmSync(root, { recursive: true, force: true })
    }
  })

  publishRedactionForTests(null)
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: routingFile,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
  })

  // Enable via persistRoutingPatch
  await runtime.persistRoutingPatch({
    redaction: { enabled: true, secrets: true, personal: false, words: [], rules: [] },
  })
  assert.deepEqual(redactionStatus(), { enabled: true, ready: true, error: null })

  // Disable via persistRoutingPatch must also call ensureRedaction and update redactionStatus
  await runtime.persistRoutingPatch({
    redaction: { enabled: false, secrets: true, personal: false, words: [], rules: [] },
  })
  assert.deepEqual(redactionStatus(), { enabled: false, ready: true, error: null })

  // Empty policy rejected at 400 validation stage before persist
  const harness = makePanelHarness({
    projectRoot: root,
    routingConfig,
    persistRoutingPatch: (patch) => runtime.persistRoutingPatch(patch),
  })
  const emptyRes = await harness.invoke('PUT', {
    redaction: { enabled: true, secrets: false, personal: false, words: [], rules: [] },
  })
  assert.equal(emptyRes.status, 400)
  assert.equal(emptyRes.body?.error?.code, 'invalid_redaction_config')
  assert.deepEqual(redactionStatus(), { enabled: false, ready: true, error: null })

  // Invalid RE2 regex caught during helper validate returns 400 (not 503) and restores prior disabled runtime
  const badRegexRes = await harness.invoke('PUT', {
    redaction: {
      enabled: true,
      secrets: true,
      personal: false,
      words: [],
      rules: [{ kind: 'BAD', prefix: '', regex: '[unclosed' }],
    },
  })
  assert.equal(badRegexRes.status, 400)
  assert.equal(badRegexRes.body?.error?.code, 'invalid_redaction_config')
  assert.deepEqual(redactionStatus(), { enabled: false, ready: true, error: null })
})

test('panel routing GET/PUT redact captcha client_key and reject invalid config as 400', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-panel-captcha-solver-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const routingFile = path.join(root, 'routing.json')
  const routingConfig = { concurrency: {}, tiers: {}, sticky: {} }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  const runtime = createRoutingRuntime({
    cfg: { paths: { project: root } },
    routingConfigPath: routingFile,
    routingConfig,
    stickyRouter: { reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
  })
  const harness = makePanelHarness({
    projectRoot: root,
    routingConfig,
    persistRoutingPatch: (patch) => runtime.persistRoutingPatch(patch),
  })

  const put = await harness.invoke('PUT', {
    oauth: {
      captcha_solver: { base_url: 'https://solver.example/api', client_key: 'fixture-secret' },
    },
  })
  assert.equal(put.status, 200, JSON.stringify(put.body))
  assert.deepEqual(put.body.data.oauth.captcha_solver, {
    base_url: 'https://solver.example/api',
    client_key: '',
    client_key_set: true,
  })
  assert.equal(JSON.stringify(put.body).includes('fixture-secret'), false)

  const get = await harness.invoke('GET')
  assert.equal(get.status, 200, JSON.stringify(get.body))
  assert.deepEqual(get.body.data.oauth.captcha_solver, {
    base_url: 'https://solver.example/api',
    client_key: '',
    client_key_set: true,
  })
  assert.equal(JSON.stringify(get.body).includes('fixture-secret'), false)

  const invalid = await harness.invoke('PUT', {
    oauth: {
      captcha_solver: { base_url: 'not-a-url', client_key: 'another-secret' },
    },
  })
  assert.equal(invalid.status, 400, JSON.stringify(invalid.body))
  assert.equal(invalid.body.error.code, 'invalid_captcha_solver')
  assert.equal(JSON.stringify(invalid.body).includes('another-secret'), false)
  assert.equal(JSON.stringify(invalid.body).includes('not-a-url'), false)
})

test('P2-03: eager_tool_streaming defaults to enabled when omitted and turns off only on explicit false', () => {
  assert.equal(eagerToolStreamingEnabled(undefined), true)
  assert.equal(eagerToolStreamingEnabled({}), true)
  assert.equal(eagerToolStreamingEnabled({ failover: {} }), true)
  assert.equal(eagerToolStreamingEnabled({ failover: { eager_tool_streaming: true } }), true)
  assert.equal(eagerToolStreamingEnabled({ failover: { eager_tool_streaming: false } }), false)

  const body = {
    model: 'claude-sonnet-4-6',
    messages: [{ role: 'user', content: 'hi' }],
    tools: [{ name: 'Write', input_schema: { type: 'object' } }],
  }
  assert.equal(applyEagerToolStreaming(body, {}).tools[0].eager_input_streaming, true)
  assert.equal(
    applyEagerToolStreaming(body, { failover: { eager_tool_streaming: false } }).tools[0].eager_input_streaming,
    undefined,
  )
})

test('P2-06: PUT /api/panel/routing rejects exhaustion_guard_new_session > exhaustion_guard_stop with 400', async () => {
  assert.throws(
    () => validateQuotaRoutingPatch({ quota: { exhaustion_guard_new_session: 0.95, exhaustion_guard_stop: 0.8 } }),
    (err) => err.code === 'invalid_quota_config',
  )
  // Valid ordering passes
  validateQuotaRoutingPatch({ quota: { exhaustion_guard_new_session: 0.85, exhaustion_guard_stop: 0.85 } })

  const { invoke } = makePanelHarness({
    routingConfig: { quota: { exhaustion_guard_new_session: 0.85, exhaustion_guard_stop: 0.9 } },
  })
  const res = await invoke('PUT', {
    quota: { exhaustion_guard_new_session: 0.95, exhaustion_guard_stop: 0.8 },
  })
  assert.equal(res.status, 400)
  assert.equal(res.body?.error?.code, 'invalid_quota_config')

  // Partial update against existing stop threshold is also validated
  const partialRes = await invoke('PUT', {
    quota: { exhaustion_guard_new_session: 0.95 },
  })
  assert.equal(partialRes.status, 400)
  assert.equal(partialRes.body?.error?.code, 'invalid_quota_config')
})

test('P2-07: GET /api/panel/routing exposes effective KIN_MAX_BODY ceiling', async () => {
  const { invoke } = makePanelHarness({ maxBodyBytes: 48 * 1024 * 1024 })
  const res = await invoke('GET')
  assert.equal(res.status, 200)
  assert.equal(res.body?.data?.max_body_bytes, 48 * 1024 * 1024)
  assert.equal(res.body?.data?.max_body_mib, 48)
})

test('P2-08: PUT /api/panel/routing validates codex.catalog_client_version against auto or semver', async () => {
  validateInferenceWebsocketPatch({ codex: { catalog_client_version: 'auto' } })
  validateInferenceWebsocketPatch({ codex: { catalog_client_version: '0.170.0' } })
  validateInferenceWebsocketPatch({ codex: { catalog_client_version: 'v0.171.2' } })
  for (const bad of ['', '   ', 'latest', '0.170', '1.2.3-beta', 123]) {
    assert.throws(
      () => validateInferenceWebsocketPatch({ codex: { catalog_client_version: bad } }),
      (err) => err.code === 'invalid_catalog_client_version',
    )
  }

  const { invoke } = makePanelHarness()
  const res = await invoke('PUT', { codex: { catalog_client_version: 'latest' } })
  assert.equal(res.status, 400)
  assert.equal(res.body?.error?.code, 'invalid_catalog_client_version')
})

test('P2-10: strict redaction validation rejects blank rules and length/count overflows while disk normalize stays legacy-tolerant', async () => {
  // Legacy tolerant disk read still skips blank rule entries
  const legacy = normalizeRedaction({
    enabled: false,
    secrets: true,
    personal: true,
    rules: [{ kind: 'EMPTY', prefix: '  ', regex: '' }],
  })
  assert.deepEqual(legacy.rules, [])

  // Strict API validation rejects blank rules, too-short/long prefixes, and >300-byte regexes
  assert.throws(
    () =>
      validateRedactionPatch({
        redaction: { enabled: false, secrets: true, personal: true, rules: [{ kind: 'EMPTY', prefix: '', regex: '' }] },
      }),
    { code: 'invalid_redaction_config', status: 400 },
  )
  assert.throws(
    () =>
      validateRedactionPatch({
        redaction: {
          enabled: false,
          secrets: true,
          personal: true,
          rules: [{ kind: 'SHORT', prefix: 'ab', regex: '' }],
        },
      }),
    { code: 'invalid_redaction_config', status: 400 },
  )
  assert.throws(
    () =>
      validateRedactionPatch({
        redaction: {
          enabled: false,
          secrets: true,
          personal: true,
          rules: [{ kind: 'LONG', prefix: 'a'.repeat(65), regex: '' }],
        },
      }),
    { code: 'invalid_redaction_config', status: 400 },
  )
  assert.throws(
    () =>
      validateRedactionPatch({
        redaction: {
          enabled: false,
          secrets: true,
          personal: true,
          rules: [{ kind: 'LONG_RE', prefix: '', regex: 'a'.repeat(301) }],
        },
      }),
    { code: 'invalid_redaction_config', status: 400 },
  )

  const { invoke } = makePanelHarness()
  const res = await invoke('PUT', {
    redaction: {
      enabled: true,
      secrets: true,
      personal: true,
      rules: [{ kind: 'BLANK', prefix: '', regex: '' }],
    },
  })
  assert.equal(res.status, 400)
  assert.equal(res.body?.error?.code, 'invalid_redaction_config')
})

test('P2-13: PUT /api/panel/routing rejects out-of-range logging bounds and debug_retain_days > retain_days with 400', async () => {
  // Valid payload passes
  validateLoggingRoutingPatch({ logging: { mode: 'normal', retain_days: 7, debug_retain_days: 3, max_mb: 2048 } })
  validateLoggingRoutingPatch({ logging: { retain_days: 90, debug_retain_days: 90, max_mb: 102400 } })
  validateLoggingRoutingPatch({ logging: { max_mb: 0 } })
  // Legacy disk normalization keeps clamping compatibility
  assert.equal(normalizeLoggingConfig({ retain_days: 2, debug_retain_days: 10 }).debug_retain_days, 2)

  const { invoke } = makePanelHarness({
    routingConfig: { logging: { mode: 'normal', retain_days: 7, debug_retain_days: 3, max_mb: 2048 } },
  })
  for (const logging of [
    { retain_days: 0 },
    { retain_days: 91 },
    { debug_retain_days: 0 },
    { retain_days: 5, debug_retain_days: 6 },
    { max_mb: -1 },
    { max_mb: 102401 },
    { mode: 'verbose' },
  ]) {
    const res = await invoke('PUT', { logging })
    assert.equal(res.status, 400, JSON.stringify(logging))
    assert.equal(res.body?.error?.code, 'invalid_logging_config', JSON.stringify(logging))
  }
})

test('P4: PUT /admin/routing shares validation and rollback behavior with PUT /api/panel/routing', async () => {
  let restored = 0
  let persistCalls = 0
  const routingConfig = {
    concurrency: {},
    tiers: {},
    redaction: { enabled: false, secrets: true, personal: true, words: [], rules: [] },
  }
  const makeAdminInvoke = (persistImpl) => async (method, body) => {
    const response = {}
    const handlePanel = createPanelHandler({
      cfg: { paths: { project: os.tmpdir() }, limits: { max_body_bytes: 32 * 1024 * 1024 } },
      routingConfig,
      stickyRouter: { stats: () => ({}), reloadConfig() {} },
      accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
      requestLog: { setConfig() {} },
      persistRoutingPatch: persistImpl,
      restoreRoutingRuntime: async () => {
        restored += 1
      },
      requireAuth(req) {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        return true
      },
      readBody: async () => body,
      json(_res, status, payload) {
        response.status = status
        response.body = payload
        return true
      },
    })
    await handlePanel({ method }, {}, new URL('http://localhost/admin/routing'))
    return response
  }

  // Invalid redaction policy must be rejected with 400 before calling persistRoutingPatch
  const invokeReject = makeAdminInvoke(async () => {
    persistCalls += 1
    return { concurrency: {}, rpm: {} }
  })
  const badRedaction = await invokeReject('PUT', {
    redaction: { enabled: true, secrets: false, personal: false, words: [], rules: [] },
  })
  assert.equal(badRedaction.status, 400)
  assert.equal(badRedaction.body?.error?.code, 'invalid_redaction_config')
  assert.equal(persistCalls, 0)

  // Invalid VM config patch must also be rejected with 400 on /admin/routing
  const badVm = await invokeReject('PUT', { vm: { default_kernel: 'invalid-kernel' } })
  assert.equal(badVm.status, 400)
  assert.equal(badVm.body?.error?.code, 'invalid_vm_config')
  assert.equal(persistCalls, 0)

  // Persist failure throwing status=400 must return 400 (not 500) and restore prior routing runtime
  let reloaded = 0
  const invokeFail = async (method, body) => {
    const response = {}
    const ctx = {
      cfg: { paths: { project: os.tmpdir() }, limits: { max_body_bytes: 32 * 1024 * 1024 } },
      routingConfig: {
        concurrency: { max: 3 },
        tiers: {},
        redaction: { enabled: false, secrets: true, personal: true, words: [], rules: [] },
      },
      stickyRouter: {
        stats: () => ({}),
        reloadConfig() {
          reloaded += 1
        },
      },
      accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
      requestLog: { setConfig() {} },
      persistRoutingPatch: async () => {
        ctx.routingConfig.concurrency.max = 99
        const err = new Error('invalid_redaction_regex')
        err.status = 400
        err.code = 'invalid_redaction_config'
        throw err
      },
      requireAuth(req) {
        req.apiKeyKind = 'master'
        req.panelRole = 'admin'
        return true
      },
      readBody: async () => body,
      json(_res, status, payload) {
        response.status = status
        response.body = payload
        return true
      },
    }
    const handlePanel = createPanelHandler(ctx)
    await handlePanel({ method }, {}, new URL('http://localhost/admin/routing'))
    return { response, ctx }
  }
  const { response: failed, ctx: failCtx } = await invokeFail('POST', { concurrency: { max: 99 } })
  assert.equal(failed.status, 400)
  assert.equal(failed.body?.error?.code, 'invalid_redaction_config')
  assert.equal(
    failCtx.routingConfig.concurrency.max,
    3,
    'failed /admin/routing persist must restore prior routingConfig',
  )
  assert.ok(reloaded >= 1, 'failed /admin/routing persist must trigger restoreRoutingRuntime reload')
  void restored
})

test('GET/PUT /api/panel/routing validates, persists, and syncs inference.mode_b_builder_profile and mode_b_max_builders to crag-v2 kernel.json', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-modeb-panel-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'data'), { recursive: true })
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const vmId = 'vm-modeb-panel-1'
  fs.writeFileSync(
    path.join(root, 'vms', `${vmId}.json`),
    JSON.stringify({ id: vmId, name: vmId, status: 'stopped', dataplane: 'crag', crag_kernel_version: 'v2' }),
  )
  const routingFile = path.join(root, 'data', 'routing.json')
  const routingConfig = { inference: { engine: 'rust', session_slots: 20 } }
  fs.writeFileSync(routingFile, JSON.stringify(routingConfig))
  const runtimeCtx = {
    cfg: {
      paths: { project: root },
      limits: { max_body_bytes: 32 * 1024 * 1024 },
    },
    routingConfigPath: routingFile,
    routingConfig,
    stickyRouter: { stats: () => ({}), reloadConfig() {} },
    accountQuota: { reloadConfig() {}, applyTierConcurrency() {}, applyTierRpm() {} },
    requestLog: { setConfig() {} },
  }
  const runtime = createRoutingRuntime(runtimeCtx)
  const { invoke } = makePanelHarness({
    projectRoot: root,
    routingConfig,
    persistRoutingPatch: (body) => runtime.persistRoutingPatch(body),
  })

  const initial = await invoke('GET')
  assert.equal(initial.status, 200)
  assert.equal(initial.body?.data?.inference?.mode_b_builder_profile, 'auto')
  assert.equal(initial.body?.data?.inference?.mode_b_max_builders, null)

  const badProfile = await invoke('PUT', { inference: { mode_b_builder_profile: 'turbo' } })
  assert.equal(badProfile.status, 400)
  const badMax = await invoke('PUT', { inference: { mode_b_max_builders: 25 } })
  assert.equal(badMax.status, 400)

  const saved = await invoke('PUT', {
    inference: { mode_b_builder_profile: 'balanced', mode_b_max_builders: 3 },
  })
  assert.equal(saved.status, 200)
  assert.equal(saved.body?.data?.kernel_persona?.updated, 1)

  const after = await invoke('GET')
  assert.equal(after.status, 200)
  assert.equal(after.body?.data?.inference?.mode_b_builder_profile, 'balanced')
  assert.equal(after.body?.data?.inference?.mode_b_max_builders, 3)

  const kernelJson = JSON.parse(fs.readFileSync(path.join(root, 'vms', vmId, 'run', 'kernel.json'), 'utf8'))
  assert.equal(kernelJson.mode_b_builder_profile, 'balanced')
  assert.equal(kernelJson.mode_b_max_builders, 3)
})

// A routing save only pushes the tier fields it actually carries. Editing `max_rpm`
// alone, or saving a fragment with no `tiers` at all (the usage-profile and dataplane
// saves do), used to also rewrite every slot's inherited `maxConcurrency`.
test('a routing save only applies the tier fields it carries', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-routing-tier-scope-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  fs.mkdirSync(path.join(root, 'vms'), { recursive: true })
  const vmPath = path.join(root, 'vms', 'vm-01.json')
  const writeVm = () =>
    fs.writeFileSync(
      vmPath,
      JSON.stringify({
        id: 'vm-01',
        kind: 'claude',
        account_tier: 'pro',
        has_token: true,
        claude: { account_uuid: 'acc-01', has_access: true, account_tier: 'pro' },
        policy: { maxConcurrency: 1, maxRpm: 1 },
      }),
    )
  writeVm()
  const routingConfigPath = path.join(root, 'routing.json')
  fs.writeFileSync(routingConfigPath, '{}')
  const { ctx } = makePanelHarness({ projectRoot: root })
  const accountQuota = {
    ...ctx.accountQuota,
    repo: { get: () => ({ account_tier: 'pro' }) },
    setMaxConcurrency() {},
    setMaxRpm() {},
  }
  const runtime = createRoutingRuntime({ ...ctx, accountQuota, routingConfigPath })
  const policy = () => JSON.parse(fs.readFileSync(vmPath, 'utf8')).policy
  const untouched = { default: 0, pro: 0, max: 0, skipped: 0 }

  // Saves that carry no `max_concurrency` must leave the inherited pin alone.
  for (const patch of [{ quota: { block_on_5h: true } }, { tiers: { default: { max_rpm: 11 } } }]) {
    writeVm()
    const applied = await runtime.persistRoutingPatch(patch)
    assert.deepEqual(applied.concurrency, untouched)
    assert.equal(policy().maxConcurrency, 1, `maxConcurrency survives ${JSON.stringify(patch)}`)
  }

  // The same guard the other way round: an rpm-free save must not push rpm.
  writeVm()
  const concOnly = await runtime.persistRoutingPatch({ tiers: { pro: { max_concurrency: 7 } } })
  assert.deepEqual(concOnly.rpm, untouched)
  assert.equal(policy().maxRpm, 1, 'maxRpm survives a concurrency-only save')
  // An explicit tier field still reaches the slot, so the guard cannot be a blanket skip.
  assert.equal(policy().maxConcurrency, 7, 'an explicit max_concurrency save still applies')
})
