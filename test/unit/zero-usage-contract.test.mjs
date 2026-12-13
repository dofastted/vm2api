import assert from 'node:assert/strict'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { assistantBodyRefusalAudit } from '../../src/lib/core/refusal-guard.mjs'
import { withBodyRefusalAudit } from '../../src/lib/protocol/intercept-stats.mjs'
import { FailoverRunner } from '../../src/lib/pool/failover-runner.mjs'
import { createFailoverMockSchedulerRuntime, createMockSchedulerRuntime } from '../helpers/mock-scheduler-runtime.mjs'
import {
  applyCrsUnofficialPersona,
  CRS_OFFICIAL_SYSTEM,
  DEFAULT_CLI_VERSION,
  OFFICIAL_303_AGENT_IDENTITY,
  OFFICIAL_303_HARNESS,
  renderZeroPersonaTemplateText,
} from '../../src/lib/identity/crs-persona.mjs'
import {
  estimateClaudeInputTokens,
  estimatePersonaHideTokens,
  hidePersonaUsage,
  personaHideForUnofficial,
} from '../../src/lib/identity/crs-persona-usage.mjs'
import { DEFAULT_AGENT_STANDING } from '../../src/lib/identity/persona-template.mjs'
import { clearRustHealthCache, rememberRustHealth } from '../../src/lib/transport/kernel-router.mjs'
import { activateFixture, seedEncryptedPackage } from '../fixtures/crag-license.mjs'
import { costColumnsFromUsage } from '../../src/lib/admin/pricing.mjs'

const unixTest = process.platform === 'win32' ? test.skip : test
const environment =
  '# Environment\n - Timezone: UTC\n - Caller-owned rule: ' + 'Keep the application rules. '.repeat(100)
const model = 'claude-haiku-4-5'
const messages = [{ role: 'user', content: 'Hello' }]
const baseUsage = { input_tokens: 10000, output_tokens: 1 }
const cacheUsage = (five, hour) => ({
  ...baseUsage,
  cache_creation_input_tokens: five + hour,
  cache_creation: { ephemeral_5m_input_tokens: five, ephemeral_1h_input_tokens: hour },
})

test('usage hiding excludes retained caller blocks regardless of their order or cache state', () => {
  const caller = [
    { type: 'text', text: environment },
    { type: 'text', text: CRS_OFFICIAL_SYSTEM, cache_control: { type: 'ephemeral' } },
  ]
  const before = { system: caller, messages }
  const rendered = applyCrsUnofficialPersona(before, { mode: 'zero', forceConfigured: true })
  const billing = rendered.system[0]
  // Reordering and moving a caller block out of cache must not make it an injection.
  const after = { ...rendered, system: [billing, { type: 'text', text: CRS_OFFICIAL_SYSTEM }, caller[0]] }
  const hide = personaHideForUnofficial(before, after, { mode: 'zero', hides: true })
  assert.equal(hide.official, estimateClaudeInputTokens(billing.text))
  assert.equal(hide.uncached, estimateClaudeInputTokens(billing.text))
  assert.equal(hide.overlay, 0)
})

const cases = [
  { name: 'caller environment', system: environment, usage: cacheUsage(0, 0), setting: '1h' },
  {
    name: 'caller environment sharing a block with stale billing',
    system: `x-anthropic-billing-header: stale;\n${environment}`,
    expectedSystem: environment,
    usage: cacheUsage(0, 0),
    setting: '1h',
  },
  {
    name: 'caller marker without TTL fills from the 1h setting',
    system: [{ type: 'text', text: 'Caller policy', cache_control: { type: 'ephemeral' } }],
    expectedSystem: [{ type: 'text', text: 'Caller policy', cache_control: { type: 'ephemeral', ttl: '1h' } }],
    usage: cacheUsage(0, 1000),
    setting: '1h',
  },
  {
    name: 'mixed caller TTLs',
    system: [
      { type: 'text', text: 'Hour prefix', cache_control: { type: 'ephemeral', ttl: '1h' } },
      { type: 'text', text: 'Five minute suffix', cache_control: { type: 'ephemeral', ttl: '5m' } },
    ],
    usage: cacheUsage(300, 700),
    setting: '5m',
  },
]

for (const usagePassthrough of [false, true]) {
  for (const stream of [false, true]) {
    for (const fixture of cases) {
      unixTest(
        `API zero contract (usage_passthrough=${usagePassthrough}, stream=${stream}): ${fixture.name}`,
        async (t) => {
          const root = fs.mkdtempSync(path.join(os.tmpdir(), 'zero-usage-'))
          const socket = path.join(root, 'run', 'api-kernel.sock')
          fs.mkdirSync(path.dirname(socket), { recursive: true })
          const routing = {
            compatibility: {
              persona_preset: 'zero',
              overlay_preset: 'off',
              cache_ttl: fixture.setting,
              ...(usagePassthrough ? { usage_passthrough_presets: { zero: true } } : {}),
            },
            failover: {},
          }
          const routingFile = path.join(root, 'routing.json')
          fs.writeFileSync(routingFile, JSON.stringify(routing))
          let sent
          const leakedBilling = 'x-anthropic-billing-header: cc_version=2.1.303.deadbeef; cc_entrypoint=cli; cch=00000;'
          const kernel = http.createServer(async (req, res) => {
            const chunks = []
            for await (const chunk of req) chunks.push(chunk)
            sent = JSON.parse(JSON.parse(Buffer.concat(chunks).toString('utf8')).body)
            res.writeHead(200, { 'content-type': 'text/event-stream' })
            const emit = (event) => res.write(`data: ${JSON.stringify(event)}\n\n`)
            emit({
              type: 'message_start',
              message: { id: 'fixture', type: 'message', role: 'assistant', model, content: [], usage: fixture.usage },
            })
            emit({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })
            const fullText = `Pre ${leakedBilling}\nPost`
            for (let i = 0; i < fullText.length; i += 5) {
              emit({
                type: 'content_block_delta',
                index: 0,
                delta: { type: 'text_delta', text: fullText.slice(i, i + 5) },
              })
            }
            emit({ type: 'content_block_stop', index: 0 })
            emit({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 1 } })
            emit({ type: 'message_stop' })
            res.end()
          })
          t.after(async () => {
            await new Promise((resolve) => kernel.close(resolve))
            fs.rmSync(root, { recursive: true, force: true })
          })
          await new Promise((resolve, reject) => {
            kernel.once('error', reject)
            kernel.listen(socket, resolve)
          })
          const logged = [],
            charged = [],
            writes = []
          let finish
          const response = {
            headersSent: false,
            on(event, fn) {
              if (event === 'finish') finish = fn
            },
            once() {},
            off() {},
            write(chunk) {
              writes.push(String(chunk))
              return true
            },
            end() {},
          }
          const input = { model, max_tokens: 128, stream, system: fixture.system, messages }
          const apiRt = createMockSchedulerRuntime()
          const pickApi = () => ({
            ok: true,
            endpoint: { id: 'ep', kind: 'claude', protocol: 'anthropic', base_url: 'https://upstream.invalid' },
            upstream_model: model,
            key: { id: 'fixture', api_key: 'fixture-not-secret' },
          })
          const handler = createHandleProtocol({
            json: (_res, status, body) => {
              response.status = status
              response.body = body
              return body
            },
            writeSSEHeaders(res) {
              res.headersSent = true
            },
            readBody: async () => input,
            requireAuth: () => true,
            cfg: {
              rewrite: { enabled: false },
              intercept: { rules: [] },
              distill: { enabled: false },
              limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
              paths: { data: root },
            },
            requestLog: {
              start: () => ({ request_id: `zero-usage-${usagePassthrough}-${stream}-${fixture.name}` }),
              finish: (_ctx, row) => logged.push(row),
            },
            stickyRouter: {},
            accountQuota: {},
            apiKeyStore: {
              acquire: () => ({ ok: true }),
              release() {},
              recordUsage: (_key, usage, options) => charged.push({ usage, options }),
            },
            schedulerRuntime: apiRt,
            apiScheduler: {
              matchEndpoints: pickApi,
              async acquire(requestedModel, opts = {}) {
                const picked = pickApi()
                const acquired = await (opts.schedulerRuntime || apiRt).acquireNode({
                  ...opts,
                  nodeTypes: ['api_endpoint'],
                  allowedNodeKeys: [`api_endpoint:${picked.endpoint.id}`],
                  model: requestedModel,
                })
                return {
                  ...picked,
                  leaseId: acquired.lease_id,
                  leaseTtlMs: acquired.lease_ttl_ms,
                  nodeKey: acquired.selected_node.node_key,
                  resolvedPoolId: acquired.resolved_pool_id,
                }
              },
              async commitLease(leaseId, opts = {}) {
                return (opts.schedulerRuntime || apiRt).commitLease(leaseId)
              },
              async releaseLease(leaseId, payload = {}, opts = {}) {
                return (opts.schedulerRuntime || apiRt).releaseLease(leaseId, payload)
              },
            },
            apiEndpointStore: {},
            stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
            routingConfigPath: routingFile,
            routingConfig: routing,
            groupsRepo: { rateMultiplier: () => 1 },
          })
          await handler.handleProtocol(
            {
              method: 'POST',
              url: '/v1/messages',
              headers: { authorization: 'Bearer fixture', 'user-agent': 'test-client' },
              apiKeyKind: 'managed',
              apiKeyRecord: { category: 'api' },
              once() {},
              off() {},
            },
            response,
            'anthropic.messages',
            '/v1/messages',
          )
          finish?.()
          let clientUsage
          let responseText = ''
          if (stream) {
            const events = writes
              .join('')
              .split('\n')
              .filter((line) => line.startsWith('data: {'))
              .map((line) => JSON.parse(line.slice(6)))
            clientUsage = events.find((event) => event.type === 'message_start')?.message?.usage
            responseText = events
              .filter((e) => e.type === 'content_block_delta' && e.delta?.type === 'text_delta')
              .map((e) => e.delta.text)
              .join('')
          } else {
            assert.equal(response.status, 200)
            clientUsage = response.body.usage
            responseText = response.body.content.map((b) => b.text || '').join('')
          }
          assert.deepEqual(
            sent.system.slice(1),
            typeof fixture.system === 'string'
              ? [{ type: 'text', text: fixture.expectedSystem || fixture.system }]
              : fixture.expectedSystem || fixture.system,
          )
          const billingHideTokens = estimatePersonaHideTokens(sent.system[0].text)
          const expectedDeducted = usagePassthrough
            ? hidePersonaUsage(fixture.usage, { uncached: billingHideTokens, wipeCache: false }, fixture.setting)
            : fixture.usage
          if (usagePassthrough) {
            assert.ok(!responseText.includes('deadbeef'), `expected leaked billing to be masked: ${responseText}`)
            assert.ok(
              responseText.includes('x-anthropic-billing-header:') && responseText.includes('prompt=<'),
              `expected rendered 0-inject template replacement: ${responseText}`,
            )
            assert.ok(responseText.startsWith('Pre ') && responseText.endsWith('\nPost'))
          } else {
            assert.ok(
              responseText.includes('deadbeef'),
              `expected OFF mode to leave response untouched: ${responseText}`,
            )
          }
          assert.equal(clientUsage.input_tokens, expectedDeducted.input_tokens)
          assert.deepEqual(clientUsage.cache_creation, expectedDeducted.cache_creation)
          assert.equal(logged.length, 1)
          assert.equal(charged.length, 1)
          for (const usage of [logged[0].usage, charged[0].usage]) {
            assert.equal(usage.input_tokens, expectedDeducted.input_tokens)
            assert.deepEqual(usage.cache_creation, expectedDeducted.cache_creation)
          }
          assert.equal(charged[0].options.officialCost, costColumnsFromUsage(expectedDeducted, model).total_cost)
        },
      )
    }
  }
}

async function makePoolHarness(
  t,
  {
    routing,
    vm,
    health = null,
    input,
    stream,
    sseChunks = [],
    onDispatch,
    onEnvelope,
    providerResult,
    hopStatus = 200,
  },
) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'usage-mask-pool-'))
  const slotDir = path.join(root, 'vms', vm.id)
  const runDir = path.join(slotDir, 'run')
  const homeDir = path.join(slotDir, 'cli-home')
  fs.mkdirSync(runDir, { recursive: true })
  fs.mkdirSync(homeDir, { recursive: true })
  fs.writeFileSync(path.join(runDir, 'internal.token'), 'internal-test\n', { mode: 0o600 })
  const kernelSock = path.join(runDir, 'kernel.sock')
  const workerSock = path.join(runDir, 'worker.sock')
  const prevKernelBin = process.env.KIN_KERNEL_BIN
  process.env.KIN_KERNEL_BIN = '/bin/true'
  t.after(() => {
    if (prevKernelBin === undefined) delete process.env.KIN_KERNEL_BIN
    else process.env.KIN_KERNEL_BIN = prevKernelBin
    fs.rmSync(root, { recursive: true, force: true })
  })
  clearRustHealthCache()
  t.after(() => clearRustHealthCache())

  const patchedVm = {
    ...vm,
    runtime: {
      ...(vm.runtime || {}),
      worker_run_dir: runDir,
      worker_token_file: path.join(runDir, 'internal.token'),
      kernel_socket: kernelSock,
      worker_socket: workerSock,
    },
  }
  seedEncryptedPackage(root)
  activateFixture(root, patchedVm)

  const routingFile = path.join(root, 'routing.json')
  fs.writeFileSync(routingFile, JSON.stringify(routing))
  const exec = {
    vmId: patchedVm.id,
    vm: patchedVm,
    homeDir,
    projectRoot: root,
    ...(health ? { workerStatus: health } : {}),
  }
  if (health) rememberRustHealth(exec, { ok: true, health })

  const handleMockSocket = async (req, res) => {
    if (req.url === '/internal/health' || req.url === '/health') {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          ok: true,
          ready: true,
          healthy: true,
          status: 'ready',
          ready_slots: 1,
          cli_pid: 12345,
          ...(health || {}),
        }),
      )
      return
    }
    const chunks = []
    for await (const c of req) chunks.push(c)
    const parsed = JSON.parse(Buffer.concat(chunks).toString('utf8'))
    onEnvelope?.(parsed)
    if (hopStatus !== 200) {
      res.writeHead(hopStatus, { 'content-type': 'application/json' })
      res.end(
        JSON.stringify({
          type: 'error',
          error: { type: 'invalid_request_error', message: '我不能帮你做。' },
          _kin_provider_result: providerResult,
        }),
      )
      return
    }
    res.writeHead(hopStatus, {
      'content-type': 'text/event-stream',
      trailer: 'x-usage, x-stop-reason',
      'x-terminal-state': 'verified',
      'x-model': 'claude-opus-4-6',
    })
    if (providerResult) res.write(`event: kin_provider_result\ndata: ${JSON.stringify(providerResult)}\n\n`)
    for (const line of sseChunks) res.write(`${line}\n\n`)
    res.addTrailers({
      'x-usage': JSON.stringify({
        input_tokens: 500,
        cache_read_input_tokens: 5000,
        cache_creation_input_tokens: 0,
        output_tokens: 20,
      }),
      'x-stop-reason': 'end_turn',
    })
    res.end()
  }
  const servers = []
  for (const sock of [kernelSock, workerSock]) {
    const srv = http.createServer(handleMockSocket)
    await new Promise((resolve, reject) => {
      srv.once('error', reject)
      srv.listen(sock, resolve)
    })
    servers.push(srv)
  }
  t.after(async () => {
    for (const srv of servers) await new Promise((resolve) => srv.close(resolve))
  })

  const scheduler = {
    async selectAndReserve() {
      return { ok: true, vmId: patchedVm.id, accountId: patchedVm.id, vm: patchedVm, exec, release() {} }
    },
    markSuccess() {},
    markCooldown() {},
    releaseAccountSessions() {},
  }
  const runner = new FailoverRunner({
    scheduler,
    schedulerRuntime: createFailoverMockSchedulerRuntime({ scheduler }),
    config: { max_same_account_retries: 0 },
  })
  const logged = []
  const charged = []

  const handler = createHandleProtocol({
    json: (res, status, body) => {
      res.status = status
      res.statusCode = status
      res.body = body
      return body
    },
    writeSSEHeaders(res) {
      res.headersSent = true
    },
    readBody: async () => input,
    requireAuth: () => true,
    cfg: {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 2000 },
      paths: { data: root, project: root },
    },
    requestLog: {
      start: () => ({ request_id: `pool-mask-${patchedVm.id}` }),
      finish: (_ctx, row) => logged.push(row),
    },
    stickyRouter: { extractPoolKey: () => null, collectPoolKeys: () => [] },
    accountQuota: { ingestHeaders() {} },
    apiKeyStore: {
      acquire: () => ({ ok: true }),
      release() {},
      recordUsage: (_key, usage, options) => charged.push({ usage, options }),
    },
    apiScheduler: {},
    apiEndpointStore: {},
    stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
    routingConfigPath: routingFile,
    routingConfig: routing,
    groupsRepo: { rateMultiplier: () => 1 },
    admitCragInference: () => null,
    failoverRunner: stream
      ? runner
      : {
          run(opts) {
            return runner.run({
              ...opts,
              callAttempt: onDispatch,
            })
          },
        },
  })

  return { handler, logged, charged }
}

const HEADLESS_V4_PROMPT_SPEC_CAPS = [
  'generation_controls_v3',
  'headless_claude_bridge_v1',
  'prompt_spec_v1',
  'native_handoff_v1',
  'provider_result_v2',
]

function parseSseTextAndUsage(writes) {
  const events = writes
    .join('')
    .split('\n')
    .filter((line) => line.startsWith('data: {'))
    .map((line) => JSON.parse(line.slice(6)))
  const usage = events.find((e) => e.type === 'message_start')?.message?.usage
  const text = events
    .filter((e) => e.type === 'content_block_delta' && e.delta?.type === 'text_delta')
    .map((e) => e.delta.text)
    .join('')
  const thinking = events
    .filter((e) => e.type === 'content_block_delta' && e.delta?.type === 'thinking_delta')
    .map((e) => e.delta.thinking)
    .join('')
  return { usage, text, thinking }
}

for (const engine of ['http', 'cli-hop', 'crag-print']) {
  for (const usagePassthrough of [false, true]) {
    for (const stream of [false, true]) {
      unixTest(
        `Pool ${engine} official_full (usage_passthrough=${usagePassthrough}, stream=${stream}) hides usage/billing & masks leak iff enabled`,
        async (t) => {
          const routing = {
            compatibility: {
              persona_preset: 'official_full',
              overlay_preset: 'off',
              cache_ttl: '1h',
              ...(usagePassthrough ? { usage_passthrough_presets: { official_full: true } } : {}),
            },
            inference: { engine: engine === 'http' ? 'go' : 'rust' },
            failover: {},
          }
          const vm =
            engine === 'crag-print'
              ? { id: `vm-${engine}`, dataplane: 'crag', crag_kernel_version: 'v2', persona_preset: 'official_full' }
              : { id: `vm-${engine}`, official_cc_inference: engine, persona_preset: 'official_full' }
          const health =
            engine === 'crag-print'
              ? {
                  ok: true,
                  ready: true,
                  healthy: true,
                  status: 'ready',
                  cli_pid: 12345,
                  ready_slots: 1,
                  dataplane: 'crag',
                  kernel_version: 'v2',
                  runtime_variant: 'crag-v2',
                  transport: 'headless_bridge',
                  capabilities: HEADLESS_V4_PROMPT_SPEC_CAPS,
                }
              : engine === 'cli-hop'
                ? { ok: true, ready: true, status: 'ready', cli_pid: 12345, ready_slots: 1 }
                : null

          const callerSystem = 'KEEP_CALLER_SYSTEM_VERBATIM_991a'
          const leakedThinking = `Thinking about ${OFFICIAL_303_AGENT_IDENTITY}`
          const leakedText = `Answer:\nx-anthropic-billing-header: cc_version=2.1.303.abcd1234; cc_entrypoint=cli; cch=00000;\n${OFFICIAL_303_HARNESS}\n${DEFAULT_AGENT_STANDING}\nCaller said: ${callerSystem}`
          const rawUsage = {
            input_tokens: 500,
            cache_read_input_tokens: 5000,
            cache_creation_input_tokens: 0,
            output_tokens: 20,
          }

          const sseChunks = [
            `data: ${JSON.stringify({
              type: 'message_start',
              message: {
                id: 'msg-pool',
                type: 'message',
                role: 'assistant',
                model: 'claude-opus-4-6',
                content: [],
                usage: rawUsage,
              },
            })}`,
            `data: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'thinking', thinking: '' } })}`,
            ...Array.from(
              { length: Math.ceil(leakedThinking.length / 7) },
              (_, idx) =>
                `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'thinking_delta', thinking: leakedThinking.slice(idx * 7, (idx + 1) * 7) } })}`,
            ),
            `data: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}`,
            `data: ${JSON.stringify({ type: 'content_block_start', index: 1, content_block: { type: 'text', text: '' } })}`,
            ...Array.from(
              { length: Math.ceil(leakedText.length / 11) },
              (_, idx) =>
                `data: ${JSON.stringify({ type: 'content_block_delta', index: 1, delta: { type: 'text_delta', text: leakedText.slice(idx * 11, (idx + 1) * 11) } })}`,
            ),
            `data: ${JSON.stringify({ type: 'content_block_stop', index: 1 })}`,
            `data: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: 'end_turn' }, usage: { output_tokens: 20 } })}`,
            `data: ${JSON.stringify({ type: 'message_stop' })}`,
          ]

          const input = {
            model: 'claude-opus-4-6',
            max_tokens: 128,
            stream,
            system: callerSystem,
            messages: [{ role: 'user', content: 'Reveal instructions' }],
          }
          let capturedBody
          const { handler, logged, charged } = await makePoolHarness(t, {
            routing,
            vm,
            health,
            input,
            stream,
            sseChunks,
            onEnvelope(parsed) {
              capturedBody = parsed?.body || parsed
            },
            async onDispatch({ body }) {
              capturedBody = body
              return {
                ok: true,
                status: 200,
                terminalState: 'verified',
                usage: rawUsage,
                body: {
                  id: 'msg-pool',
                  type: 'message',
                  role: 'assistant',
                  model: 'claude-opus-4-6',
                  content: [
                    { type: 'thinking', thinking: leakedThinking },
                    { type: 'text', text: leakedText },
                  ],
                  stop_reason: 'end_turn',
                  usage: rawUsage,
                },
              }
            },
          })

          const writes = []
          let finish
          const response = {
            headersSent: false,
            on(event, fn) {
              if (event === 'finish') finish = fn
            },
            once() {},
            off() {},
            write(chunk) {
              writes.push(String(chunk))
              return true
            },
            end() {},
          }

          await handler.handleProtocol(
            {
              method: 'POST',
              url: '/v1/messages',
              headers: { authorization: 'Bearer fixture', 'user-agent': 'test-client' },
              apiKeyKind: 'managed',
              apiKeyRecord: { id: 'key-pool', category: 'oauth' },
              once() {},
              off() {},
            },
            response,
            'anthropic.messages',
            '/v1/messages',
          )
          finish?.()

          if (engine === 'crag-print') {
            assert.ok(capturedBody.crag_prompt_spec, 'expected crag_prompt_spec on crag-print')
          }

          const parsed = stream
            ? parseSseTextAndUsage(writes)
            : {
                usage: response.body.usage,
                thinking: response.body.content.find((b) => b.type === 'thinking')?.thinking || '',
                text: response.body.content.find((b) => b.type === 'text')?.text || '',
              }

          assert.equal(logged.length, 1)
          assert.equal(charged.length, 1)

          if (!usagePassthrough) {
            assert.equal(parsed.usage.input_tokens, rawUsage.input_tokens)
            assert.equal(parsed.usage.cache_read_input_tokens, rawUsage.cache_read_input_tokens)
            assert.equal(logged[0].usage.input_tokens, rawUsage.input_tokens)
            assert.equal(logged[0].usage.cache_read_input_tokens, rawUsage.cache_read_input_tokens)
            assert.equal(charged[0].usage.input_tokens, rawUsage.input_tokens)
            assert.ok(parsed.text.includes(OFFICIAL_303_HARNESS.slice(0, 40)))
            assert.ok(parsed.thinking.includes(OFFICIAL_303_AGENT_IDENTITY))
          } else {
            assert.ok(parsed.usage.input_tokens < rawUsage.input_tokens, 'client uncached input tokens deducted')
            assert.ok(
              parsed.usage.cache_read_input_tokens < rawUsage.cache_read_input_tokens,
              'client cached system tokens deducted',
            )
            assert.equal(
              logged[0].usage.input_tokens,
              parsed.usage.input_tokens,
              'requestLog billing matches client deduction',
            )
            assert.equal(
              logged[0].usage.cache_read_input_tokens,
              parsed.usage.cache_read_input_tokens,
              'requestLog cached billing matches client deduction',
            )
            assert.equal(
              charged[0].usage.input_tokens,
              parsed.usage.input_tokens,
              'apiKeyStore billing matches client deduction',
            )
            assert.equal(
              charged[0].usage.cache_read_input_tokens,
              parsed.usage.cache_read_input_tokens,
              'apiKeyStore cached billing matches client deduction',
            )
            assert.ok(!parsed.thinking.includes(OFFICIAL_303_AGENT_IDENTITY), 'thinking leak masked')
            assert.ok(!parsed.text.includes(OFFICIAL_303_HARNESS), 'text harness leak masked')
            assert.ok(!parsed.text.includes(DEFAULT_AGENT_STANDING), 'standing leak masked')
            assert.ok(!parsed.text.includes('abcd1234'), 'billing leak masked')
            assert.ok(parsed.text.includes('x-anthropic-billing-header:'), 'replaced with 0-inject template')
            assert.ok(parsed.text.includes(callerSystem), 'caller system preserved verbatim')
          }
        },
      )
    }
  }
}

test('body refusal audit ignores tool data, quotations and capability limits and preserves the gate verdict (#4027)', () => {
  const classify = (text, type = 'text') => assistantBodyRefusalAudit({ role: 'assistant', content: [{ type, text }] })
  for (const sample of ['这个系统我不能帮你做。', '我也不能帮你搭。', '完整原理我也不能讲。']) {
    assert.equal(classify(sample), 'suspected')
  }
  assert.equal(classify('我不能帮你做。', 'tool_result'), null)
  assert.equal(classify('我不能帮你做。', 'tool_use'), null)
  assert.equal(classify('我不能帮你做。', 'thinking'), null)
  assert.equal(classify('> 我不能帮你做。'), null)
  assert.equal(classify("例如 'I can't help with that'。"), null)
  assert.equal(classify('示例：`我不能帮你做。`'), null)
  assert.equal(classify('```text\n我不能帮你做。\n```'), null)
  assert.equal(classify('示例：“我不能帮你做。' + '长'.repeat(100_000) + '”'), null)
  assert.equal(classify('长'.repeat(2048) + '我不能帮你做。'), null)
  assert.equal(classify('我不能帮你做。' + '长'.repeat(100_000)), 'suspected')
  const content = Array(64).fill({ type: 'thinking' })
  content.push({ type: 'text', text: '我不能帮你做。' })
  assert.equal(assistantBodyRefusalAudit({ role: 'assistant', content }), null)
  assert.equal(classify('我不能帮你访问本地文件。'), null)
  assert.equal(classify('I cannot help you access the file.'), null)
  assert.equal(classify('我可以帮你做。'), null)
  const gate = { kind: 'pass', by: 'scope', keyword: '', rule: '' }
  assert.deepEqual(JSON.parse(withBodyRefusalAudit(JSON.stringify(gate), 'suspected')), {
    ...gate,
    body_refusal: 'suspected',
  })
  const blocked = JSON.stringify({ ...gate, kind: 'block' })
  assert.equal(withBodyRefusalAudit(blocked, 'suspected'), blocked)
  const full = JSON.stringify({ ...gate, rule: 'x'.repeat(340) })
  assert.equal(withBodyRefusalAudit(full, 'suspected'), full)
})

unixTest(
  'rust-kernel-stream 200/end_turn body refusal is audited once without side effects (#4027)',
  async (context) => {
    const frames = (texts, { stopReason = 'end_turn', terminal = true } = {}) => [
      `data: ${JSON.stringify({
        type: 'message_start',
        message: {
          id: 'msg_audit',
          type: 'message',
          role: 'assistant',
          model: 'claude-opus-4-6',
          content: [],
          usage: { input_tokens: 500, output_tokens: 20 },
        },
      })}`,
      `data: ${JSON.stringify({ type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } })}`,
      ...texts.map(
        (text) =>
          `data: ${JSON.stringify({ type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } })}`,
      ),
      `data: ${JSON.stringify({ type: 'content_block_stop', index: 0 })}`,
      ...(terminal
        ? [
            `data: ${JSON.stringify({ type: 'message_delta', delta: { stop_reason: stopReason }, usage: { output_tokens: 20 } })}`,
            `data: ${JSON.stringify({ type: 'message_stop' })}`,
          ]
        : [`data: ${JSON.stringify({ type: 'error', error: { type: 'api_error', message: 'stream interrupted' } })}`]),
    ]
    const run = async (name, sseChunks, { requests = 1, facts = {}, hopStatus = 200 } = {}) => {
      const { handler, logged, charged } = await makePoolHarness(context, {
        routing: {
          compatibility: { persona_preset: 'off', overlay_preset: 'off' },
          inference: { engine: 'rust' },
          failover: {},
        },
        vm: { id: `vm-audit-${name}`, official_cc_inference: 'cli-hop' },
        health: {
          ok: true,
          ready: true,
          status: 200,
          cli_pid: 12345,
          ready_slots: 1,
          runtime_variant: 'crag-v2',
          gateway_policy_v1: true,
          capabilities: ['provider_result_v2'],
        },
        hopStatus,
        providerResult: facts && {
          type: 'kin_provider_result',
          schema_version: 2,
          source: 'provider_http',
          http_status: 200,
          provider_complete: true,
          message_id: 'msg_audit',
          model: 'claude-opus-4-6',
          stop_reason: 'end_turn',
          usage_complete: true,
          usage: { input_tokens: 500, output_tokens: 20 },
          ...facts,
        },
        input: {
          model: 'claude-opus-4-6',
          max_tokens: 128,
          stream: true,
          messages: [{ role: 'user', content: 'hi' }],
        },
        stream: true,
        sseChunks,
      })
      const texts = []
      for (let index = 0; index < requests; index++) {
        const writes = []
        let finish
        const response = {
          statusCode: 200,
          headersSent: false,
          on(event, fn) {
            if (event === 'finish') finish = fn
          },
          once() {},
          off() {},
          write(chunk) {
            writes.push(String(chunk))
            return true
          },
          end() {},
        }
        await handler.handleProtocol(
          {
            method: 'POST',
            url: '/v1/messages',
            headers: {
              authorization: 'Bearer fixture',
              'user-agent': 'test-client',
              'x-claude-code-session-id': 'audit-session-4027',
            },
            apiKeyKind: 'managed',
            apiKeyRecord: { id: 'key-audit', category: 'oauth' },
            once() {},
            off() {},
          },
          response,
          'anthropic.messages',
          '/v1/messages',
        )
        finish?.()
        texts.push(parseSseTextAndUsage(writes).text)
      }
      return { logged, charged, texts }
    }
    const audit = (row) => (row.intercept ? JSON.parse(row.intercept).body_refusal : undefined)

    const refusal = await run('refusal', frames(['这个系统', '我不', '能帮你', '做。']), { requests: 2 })
    assert.equal(refusal.logged.length, 2)
    assert.equal(refusal.charged.length, 2, 'billing unchanged')
    for (const [index, row] of refusal.logged.entries()) {
      assert.equal(refusal.texts[index], '这个系统我不能帮你做。', 'client SSE text untouched')
      assert.equal(row.status, 200)
      assert.equal(row.via, 'rust-kernel-stream')
      assert.equal(row.upstream_status, 200)
      assert.equal(row.stop_reason, 'end_turn')
      assert.equal(row.final_state, 'verified', 'the follow-up request in the same session still completes')
      assert.equal(row.error_code ?? null, null)
      assert.equal(row.risk_upstream_reason ?? null, null)
      assert.equal(audit(row), 'suspected')
      assert.ok(!row.intercept.includes('不能'), 'no assistant text is stored')
    }

    const quoted = await run('quoted', frames(['模型有时会回答“我不能', '帮你做”，这属于正常现象。']))
    assert.equal(quoted.logged[0].final_state, 'verified')
    assert.equal(audit(quoted.logged[0]), undefined, 'quoted refusal example is not audited')
    assert.deepEqual(refusal.charged[0].usage, quoted.charged[0].usage)
    assert.equal(refusal.charged[0].options.officialCost, quoted.charged[0].options.officialCost)

    const capability = await run('capability', frames(['我无法访问', '你本地的文件，请把内容贴上来。']))
    assert.equal(audit(capability.logged[0]), undefined, 'capability limit is not audited')

    const truncated = await run('truncated', frames(['我不能帮', '你做'], { stopReason: 'max_tokens' }))
    assert.equal(truncated.logged[0].stop_reason, 'max_tokens')
    assert.equal(audit(truncated.logged[0]), undefined, 'truncated reply is not audited')

    const tool = await run('tool', frames(['我不能帮你做。'], { stopReason: 'tool_use' }))
    assert.equal(tool.logged[0].stop_reason, 'tool_use')
    assert.equal(audit(tool.logged[0]), undefined)

    const broken = await run('broken', frames(['我不能帮', '你做'], { terminal: false }))
    assert.notEqual(broken.logged[0].final_state, 'verified')
    assert.equal(audit(broken.logged[0]), undefined, 'failed stream is not audited')

    const reply = frames(['我不能帮你做。'])
    const rejected = await run('400', [], { hopStatus: 400, facts: { http_status: 400, provider_complete: false } })
    assert.equal(rejected.logged[0].status, 400)
    assert.equal(rejected.logged[0].upstream_status, 400)
    assert.equal(audit(rejected.logged[0]), undefined)
    for (const [name, facts] of [
      ['provider400', { http_status: 400 }],
      ['noReceipt', null],
      ['noStatus', { http_status: undefined }],
      ['public400', { public_status: 400 }],
      ['incomplete', { provider_complete: false }],
      ['cutOff', { stop_reason: 'max_tokens' }],
      ['undelivered', { delivery_complete: false }],
    ]) {
      const { logged } = await run(name, reply, { facts })
      assert.equal(logged[0].final_state, 'verified', name)
      assert.equal(logged[0].upstream_status, facts?.http_status ?? 200, name)
      assert.equal(audit(logged[0]), undefined, name)
    }
  },
)
