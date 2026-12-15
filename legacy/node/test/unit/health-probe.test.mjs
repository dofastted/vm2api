import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { EventEmitter } from 'node:events'
import { fileURLToPath } from 'node:url'
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { WebSocket } from 'ws'
import { isClientStream } from '../../src/lib/protocol/convert.mjs'
import { CodexRuntimeStore, setActiveCodexRuntimeStore } from '../../src/lib/pool/codex-runtime-store.mjs'
import { createRoutingRuntime } from '../../src/lib/admin/routing-runtime.mjs'
import { createHandleProtocol } from '../../src/lib/protocol/handle-protocol.mjs'
import { createResponsesWsHandler } from '../../src/lib/protocol/responses-ws.mjs'
import {
  normalizeHealthProbeConfig,
  analyzeProbePrompt,
  isHealthShape,
  isSnapshotValid,
  decideHealthIntercept,
  inboundMatchesCacheModels,
  synthesizeProtocolResponse,
  formatHealthSse,
  healthUnavailableError,
  selectHealthProbeTargets,
  selectHealthProbeTargetsForModel,
  canonicalHealthModelKey,
  listPlatformCatalogModels,
  resolvePlatformProbeModels,
  createHealthProbeMonitor,
  hasCachedMessage,
  HEALTH_REAL_HEADER,
  HEALTH_VIA_CACHE,
  HEALTH_VIA_UNAVAILABLE,
  DEFAULT_HEALTH_PROBE,
} from '../../src/lib/admin/health-probe.mjs'

// The cache switch ships off. Intercept cases opt in.
const cfg = normalizeHealthProbeConfig({ enabled: true })

const unofficial = { 'user-agent': 'Go-http-client/2.0' }
const hiBody = {
  model: 'claude-haiku-4-5',
  max_tokens: 16,
  messages: [{ role: 'user', content: 'hi' }],
}

const cachedBody = {
  id: 'msg_01CachedHelloFromProbe',
  type: 'message',
  role: 'assistant',
  model: 'claude-haiku-4-5',
  content: [{ type: 'text', text: 'hello from cache' }],
  stop_reason: 'end_turn',
  stop_sequence: null,
  usage: { input_tokens: 12, output_tokens: 6 },
}

function cachedSnap(extra = {}) {
  return {
    ok: true,
    at: '2026-08-23T23:55:00.000Z',
    text: 'hello from cache',
    vm_id: 'vm-30',
    model: 'claude-haiku-4-5',
    body: { ...cachedBody },
    ...extra,
  }
}

test('probe cache ships off and can be turned on', () => {
  assert.equal(DEFAULT_HEALTH_PROBE.enabled, false)
  assert.equal(normalizeHealthProbeConfig().enabled, false)
  assert.equal(normalizeHealthProbeConfig({ enabled: false }).enabled, false)
  // Off means a third-party hello runs a real probe instead of a replay.
  assert.equal(
    decideHealthIntercept({
      headers: unofficial,
      body: hiBody,
      cfg: normalizeHealthProbeConfig({ enabled: false }),
      snapshot: cachedSnap(),
    }).action,
    'pass',
  )
})

test('normalize fills defaults and clamps', () => {
  const n = normalizeHealthProbeConfig({ interval_sec: 5, real: { outbound_mode: 'rewrite', max_tokens: 0 } })
  assert.equal(n.interval_sec, 30)
  assert.equal(n.probe_all_slots, false)
  assert.equal(n.concurrency, 1)
  assert.equal(normalizeHealthProbeConfig({ probe_all_slots: true, concurrency: 99 }).concurrency, 1)
  assert.equal(n.real.outbound_mode, 'official')
  assert.equal(n.real.prompt, 'hello')
  assert.equal(n.real.max_tokens, 64)
  assert.equal(normalizeHealthProbeConfig({ real: { outbound_mode: 'lite' } }).real.outbound_mode, 'official')
  assert.equal(normalizeHealthProbeConfig({ real: { outbound_mode: 'unofficial' } }).real.outbound_mode, 'unofficial')
  assert.equal(n.fail_closed, true)
  assert.equal(n.cache_ttl_sec, 900)
  assert.deepEqual(n.cache_models, [])
})

test('cache_ttl_sec is the validity window and aliases max_stale_sec', () => {
  const now = Date.parse('2026-08-24T00:00:00.000Z')
  const snap = { ok: true, at: '2026-08-23T23:50:00.000Z', text: 'ok' }
  const short = normalizeHealthProbeConfig({ cache_ttl_sec: 120 })
  const long = normalizeHealthProbeConfig({ max_stale_sec: 3600 })
  assert.equal(short.cache_ttl_sec, 120)
  assert.equal(short.max_stale_sec, 120)
  assert.equal(isSnapshotValid(snap, short, now), false)
  assert.equal(isSnapshotValid(snap, long, now), true)
})

test('cache_models restrict which inbound models are intercepted', () => {
  const limited = normalizeHealthProbeConfig({ cache_models: ['claude-haiku-4-5', 'claude-sonnet-5'] })
  assert.equal(inboundMatchesCacheModels({ model: 'claude-haiku-4-5' }, limited), true)
  assert.equal(inboundMatchesCacheModels({ model: 'claude-haiku-4-5-20251001' }, limited), true)
  assert.equal(inboundMatchesCacheModels({ model: 'claude-opus-5' }, limited), false)
  const now = Date.parse('2026-08-24T00:00:00.000Z')
  const snap = cachedSnap({ text: 'pong' })
  assert.equal(
    decideHealthIntercept({
      headers: unofficial,
      body: { ...hiBody, model: 'claude-opus-5' },
      cfg: limited,
      snapshot: snap,
      now,
    }).action,
    'pass',
  )
})

test('cache_model overrides the cached response model', () => {
  const pinned = normalizeHealthProbeConfig({ cache_model: 'claude-sonnet-5' })
  const msg = synthesizeProtocolResponse('anthropic.messages', hiBody, cachedSnap(), pinned)
  assert.equal(msg.model, 'claude-sonnet-5')
  assert.equal(msg.id, cachedBody.id)
})

test('hi + 16 tokens matches and respects match.max_tokens cap', () => {
  assert.equal(isHealthShape(unofficial, hiBody, cfg), true)
  assert.equal(isHealthShape(unofficial, { ...hiBody, max_tokens: 2048 }, cfg), false)
  const tight = normalizeHealthProbeConfig({ enabled: true, match: { max_tokens: 48 } })
  assert.equal(isHealthShape(unofficial, { ...hiBody, max_tokens: 64 }, tight), false)
  // Omitted stream (Go omitempty) and Accept must replay JSON, not SSE.
  assert.equal(isClientStream(hiBody, unofficial), false)
  assert.equal('stream' in hiBody, false)
})

test('official Claude Code is never a health shape', () => {
  const headers = { 'user-agent': 'claude-cli/2.1.241 (external, sdk-cli)' }
  const body = {
    ...hiBody,
    system: "You are Claude Code, Anthropic's official CLI for Claude.",
    metadata: {
      user_id: JSON.stringify({
        device_id: 'a'.repeat(64),
        account_uuid: '11111111-1111-4111-8111-111111111111',
        session_id: '22222222-2222-4222-8222-222222222222',
      }),
    },
  }
  assert.equal(isHealthShape(headers, body, cfg), false)
})

test('V13: bare official UA spoof is NOT skipped; complete verified CC headers or officialTraffic=true are skipped', () => {
  assert.equal(isHealthShape({ 'user-agent': 'claude-cli/2.1.241 (external, sdk-cli)' }, hiBody, cfg), true)
  assert.equal(
    isHealthShape({ 'user-agent': 'claude-cli/2.1.241 (external, sdk-cli)' }, hiBody, cfg, 'anthropic.messages', {
      officialTraffic: true,
    }),
    false,
  )
  const fullHeaders = {
    'user-agent': 'claude-cli/2.1.321 (external, sdk-cli)',
    'x-app': 'cli',
    'anthropic-version': '2023-06-01',
    'anthropic-dangerous-direct-browser-access': 'true',
    'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14',
    'x-stainless-lang': 'js',
    'x-stainless-os': 'Linux',
    'x-stainless-arch': 'x64',
    'x-stainless-runtime': 'node',
    'x-stainless-runtime-version': 'v26.12.1',
    'x-stainless-package-version': '0.128.0',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '600',
    'x-claude-code-session-id': '11111111-2222-4333-8444-555555555555',
  }
  assert.equal(isHealthShape(fullHeaders, hiBody, cfg), false)
})

test('bypass header skips match', () => {
  assert.equal(isHealthShape({ ...unofficial, [HEALTH_REAL_HEADER]: '1' }, hiBody, cfg), false)
})

test('system or tools or multi-turn are not probes', () => {
  assert.equal(isHealthShape(unofficial, { ...hiBody, system: 'x' }, cfg), false)
  assert.equal(isHealthShape(unofficial, { ...hiBody, tools: [{ name: 'x' }] }, cfg), false)
  assert.equal(
    isHealthShape(
      unofficial,
      {
        ...hiBody,
        messages: [
          { role: 'user', content: 'hi' },
          { role: 'assistant', content: 'yo' },
        ],
      },
      cfg,
    ),
    false,
  )
})

test('openai chat and completions extract the short user', () => {
  assert.equal(
    isHealthShape(
      unofficial,
      {
        model: 'claude-haiku-4-5',
        max_tokens: 16,
        messages: [{ role: 'user', content: 'hello' }],
      },
      cfg,
    ),
    true,
  )
  assert.equal(
    isHealthShape(
      unofficial,
      {
        model: 'claude-haiku-4-5',
        max_tokens: 8,
        prompt: 'ping',
      },
      cfg,
    ),
    true,
  )
})

test('valid snapshot vs stale / failed', () => {
  const now = Date.parse('2026-08-24T00:00:00.000Z')
  const fresh = { ok: true, at: '2026-08-23T23:55:00.000Z', text: 'ok' }
  const old = { ok: true, at: '2026-08-23T23:40:00.000Z', text: 'ok' }
  const failed = { ok: false, at: '2026-08-23T23:59:00.000Z', error: 'boom' }
  assert.equal(isSnapshotValid(fresh, cfg, now), true)
  assert.equal(isSnapshotValid(old, cfg, now), false)
  assert.equal(isSnapshotValid(failed, cfg, now), false)
})

test('decide: cache when valid, pass through transient miss, 503 only when no credential', () => {
  const now = Date.parse('2026-08-24T00:00:00.000Z')
  const snap = cachedSnap({ text: 'pong', vm_id: 'vm-01' })
  const cache = decideHealthIntercept({ headers: unofficial, body: hiBody, cfg, snapshot: snap, now })
  assert.equal(cache.action, 'cache')
  assert.equal(cache.via, HEALTH_VIA_CACHE)
  const transient = decideHealthIntercept({
    headers: unofficial,
    body: hiBody,
    cfg,
    snapshot: { ok: false, at: '2026-08-23T23:59:00.000Z', error: 'OAuth access token has been revoked.' },
    now,
  })
  assert.equal(transient.action, 'pass')
  const empty = decideHealthIntercept({ headers: unofficial, body: hiBody, cfg, snapshot: null, now })
  assert.equal(empty.action, 'pass')
  const fail = decideHealthIntercept({
    headers: unofficial,
    body: hiBody,
    cfg,
    snapshot: { ok: false, at: '2026-08-23T23:59:00.000Z', error: 'no_schedulable_credential' },
    now,
  })
  assert.equal(fail.action, 'fail')
  assert.equal(fail.via, HEALTH_VIA_UNAVAILABLE)
  const pass = decideHealthIntercept({
    headers: unofficial,
    body: hiBody,
    cfg: { ...cfg, fail_closed: false },
    snapshot: { ok: false, at: '2026-08-23T23:59:00.000Z', error: 'no_schedulable_credential' },
    now,
  })
  assert.equal(pass.action, 'pass')
})

test('disabled or non-probe body passes through', () => {
  assert.equal(
    decideHealthIntercept({
      headers: unofficial,
      body: hiBody,
      cfg: { ...cfg, enabled: false },
    }).action,
    'pass',
  )
  assert.equal(
    decideHealthIntercept({
      headers: unofficial,
      body: { ...hiBody, max_tokens: 2048, messages: [{ role: 'user', content: 'write a report' }] },
      cfg,
    }).action,
    'pass',
  )
})

test('replay cached Messages and chat.completions without synthesizing msg_health_*', () => {
  const snap = cachedSnap()
  const msg = synthesizeProtocolResponse('anthropic.messages', hiBody, snap)
  assert.equal(msg.id, 'msg_01CachedHelloFromProbe')
  assert.equal(msg.type, 'message')
  assert.equal(msg.stop_reason, 'end_turn')
  assert.equal(msg.content[0].text, 'hello from cache')
  assert.equal(msg.usage.output_tokens, 6)
  assert.equal(msg.kin, undefined)
  assert.doesNotMatch(msg.id, /msg_health_/)
  const chat = synthesizeProtocolResponse('openai.chat', { model: 'claude-haiku-4-5' }, snap)
  assert.equal(chat.object, 'chat.completion')
  assert.equal(chat.choices[0].message.content, 'hello from cache')
  assert.equal(chat.usage.total_tokens, 18)
  assert.match(chat.id, /^chatcmpl-msg_01CachedHelloFromProbe$/)
  assert.equal(synthesizeProtocolResponse('anthropic.messages', hiBody, { text: 'ok' }), null)
})

test('SSE Messages and chat.completions include the cached id and text', () => {
  const snap = cachedSnap({ body: { ...cachedBody, content: [{ type: 'text', text: 'ok-cache' }] } })
  const sse = formatHealthSse('anthropic.messages', hiBody, snap)
  assert.match(sse, /event: message_stop/)
  assert.match(sse, /ok-cache/)
  assert.match(sse, /msg_01CachedHelloFromProbe/)
  assert.doesNotMatch(sse, /msg_health_/)
  const chat = formatHealthSse('openai.chat', hiBody, snap)
  assert.match(chat, /chat.completion.chunk/)
  assert.match(chat, /\[DONE\]/)
  assert.match(chat, /chatcmpl-msg_01CachedHelloFromProbe/)
})

test('text-only snapshot is not a cache hit', () => {
  const now = Date.parse('2026-08-24T00:00:00.000Z')
  const snap = { ok: true, at: '2026-08-23T23:55:00.000Z', text: 'pong', vm_id: 'vm-01' }
  assert.equal(hasCachedMessage(snap), false)
  assert.equal(decideHealthIntercept({ headers: unofficial, body: hiBody, cfg, snapshot: snap, now }).action, 'pass')
})

test('503 body has health_unavailable and optional last_error', () => {
  const err = healthUnavailableError({ at: '2026-08-24T00:00:00.000Z', error: 'no slot' }, 'req-1')
  assert.equal(err.error.code, HEALTH_VIA_UNAVAILABLE)
  assert.equal(err.error.probed_at, '2026-08-24T00:00:00.000Z')
  assert.equal(err.error.last_error, 'no slot')
  assert.equal(err.error.request_id, 'req-1')
})

test('selectHealthProbeTargets uses summary credential flags', () => {
  const vms = [
    { id: 'vm-01', schedulable: true, status: 'running', has_token: true },
    { id: 'vm-02', schedulable: true, status: 'running', has_token: false },
    { id: 'vm-03', schedulable: false, status: 'running', has_token: true },
    { id: 'vm-04', schedulable: true, status: 'running', has_refresh: true, refresh_error: 'invalid_grant' },
    {
      id: 'vm-05',
      schedulable: true,
      status: 'running',
      has_refresh: true,
      cooldown_until: Date.now() + 60_000,
      cooldown_reason: 'authentication_failed_after_refresh',
    },
  ]
  assert.deepEqual(
    selectHealthProbeTargets(vms, cfg).map((v) => v.id),
    ['vm-01'],
  )
  const pinned = normalizeHealthProbeConfig({ real: { vm_ids: ['vm-02'] } })
  assert.deepEqual(selectHealthProbeTargets(vms, pinned), [])
})

test('selectHealthProbeTargets skips slots outside their working window', () => {
  const now = Date.parse('2026-09-17T12:00:00.000Z')
  const vms = [
    {
      id: 'vm-rest',
      schedulable: true,
      status: 'running',
      has_token: true,
      active_hours: { start: '20:00', end: '08:00', timezone: 'UTC' },
    },
    {
      id: 'vm-day',
      schedulable: true,
      status: 'running',
      has_token: true,
      active_hours: { start: '08:00', end: '20:00', timezone: 'UTC' },
    },
  ]
  assert.deepEqual(
    selectHealthProbeTargets(vms, cfg, now).map((v) => v.id),
    ['vm-day'],
  )
})

for (const dataplane of ['crag', 'wrap']) {
  test(`${dataplane} setup-token import recovers from an empty probe snapshot without another probe`, async () => {
    const vm = { id: 'vm-01', status: 'running', dataplane, platform: 'anthropic', claude: {} }
    let probeCalls = 0
    const monitor = createHealthProbeMonitor({
      config: { enabled: true, fail_closed: true, real: { vm_ids: [vm.id] } },
      listTargets: () => [vm],
      runChat: async () => {
        probeCalls += 1
      },
    })
    await monitor.runRealProbe()
    assert.equal(monitor.rawSnapshot().error, 'no_schedulable_credential')
    assert.equal(monitor.decide(unofficial, hiBody).action, 'fail')

    vm.claude = { mode: 'setup-token', has_access: true, has_refresh: true }
    assert.equal(monitor.decide(unofficial, hiBody).action, 'pass')
    vm.schedulable = false
    assert.equal(monitor.decide(unofficial, hiBody).action, 'fail')
    assert.equal(probeCalls, 0)
  })
}

test('probe_all_slots probes every target but snapshot uses first list success', async () => {
  const probed = []
  const monitor = createHealthProbeMonitor({
    config: { enabled: true, probe_all_slots: true, concurrency: 2, run_on_start: false },
    listTargets: () => [
      { id: 'vm-a', schedulable: true, status: 'running', has_token: true },
      { id: 'vm-b', schedulable: true, status: 'running', has_token: true },
      { id: 'vm-c', schedulable: true, status: 'running', has_token: true },
    ],
    runChat: async (vm) => {
      probed.push(vm.id)
      return {
        ok: true,
        text: vm.id,
        vm_id: vm.id,
        status: 200,
        model: 'claude-haiku-4-5',
        body: {
          id: `msg_${vm.id}`,
          type: 'message',
          role: 'assistant',
          model: 'claude-haiku-4-5',
          content: [{ type: 'text', text: vm.id }],
          stop_reason: 'end_turn',
          usage: { input_tokens: 1, output_tokens: 1 },
        },
      }
    },
  })
  await monitor.runRealProbe()
  assert.deepEqual(probed.sort(), ['vm-a', 'vm-b', 'vm-c'])
  assert.equal(monitor.rawSnapshot().vm_id, 'vm-a')
  assert.equal(monitor.rawSnapshot().body.id, 'msg_vm-a')
  monitor.stop()
})

test('default probe stops after first success', async () => {
  const probed = []
  const monitor = createHealthProbeMonitor({
    config: { enabled: true, run_on_start: false },
    listTargets: () => [
      { id: 'vm-a', schedulable: true, status: 'running', has_token: true },
      { id: 'vm-b', schedulable: true, status: 'running', has_token: true },
    ],
    runChat: async (vm) => {
      probed.push(vm.id)
      return {
        ok: true,
        text: 'ok',
        vm_id: vm.id,
        status: 200,
        model: 'claude-haiku-4-5',
        body: {
          id: 'msg_first',
          type: 'message',
          role: 'assistant',
          model: 'claude-haiku-4-5',
          content: [{ type: 'text', text: 'ok' }],
          stop_reason: 'end_turn',
          usage: { input_tokens: 1, output_tokens: 1 },
        },
      }
    },
  })
  await monitor.runRealProbe()
  assert.deepEqual(probed, ['vm-a'])
  monitor.stop()
})

test('monitor singleflight writes snapshot and fail_closed decides fail', async () => {
  let calls = 0
  const monitor = createHealthProbeMonitor({
    config: { enabled: true, interval_sec: 600, run_on_start: false },
    listTargets: () => [{ id: 'vm-01', schedulable: true, status: 'running', has_token: true }],
    runChat: async () => {
      calls += 1
      return {
        ok: true,
        text: 'hi',
        vm_id: 'vm-01',
        status: 200,
        model: 'claude-haiku-4-5',
        body: {
          id: 'msg_01RealProbeHi',
          type: 'message',
          role: 'assistant',
          model: 'claude-haiku-4-5',
          content: [{ type: 'text', text: 'hi' }],
          stop_reason: 'end_turn',
          usage: { input_tokens: 8, output_tokens: 2 },
        },
      }
    },
    now: () => Date.parse('2026-08-24T00:00:00.000Z'),
  })
  const [a, b] = await Promise.all([monitor.runRealProbe(), monitor.runRealProbe()])
  assert.equal(calls, 1)
  assert.equal(a.ok, true)
  assert.equal(b.vm_id, 'vm-01')
  assert.equal(a.message_id, 'msg_01RealProbeHi')
  assert.equal(monitor.rawSnapshot().body.id, 'msg_01RealProbeHi')
  const hit = monitor.decide(unofficial, hiBody)
  assert.equal(hit.action, 'cache')
  const replay = synthesizeProtocolResponse('anthropic.messages', hiBody, monitor.rawSnapshot())
  assert.equal(replay.id, 'msg_01RealProbeHi')
  assert.doesNotMatch(replay.id, /msg_health_/)
  monitor.stop()
})

test('failed real probe keeps a still-valid cached snapshot', async () => {
  let calls = 0
  const now = Date.parse('2026-08-24T00:00:00.000Z')
  const monitor = createHealthProbeMonitor({
    config: { enabled: true, interval_sec: 600, cache_ttl_sec: 900, run_on_start: false },
    listTargets: () => [{ id: 'vm-01', schedulable: true, status: 'running', has_token: true }],
    runChat: async () => {
      calls += 1
      if (calls === 1) {
        return {
          ok: true,
          text: 'hi',
          vm_id: 'vm-01',
          status: 200,
          model: 'claude-haiku-4-5',
          body: {
            id: 'msg_01KeepOnFail',
            type: 'message',
            role: 'assistant',
            content: [{ type: 'text', text: 'hi' }],
            stop_reason: 'end_turn',
            usage: { input_tokens: 4, output_tokens: 1 },
          },
        }
      }
      return { ok: false, error: { message: 'OAuth access token has been revoked.' }, status: 401 }
    },
    now: () => now,
  })
  const first = await monitor.runRealProbe()
  assert.equal(first.ok, true)
  const second = await monitor.runRealProbe()
  assert.equal(second.ok, true)
  assert.equal(monitor.rawSnapshot().last_error, 'OAuth access token has been revoked.')
  assert.equal(monitor.rawSnapshot().body.id, 'msg_01KeepOnFail')
  assert.equal(monitor.decide(unofficial, hiBody).action, 'cache')
  monitor.stop()
})

test('default match tokens default to 1024 for broad health probe coverage', () => {
  assert.equal(DEFAULT_HEALTH_PROBE.match.max_tokens, 1024)
})

const cc = "You are Claude Code, Anthropic's official CLI for Claude."

test('account probe matches even with a claude-cli UA', () => {
  const body = {
    model: 'claude-sonnet-4-5-20250929',
    max_tokens: 1024,
    temperature: 1,
    stream: true,
    system: [{ type: 'text', text: cc, cache_control: { type: 'ephemeral' } }],
    metadata: { user_id: 'user_x_account__session_y' },
    messages: [{ role: 'user', content: [{ type: 'text', text: 'hi', cache_control: { type: 'ephemeral' } }] }],
  }
  const headers = { 'user-agent': 'claude-cli/2.1.258 (external, cli)', 'x-app': 'cli' }
  assert.equal(isHealthShape(headers, body, cfg, 'anthropic.messages'), true)
  assert.equal(isHealthShape(headers, { ...body, max_tokens: 2048 }, cfg, 'anthropic.messages'), false)
  assert.equal(isHealthShape(headers, { ...body, tools: [{ name: 'Bash' }] }, cfg, 'anthropic.messages'), false)
  assert.equal(
    isHealthShape(
      headers,
      { ...body, messages: [{ role: 'user', content: 'refactor this' }] },
      cfg,
      'anthropic.messages',
    ),
    false,
  )
  const off = normalizeHealthProbeConfig({ enabled: true, match: { sub2api_account_test: false } })
  assert.equal(isHealthShape(headers, body, off, 'anthropic.messages'), false)
})

test('chat and responses probes match without max_tokens', () => {
  const chat = { model: 'claude-haiku-4-5', stream: true, messages: [{ role: 'user', content: 'hi' }] }
  assert.equal(isHealthShape(unofficial, chat, cfg, 'openai.chat'), true)
  const responses = {
    model: 'gpt-5.4',
    stream: true,
    instructions: 'You are Codex, based on GPT-5. '.repeat(20),
    input: [{ role: 'user', content: [{ type: 'input_text', text: 'hi' }] }],
  }
  assert.equal(isHealthShape(unofficial, responses, cfg, 'openai.responses'), true)
  assert.equal(
    isHealthShape(unofficial, { model: 'gpt-5.4', input: [{ role: 'user', content: 'hi' }] }, cfg, 'openai.responses'),
    true,
  )
  // Missing max_tokens matches on /v1/messages when allow_missing_max_tokens is enabled (default), and rejects when disabled.
  assert.equal(isHealthShape(unofficial, chat, cfg, 'anthropic.messages'), true)
  const requireTokensCfg = normalizeHealthProbeConfig({
    enabled: true,
    match: { allow_missing_max_tokens: false },
  })
  assert.equal(isHealthShape(unofficial, chat, requireTokensCfg, 'anthropic.messages'), false)
  // Real chat turns still pass through.
  assert.equal(
    isHealthShape(unofficial, { ...chat, messages: [{ role: 'user', content: 'write a parser' }] }, cfg, 'openai.chat'),
    false,
  )
})

test('decide routes GPT models to the openai snapshot', async () => {
  const monitor = createHealthProbeMonitor({
    config: { enabled: true, run_on_start: false, real: { openai_model: 'gpt-5.4' } },
    listTargets: () => [
      { id: 'vm-01', platform: 'anthropic', schedulable: true, status: 'running', has_token: true },
      { id: 'vm-codex', platform: 'openai', schedulable: true, status: 'running', has_token: true },
    ],
    runChat: async (vm, real) => ({
      ok: true,
      status: 200,
      text: vm.id,
      vm_id: vm.id,
      model: real.model,
      body: {
        id: `msg_${vm.id}`,
        content: [{ type: 'text', text: vm.id }],
        usage: { input_tokens: 1, output_tokens: 1 },
      },
    }),
  })
  await monitor.runRealProbe()
  const gpt = monitor.decide(unofficial, { model: 'gpt-5.4', input: 'hi' }, 'openai.responses')
  assert.equal(gpt.action, 'cache')
  assert.equal(gpt.snapshot.vm_id, 'vm-codex')
  const claude = monitor.decide(unofficial, hiBody, 'anthropic.messages')
  assert.equal(claude.snapshot.vm_id, 'vm-01')
  assert.equal(monitor.getSnapshots().openai.ok, true)
  monitor.stop()
})

test('no openai_model leaves GPT probes to the pool', async () => {
  const monitor = createHealthProbeMonitor({
    config: { enabled: true, run_on_start: false },
    listTargets: () => [{ id: 'vm-01', platform: 'anthropic', schedulable: true, status: 'running', has_token: true }],
    runChat: async () => ({ ok: true, status: 200, text: 'x', body: { id: 'msg_x', content: [] } }),
  })
  await monitor.runRealProbe()
  assert.equal(monitor.decide(unofficial, { model: 'gpt-5.4', input: 'hi' }, 'openai.responses').action, 'pass')
  monitor.stop()
})

test('health probe streams include protocol-specific completion markers', () => {
  const snap = cachedSnap()
  const chat = formatHealthSse('openai.chat', { model: 'claude-haiku-4-5' }, snap, cfg)
  assert.ok(chat.endsWith('\n\n'))
  const chatData = chat.split('\n').filter((l) => l.startsWith('data: '))
  assert.equal(chatData.at(-1), 'data: [DONE]')
  const finish = JSON.parse(chatData.at(-2).slice(6))
  assert.equal(finish.choices[0].finish_reason, 'stop')
  assert.ok(finish.usage && Number.isFinite(finish.usage.prompt_tokens))

  const cmp = formatHealthSse('openai.completions', { model: 'gpt-3.5-turbo-instruct' }, snap, cfg)
  assert.ok(cmp.endsWith('\n\n'))
  const cmpData = cmp.split('\n').filter((l) => l.startsWith('data: '))
  assert.equal(cmpData.at(-1), 'data: [DONE]')

  const resp = formatHealthSse('openai.responses', { model: 'gpt-5.4' }, snap, cfg)
  assert.ok(resp.endsWith('\n\n'))
  const events = resp
    .split('\n')
    .filter((l) => l.startsWith('event: '))
    .map((l) => l.slice(7))
  assert.deepEqual(events, ['response.created', 'response.output_text.delta', 'response.completed'])
  const completed = JSON.parse(
    resp
      .split('\n')
      .filter((l) => l.startsWith('data: '))
      .at(-1)
      .slice(6),
  )
  assert.equal(completed.response.status, 'completed')
  assert.ok(completed.response.usage)

  const msg = formatHealthSse('anthropic.messages', hiBody, snap, cfg)
  assert.ok(msg.endsWith('\n\n'))
  assert.match(msg, /event: message_stop/)
})

test('three platforms configure and toggle independently without cross-coupling', async () => {
  const probed = []
  const monitor = createHealthProbeMonitor({
    config: {
      run_on_start: false,
      anthropic: { enabled: false, models: ['claude-haiku-4-5'] },
      openai: { enabled: true, interval_sec: 120, cache_ttl_sec: 300, models: ['gpt-5.4', 'gpt-5.4-mini'] },
      google: { enabled: false, models: ['gemini-3-flash'] },
    },
    listTargets: () => [
      { id: 'vm-claude', platform: 'anthropic', schedulable: true, status: 'running', has_token: true },
      { id: 'vm-codex', platform: 'openai', schedulable: true, status: 'running', has_token: true },
    ],
    runChat: async (vm, real) => {
      probed.push(`${vm.id}:${real.model}`)
      return {
        ok: true,
        status: 200,
        text: `ok:${real.model}`,
        vm_id: vm.id,
        model: real.model,
        body: {
          id: `msg_${real.model}`,
          content: [{ type: 'text', text: `ok:${real.model}` }],
          usage: { input_tokens: 2, output_tokens: 2 },
        },
      }
    },
  })

  const normalized = monitor.getConfig()
  assert.equal(normalized.enabled, true)
  assert.equal(normalized.anthropic.enabled, false)
  assert.equal(normalized.openai.enabled, true)
  assert.equal(normalized.openai.interval_sec, 120)
  assert.equal(normalized.openai.cache_ttl_sec, 300)
  assert.equal(normalized.google.enabled, false)

  await monitor.runRealProbe()
  // Only OpenAI is enabled; Anthropic and Google must not be probed.
  assert.deepEqual(probed, ['vm-codex:gpt-5.4', 'vm-codex:gpt-5.4-mini'])

  // OpenAI models hit their own per-model snapshots.
  const hit54 = monitor.decide(unofficial, { model: 'gpt-5.4', input: 'hi' }, 'openai.responses')
  assert.equal(hit54.action, 'cache')
  assert.equal(hit54.snapshot.model, 'gpt-5.4')
  assert.equal(hit54.snapshot.body.id, 'msg_gpt-5.4')

  const hitMini = monitor.decide(unofficial, { model: 'gpt-5.4-mini', input: 'hi' }, 'openai.responses')
  assert.equal(hitMini.action, 'cache')
  assert.equal(hitMini.snapshot.model, 'gpt-5.4-mini')
  assert.equal(hitMini.snapshot.body.id, 'msg_gpt-5.4-mini')

  // Uncached OpenAI model and disabled Anthropic platform pass through strictly.
  assert.equal(monitor.decide(unofficial, { model: 'gpt-5.3-codex', input: 'hi' }, 'openai.responses').action, 'pass')
  assert.equal(monitor.decide(unofficial, hiBody, 'anthropic.messages').action, 'pass')

  const openaiView = monitor.getSnapshots().openai
  assert.equal(openaiView.total_models, 2)
  assert.equal(openaiView.ok_models, 2)
  assert.equal(openaiView.failed_models, 0)
  assert.deepEqual(
    openaiView.models.map((m) => m.model),
    ['gpt-5.4', 'gpt-5.4-mini'],
  )
  monitor.stop()
})

test('strict per-model isolation and alias canonicalization on Anthropic', async () => {
  const probed = []
  const monitor = createHealthProbeMonitor({
    config: {
      run_on_start: false,
      anthropic: {
        enabled: true,
        models: ['claude-haiku-4-5', 'claude-opus-5-5'],
      },
    },
    listTargets: () => [{ id: 'vm-01', platform: 'anthropic', schedulable: true, status: 'running', has_token: true }],
    runChat: async (vm, real) => {
      probed.push(real.model)
      return {
        ok: true,
        status: 200,
        text: `reply:${real.model}`,
        vm_id: vm.id,
        model: real.model,
        body: {
          id: `msg_${real.model}`,
          content: [{ type: 'text', text: `reply:${real.model}` }],
          usage: { input_tokens: 3, output_tokens: 2 },
        },
      }
    },
  })

  await monitor.runRealProbe({ platform: 'anthropic' })
  assert.deepEqual(probed, ['claude-haiku-4-5', 'claude-opus-5-5'])

  // Canonical aliases resolve to the exact model cache.
  const datedHaiku = monitor.decide(unofficial, { ...hiBody, model: 'claude-haiku-4-5-20251001' }, 'anthropic.messages')
  assert.equal(datedHaiku.action, 'cache')
  assert.equal(datedHaiku.snapshot.body.id, 'msg_claude-haiku-4-5')

  const dottedOpus55 = monitor.decide(unofficial, { ...hiBody, model: 'claude-opus-5.5[1m]' }, 'anthropic.messages')
  assert.equal(dottedOpus55.action, 'cache')
  assert.equal(dottedOpus55.snapshot.body.id, 'msg_claude-opus-5-5')

  // Unconfigured / different models (even prefix sibling claude-opus-5) must pass through.
  assert.equal(monitor.decide(unofficial, { ...hiBody, model: 'claude-opus-5' }, 'anthropic.messages').action, 'pass')
  assert.equal(
    monitor.decide(unofficial, { ...hiBody, model: 'claude-sonnet-4-6' }, 'anthropic.messages').action,
    'pass',
  )

  // Removing a model from config prunes its cached snapshot immediately.
  monitor.setConfig(
    {
      ...monitor.getConfig(),
      anthropic: { ...monitor.getConfig().anthropic, models: ['claude-haiku-4-5'] },
    },
    { restart: false },
  )
  assert.equal(monitor.decide(unofficial, { ...hiBody, model: 'claude-opus-5-5' }, 'anthropic.messages').action, 'pass')
  assert.equal(
    monitor.decide(unofficial, { ...hiBody, model: 'claude-haiku-4-5' }, 'anthropic.messages').action,
    'cache',
  )
  monitor.stop()
})

test('all_models mode dynamically resolves enabled models per platform with deduplication', async () => {
  const anthropicCatalog = listPlatformCatalogModels('anthropic', {
    listPlatformModels: () => [
      { id: 'auto', enabled: true, family: 'auto' },
      { id: 'claude-haiku-4-5-20251001', enabled: true, family: 'haiku' },
      { id: 'claude-haiku-4-5', enabled: true, family: 'haiku' },
      { id: 'claude-sonnet-4-6', enabled: true, family: 'sonnet' },
      { id: 'claude-opus-4-6', enabled: false, family: 'opus' },
      { id: 'gpt-5.4', enabled: true, family: 'codex' },
    ],
  })
  assert.deepEqual(
    anthropicCatalog.map((m) => m.id),
    ['claude-haiku-4-5-20251001', 'claude-sonnet-4-6'],
  )

  const resolvedOpenai = resolvePlatformProbeModels(
    'openai',
    normalizeHealthProbeConfig({ openai: { enabled: true, all_models: true } }),
    {
      listPlatformModels: () => [
        { id: 'gpt-5.4', enabled: true, family: 'codex' },
        { id: 'gpt-5.4-mini', enabled: true, family: 'codex' },
        { id: 'gpt-5.3-codex', enabled: false, family: 'codex' },
      ],
    },
  )
  assert.deepEqual(resolvedOpenai, ['gpt-5.4', 'gpt-5.4-mini'])
  assert.equal(
    canonicalHealthModelKey('anthropic', 'claude-haiku-4-5'),
    canonicalHealthModelKey('anthropic', 'claude-haiku-4-5-20251001'),
  )
})

test('per-model slot gating respects allowed_models and fable_requires_max', async () => {
  const vms = [
    {
      id: 'vm-pro',
      platform: 'anthropic',
      schedulable: true,
      status: 'running',
      has_token: true,
      account_tier: 'pro',
      allowed_models: ['claude-haiku-4-5-20251001'],
    },
    {
      id: 'vm-max',
      platform: 'anthropic',
      schedulable: true,
      status: 'running',
      has_token: true,
      account_tier: 'max',
    },
  ]
  const multiCfg = normalizeHealthProbeConfig({
    anthropic: { enabled: true, models: ['claude-haiku-4-5', 'claude-fable-5'] },
  })
  assert.deepEqual(
    selectHealthProbeTargetsForModel(vms, multiCfg, 'anthropic', 'claude-haiku-4-5', Date.now(), {
      fableRequiresMax: true,
    }).map((v) => v.id),
    ['vm-pro', 'vm-max'],
  )
  assert.deepEqual(
    selectHealthProbeTargetsForModel(vms, multiCfg, 'anthropic', 'claude-fable-5', Date.now(), {
      fableRequiresMax: true,
    }).map((v) => v.id),
    ['vm-max'],
  )

  const calls = []
  const monitor = createHealthProbeMonitor({
    config: { run_on_start: false, anthropic: { enabled: true, models: ['claude-fable-5'] } },
    getFableRequiresMax: () => true,
    listTargets: () => vms,
    runChat: async (vm, real) => {
      calls.push(`${vm.id}:${real.model}`)
      return {
        ok: true,
        status: 200,
        text: 'fable-ok',
        vm_id: vm.id,
        model: real.model,
        body: {
          id: 'msg_fable',
          content: [{ type: 'text', text: 'fable-ok' }],
          usage: { input_tokens: 1, output_tokens: 1 },
        },
      }
    },
  })
  await monitor.runRealProbe({ platform: 'anthropic' })
  assert.deepEqual(calls, ['vm-max:claude-fable-5'])
  monitor.stop()
})

test('runRealProbe supports single-model targeted reprobe', async () => {
  const probed = []
  const monitor = createHealthProbeMonitor({
    config: {
      run_on_start: false,
      anthropic: { enabled: true, models: ['claude-haiku-4-5', 'claude-sonnet-4-6'] },
    },
    listTargets: () => [{ id: 'vm-01', platform: 'anthropic', schedulable: true, status: 'running', has_token: true }],
    runChat: async (vm, real) => {
      probed.push(real.model)
      return {
        ok: true,
        status: 200,
        text: real.model,
        vm_id: vm.id,
        model: real.model,
        body: { id: `msg_${real.model}_${probed.length}`, content: [{ type: 'text', text: real.model }] },
      }
    },
  })
  await monitor.runRealProbe({ platform: 'anthropic' })
  assert.deepEqual(probed, ['claude-haiku-4-5', 'claude-sonnet-4-6'])

  probed.length = 0
  const single = await monitor.runRealProbe({ platform: 'anthropic', model: 'claude-sonnet-4-6' })
  assert.deepEqual(probed, ['claude-sonnet-4-6'])
  assert.equal(single.ok, true)
  assert.equal(single.model, 'claude-sonnet-4-6')
  monitor.stop()
})

test('selectHealthProbeTargets uses unified readVmTempPark and merged Codex runtime state (A13)', (t) => {
  const now = Date.now()
  t.after(() => setActiveCodexRuntimeStore(null))

  // 1. Summary VM with top-level temp_unschedulable_* (no nested claude object) must be excluded on auth park.
  // 2. VM with expired cooldown_until but active claude.temp_unschedulable_until must still be excluded.
  const vms = [
    {
      id: 'vm-summary-parked',
      platform: 'anthropic',
      schedulable: true,
      status: 'running',
      has_token: true,
      temp_unschedulable_until: now + 60_000,
      temp_unschedulable_reason: 'authentication_failed_after_refresh',
    },
    {
      id: 'vm-skewed-cool',
      platform: 'anthropic',
      schedulable: true,
      status: 'running',
      cooldown_until: now - 10_000,
      cooldown_reason: 'quota_5h_header',
      claude: {
        has_access: true,
        temp_unschedulable_until: now + 60_000,
        temp_unschedulable_reason: 'authentication_failed_after_refresh',
      },
    },
    {
      id: 'vm-healthy',
      platform: 'anthropic',
      schedulable: true,
      status: 'running',
      has_token: true,
    },
  ]
  assert.deepEqual(
    selectHealthProbeTargets(vms, cfg, now, 'anthropic').map((v) => v.id),
    ['vm-healthy'],
  )

  // 3. Raw Codex VM whose static vm.json looks healthy must honor live CodexRuntimeStore auth park / refresh error.
  setActiveCodexRuntimeStore({
    mergeVm(vm) {
      if (vm.id === 'codex-live-parked') {
        return {
          ...vm,
          temp_unschedulable_until: now + 60_000,
          temp_unschedulable_reason: 'authentication_failed_after_refresh',
        }
      }
      if (vm.id === 'codex-live-revoked') {
        return { ...vm, refresh_error: 'oauth_revoked' }
      }
      return vm
    },
  })
  const codexVms = [
    { id: 'codex-live-parked', platform: 'openai', schedulable: true, status: 'running', has_token: true },
    { id: 'codex-live-revoked', platform: 'openai', schedulable: true, status: 'running', has_token: true },
    { id: 'codex-live-ok', platform: 'openai', schedulable: true, status: 'running', has_token: true },
  ]
  assert.deepEqual(
    selectHealthProbeTargets(codexVms, cfg, now, 'openai').map((v) => v.id),
    ['codex-live-ok'],
  )
})

const CONTRACT_FIXTURE_PATH = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  '../../../../test/fixtures/health-probe-contract.json',
)
const CONTRACT_FIXTURE = JSON.parse(fs.readFileSync(CONTRACT_FIXTURE_PATH, 'utf8'))

test('shared golden contract fixture: factory defaults and pong/instructional probe shapes', () => {
  const dc = CONTRACT_FIXTURE.default_contract
  assert.equal(DEFAULT_HEALTH_PROBE.enabled, dc.enabled)
  assert.equal(DEFAULT_HEALTH_PROBE.realtime_probe, dc.realtime_probe)
  assert.equal(DEFAULT_HEALTH_PROBE.cache_default.enabled, dc.cache_default.enabled)
  assert.equal(DEFAULT_HEALTH_PROBE.cache_default.text, dc.cache_default.text)
  assert.equal(DEFAULT_HEALTH_PROBE.cache_default.pong_text, dc.cache_default.pong_text)
  assert.equal(DEFAULT_HEALTH_PROBE.match.max_tokens, dc.match.max_tokens)
  assert.equal(DEFAULT_HEALTH_PROBE.match.max_prompt_chars, dc.match.max_prompt_chars)
  assert.equal(DEFAULT_HEALTH_PROBE.real.max_tokens, dc.real_max_tokens)
  for (const p of dc.match.prompts) {
    assert.ok(DEFAULT_HEALTH_PROBE.match.prompts.includes(p), `missing default prompt: ${p}`)
  }

  const globalCfg = normalizeHealthProbeConfig({ cache_default: { enabled: true }, realtime_probe: false })
  assert.equal(globalCfg.enabled, true)
  assert.equal(globalCfg.cache_default.enabled, true)
  assert.equal(globalCfg.realtime_probe, false)
  // Orthogonal global cache_default activation never mutates per-platform active probe switches.
  assert.equal(globalCfg.anthropic.enabled, false)
  assert.equal(globalCfg.openai.enabled, false)
  assert.equal(globalCfg.google.enabled, false)

  for (const c of CONTRACT_FIXTURE.probe_shape_cases) {
    const matched = isHealthShape(c.headers, c.body, globalCfg, c.protocol, {
      ...(typeof c.official_traffic === 'boolean' ? { officialTraffic: c.official_traffic } : {}),
    })
    assert.equal(matched, c.expect_match, `isHealthShape mismatch for case: ${c.name}`)
    if (c.expect_match && c.expect_reply_text) {
      const decision = decideHealthIntercept({
        headers: c.headers,
        body: c.body,
        cfg: globalCfg,
        protocol: c.protocol,
        officialTraffic: c.official_traffic,
      })
      assert.equal(decision.action, 'cache', `expected cache action for ${c.name}`)
      assert.equal(decision.via, HEALTH_VIA_CACHE)
      assert.equal(decision.source, 'default')
      assert.equal(decision.snapshot.text, c.expect_reply_text, `wrong reply text for ${c.name}`)
      assert.doesNotMatch(decision.snapshot.body.id, /msg_health_/)

      const rendered = synthesizeProtocolResponse(c.protocol, c.body, decision.snapshot, globalCfg)
      assert.ok(rendered, `expected JSON response for ${c.protocol} (${c.name})`)
      const sse = formatHealthSse(c.protocol, c.body, decision.snapshot, globalCfg)
      assert.ok(sse.includes(c.expect_reply_text), `expected SSE to contain ${c.expect_reply_text} for ${c.name}`)
    }
  }
})

test('global cache_default + realtime_probe=false disables background probing and adapts live vs default', async () => {
  let upstreamCalls = 0
  const monitor = createHealthProbeMonitor({
    config: {
      cache_default: { enabled: true, text: 'ok', pong_text: 'pong' },
      realtime_probe: false,
      anthropic: { enabled: true, interval_sec: 30 },
      openai: { enabled: true, interval_sec: 30 },
    },
    listTargets: () => [{ id: 'vm-1', status: 'running', schedulable: true, has_token: true }],
    runChat: async () => {
      upstreamCalls += 1
      return {
        ok: true,
        status: 200,
        vm_id: 'vm-1',
        model: 'claude-haiku-4-5',
        text: 'upstream-ok',
        body: {
          ...cachedBody,
          content: [{ type: 'text', text: 'upstream-ok' }],
        },
      }
    },
  })

  const startRes = monitor.start({ immediate: true })
  assert.deepEqual(startRes, { started: false, reason: 'realtime_probe_disabled' })
  await new Promise((r) => setTimeout(r, 20))
  assert.equal(upstreamCalls, 0)
  assert.equal(monitor.getSnapshots().anthropic.realtime_probe, false)
  assert.equal(monitor.getSnapshots().anthropic.cache_default_enabled, true)

  // Manual single-shot probe still works on demand and populates live snapshot.
  await monitor.runRealProbe({ platform: 'anthropic' })
  assert.equal(upstreamCalls, 1)

  // Non-instructional probe replays valid live snapshot; explicit pong instruction returns pong.
  const dHi = monitor.decide(unofficial, hiBody, 'anthropic.messages')
  assert.equal(dHi.action, 'cache')
  assert.equal(dHi.source, 'snapshot')
  assert.equal(dHi.snapshot.text, 'upstream-ok')

  const dPongInstr = monitor.decide(
    unofficial,
    { model: 'claude-haiku-4-5', max_tokens: 32, messages: [{ role: 'user', content: 'Reply with pong' }] },
    'anthropic.messages',
  )
  assert.equal(dPongInstr.action, 'cache')
  assert.equal(dPongInstr.source, 'default')
  assert.equal(dPongInstr.snapshot.text, 'pong')

  // OpenAI Completions without max_tokens also returns default cached response.
  const dCmp = monitor.decide(unofficial, { model: 'gpt-5.4', prompt: 'pong' }, 'openai.completions')
  assert.equal(dCmp.action, 'cache')
  assert.equal(dCmp.source, 'default')
  assert.equal(dCmp.snapshot.text, 'ok')
  const cmpJson = synthesizeProtocolResponse('openai.completions', { model: 'gpt-5.4', prompt: 'pong' }, dCmp.snapshot)
  assert.equal(cmpJson.choices[0].text, 'ok')

  // Analyze helper guard check: long user message mentioning pong is never classified as probe.
  assert.equal(
    analyzeProbePrompt('Explain how ping and pong frames work in HTTP/2.', DEFAULT_HEALTH_PROBE.match).matched,
    false,
  )

  // Routing runtime orthogonal patch check: enabling cache_default + realtime_probe=false preserves anthropic.enabled=false.
  let savedRouting = { health_probe: normalizeHealthProbeConfig({}) }
  const runtime = createRoutingRuntime({
    getRoutingConfig: () => savedRouting,
    setRoutingConfig: (next) => {
      savedRouting = next
    },
    getHealthMonitor: () => monitor,
  })
  runtime.applyHealthProbeRoutingBody(
    { health_probe: { enabled: true, cache_default: { enabled: true }, realtime_probe: false } },
    savedRouting.health_probe,
  )
  assert.equal(savedRouting.health_probe.enabled, true)
  assert.equal(savedRouting.health_probe.cache_default.enabled, true)
  assert.equal(savedRouting.health_probe.realtime_probe, false)
  assert.equal(savedRouting.health_probe.anthropic.enabled, false)
  assert.equal(savedRouting.health_probe.openai.enabled, false)
  assert.equal(savedRouting.health_probe.google.enabled, false)

  monitor.stop()
})

test('CodexRuntimeStore PG async mode broadcasts critical sched: invalidation only after PG UNNEST commits and queues mid-flight remote refreshes', async (t) => {
  const committedRows = new Map()
  let gateNextUnnest = true
  let failNextUnnest = false
  let releaseUnnest = null
  const unnestEntered = new Promise((resolve) => {
    releaseUnnest = resolve
  })
  let commitUnnest = null
  const unnestGate = new Promise((resolve) => {
    commitUnnest = resolve
  })

  let gateSelect = false
  let releaseSelect = null
  let selectEnteredResolve = null
  const selectEntered = new Promise((resolve) => {
    selectEnteredResolve = resolve
  })
  const selectGate = new Promise((resolve) => {
    releaseSelect = resolve
  })

  const fakePgPool = {
    async query(sql, params) {
      const text = String(sql)
      if (/INSERT INTO codex_slot_runtime[\s\S]*UNNEST/i.test(text)) {
        if (failNextUnnest) {
          failNextUnnest = false
          throw new Error('transient_pg_unnest_error')
        }
        if (gateNextUnnest) {
          gateNextUnnest = false
          releaseUnnest()
          await unnestGate
        }
        const ids = params[0] || []
        for (let i = 0; i < ids.length; i += 1) {
          committedRows.set(ids[i], {
            vm_id: params[0][i],
            chatgpt_account_id: params[1][i],
            email: params[2][i],
            plan_type: params[3][i],
            chatgpt_plan_type: params[4][i],
            subscription_active_until: params[5][i],
            extra_json: params[6][i],
            credits_json: params[7][i],
            reset_credits_json: params[8][i],
            window_history_json: params[9][i],
            used_5h_pct: params[10][i],
            used_7d_pct: params[11][i],
            reset_5h_at: params[12][i],
            reset_7d_at: params[13][i],
            limited_until_ms: params[14][i],
            temp_unschedulable_until_ms: params[15][i],
            temp_unschedulable_reason: params[16][i],
            refresh_error: params[17][i],
            refresh_error_at: params[18][i],
            usage_updated_at: params[19][i],
            updated_at: params[20][i],
          })
        }
        return { rowCount: ids.length }
      }
      if (/SELECT[\s\S]*FROM codex_slot_runtime/i.test(text)) {
        const snapshot = [...committedRows.values()].map((r) => ({ ...r }))
        if (gateSelect) {
          gateSelect = false
          selectEnteredResolve()
          await selectGate
        }
        return { rows: snapshot }
      }
      return { rows: [], rowCount: 0 }
    },
  }

  const listenersB = []
  let localInvalidationsA = 0
  const broadcasts = []
  const schedA = {
    invalidateSchedulingSnapshot({ broadcast } = {}) {
      if (!broadcast) localInvalidationsA += 1
    },
    bumpRevision(ev) {
      broadcasts.push(ev)
      for (const fn of listenersB) {
        fn({ prefixes: ['sched:'], origin: 'inst-a' })
      }
    },
  }
  const storeA = new CodexRuntimeStore({
    pgPool: fakePgPool,
    flushIntervalMs: 60_000,
    cacheRuntime: {
      client: { instanceId: 'inst-a', hasRedis: false },
      scheduler: schedA,
    },
  })
  const storeB = new CodexRuntimeStore({
    pgPool: fakePgPool,
    flushIntervalMs: 60_000,
    cacheRuntime: {
      client: {
        instanceId: 'inst-b',
        hasRedis: false,
        onInvalidate(fn) {
          listenersB.push(fn)
          return () => {}
        },
      },
      scheduler: {},
    },
  })
  t.after(async () => {
    // Open every gate first: a failed assertion must end as a red test, not a hung close().
    commitUnnest()
    releaseSelect()
    await storeA.close()
    await storeB.close()
  })

  const now = Date.now()
  storeA.put(
    'vm-race-1',
    {
      plan_type: 'pro',
      used_5h_pct: 98,
      limited_until_ms: now + 300_000,
      temp_unschedulable_until_ms: now + 300_000,
      temp_unschedulable_reason: 'quota_5h_local',
    },
    { critical: true, now },
  )

  await unnestEntered
  assert.equal(
    localInvalidationsA,
    1,
    'local scheduler snapshot invalidates exactly once, synchronously, on Instance A',
  )
  assert.equal(broadcasts.length, 0, 'must NOT broadcast sched: to peers before PG UNNEST commits')
  assert.equal(storeB.stats().remote_refreshes, 0, 'peer must not query uncommitted PG snapshot')

  commitUnnest()
  await storeA.flush()
  assert.equal(broadcasts.length, 1, 'critical sched: broadcast fires immediately after PG UNNEST commits')
  for (let i = 0; i < 20 && !storeB.get('vm-race-1'); i += 1) {
    await new Promise((r) => setTimeout(r, 5))
  }
  assert.equal(storeB.get('vm-race-1')?.temp_unschedulable_reason, 'quota_5h_local')
  assert.equal(storeB.get('vm-race-1')?.used_5h_pct, 98)

  // Transient PG failure preserves pending critical broadcast for the retry flush
  failNextUnnest = true
  storeA.put(
    'vm-race-2',
    {
      plan_type: 'plus',
      refresh_error: 'refresh_rejected',
    },
    { critical: true, now: now + 10 },
  )
  await storeA.flush()
  assert.equal(broadcasts.length, 1, 'failed PG flush must not emit phantom critical broadcast')
  await storeA.flush()
  assert.equal(broadcasts.length, 2, 'retry PG flush emits the deferred critical broadcast once committed')

  // Mid-flight refreshFromRemote queues one follow-up query instead of dropping concurrent invalidation
  gateSelect = true
  const firstRefresh = storeB.refreshFromRemote()
  await selectEntered
  committedRows.set('vm-race-3', {
    vm_id: 'vm-race-3',
    chatgpt_account_id: null,
    email: null,
    plan_type: 'pro',
    chatgpt_plan_type: null,
    subscription_active_until: null,
    extra_json: '{}',
    credits_json: null,
    reset_credits_json: null,
    window_history_json: null,
    used_5h_pct: 77,
    used_7d_pct: null,
    reset_5h_at: null,
    reset_7d_at: null,
    limited_until_ms: null,
    temp_unschedulable_until_ms: null,
    temp_unschedulable_reason: null,
    refresh_error: null,
    refresh_error_at: null,
    usage_updated_at: new Date(now + 20).toISOString(),
    updated_at: new Date(now + 20).toISOString(),
  })
  const queuedRefresh = storeB.refreshFromRemote()
  releaseSelect()
  await Promise.all([firstRefresh, queuedRefresh])
  assert.equal(
    storeB.get('vm-race-3')?.used_5h_pct,
    77,
    'queued follow-up refresh must pick up row committed mid-SELECT',
  )
})

test('CodexRuntimeStore critical path with Redis: local revision bumps once, PG commit and broadcast never wait on Redis, delete() broadcasts, retarget keeps the pending broadcast, close() drains Redis', async (t) => {
  const { SchedulerCache } = await import('../../src/lib/cache/scheduler-cache.mjs')
  const pendingRedis = []
  const redisCalls = []
  const gatedRedis =
    (op) =>
    (...args) => {
      redisCalls.push([op, args[0]])
      return new Promise((resolve) => pendingRedis.push(resolve))
    }
  const client = {
    instanceId: 'inst-a',
    hasRedis: true,
    enabled: true,
    setRaw: gatedRedis('set'),
    delRaw: gatedRedis('del'),
    invalidate: async () => {},
    execPipeline: async () => [],
    onInvalidate: () => () => {},
    getRaw: async () => null,
  }
  const scheduler = new SchedulerCache(client, { enableOutbox: false })
  const bumps = []
  const realBump = scheduler.bumpRevision.bind(scheduler)
  scheduler.bumpRevision = (ev) => {
    bumps.push(ev?.payload?.vm_id ?? null)
    return realBump(ev)
  }
  let releasePg = null
  let pgEntered = null
  let pgEnteredP2 = null
  let pgGate = null
  const pgGateReset = () => {
    pgEnteredP2 = new Promise((r) => {
      pgEntered = r
    })
    pgGate = new Promise((r) => {
      releasePg = r
    })
  }
  pgGateReset()
  const pgEnteredP = pgEnteredP2
  let gatePg = true
  const pgStatements = []
  const store = new CodexRuntimeStore({
    pgPool: {
      async query(sql) {
        const text = String(sql)
        pgStatements.push(text.includes('UNNEST') ? 'upsert' : text.includes('DELETE') ? 'delete' : 'other')
        if (/UNNEST/i.test(text) && gatePg) {
          gatePg = false
          pgEntered()
          await pgGate
        }
        return { rowCount: 1, rows: [] }
      },
    },
    flushIntervalMs: 60_000,
    cacheRuntime: { client, scheduler },
  })

  t.after(async () => {
    // Open every gate first: a failed assertion must end as a red test, not a hung close().
    releasePg()
    for (const resolve of pendingRedis) resolve(true)
    await store.close()
  })

  const rev0 = scheduler.revision
  const now = Date.now()
  store.put('vm-redis-1', { plan_type: 'pro', limited_until_ms: now + 60_000 }, { critical: true, now })
  await pgEnteredP
  assert.equal(scheduler.revision, rev0 + 1, 'local invalidation bumps the scheduler revision exactly once')
  assert.deepEqual(bumps, [], 'no cross-instance broadcast before PG commits')
  assert.equal(redisCalls.filter(([op]) => op === 'set').length, 1, 'put() mirrored to Redis')
  assert.equal(pendingRedis.length, 1, 'Redis write is still pending (gated)')

  // retargetVmId(): a still-queued critical transition (behind the in-flight batch) follows the slot to its new id.
  store.put('vm-old', { plan_type: 'plus', refresh_error: 'refresh_rejected' }, { critical: true, now: now + 5 })
  store.retargetVmId('vm-old', 'vm-new')

  releasePg()
  await store.flush()
  assert.deepEqual(
    bumps,
    ['vm-redis-1', 'vm-new'],
    'broadcast fires after PG commit even though the Redis mirror is still pending, and the retargeted transition broadcasts under the new id',
  )
  assert.equal(
    scheduler.revision,
    rev0 + 4,
    '2 critical puts x 1 local bump + 2 committed broadcasts x 1 bump = 4 (a double-counting local invalidation would give 6)',
  )

  // delete(): the PG delete is not serialized behind the pending Redis delRaw, then broadcasts once.
  const delsBefore = redisCalls.filter(([op]) => op === 'del').length
  const removed = await store.delete('vm-redis-1')
  assert.equal(removed, true)
  assert.equal(redisCalls.filter(([op]) => op === 'del').length, delsBefore + 1, 'delete() issued the Redis delRaw')
  assert.deepEqual(bumps, ['vm-redis-1', 'vm-new', 'vm-redis-1'], 'delete() broadcasts after the PG row is removed')

  // delete() of a queued critical id (behind an in-flight batch) must drop its pending broadcast, so a later
  // non-critical write to the same id does not emit a stale critical broadcast.
  gatePg = true
  pgGateReset()
  store.put('vm-inflight', { plan_type: 'pro', limited_until_ms: now + 90_000 }, { critical: true, now: now + 6 })
  await pgEnteredP2
  store.put('vm-queued', { plan_type: 'plus', refresh_error: 'refresh_rejected' }, { critical: true, now: now + 7 })
  await store.delete('vm-queued')
  assert.equal(bumps.at(-1), 'vm-queued', 'delete() itself broadcast vm-queued once')
  const bumpsBeforeRelease = bumps.length
  releasePg()
  await store.flush()
  assert.deepEqual(
    bumps.slice(bumpsBeforeRelease),
    ['vm-inflight'],
    'only the in-flight critical id broadcasts on commit',
  )
  const bumpsAfterDelete = bumps.length
  store.put('vm-queued', { used_5h_pct: 5 }, { critical: false, now: now + 8 })
  await store.flush()
  assert.equal(bumps.length, bumpsAfterDelete, 'stale pending-critical id was cleared by delete(): no extra broadcast')

  // close(): drains the pending Redis mirrors instead of flush() blocking on them.
  let closed = false
  const closing = store.close().then(() => {
    closed = true
  })
  await new Promise((r) => setTimeout(r, 20))
  assert.equal(closed, false, 'close() waits for outstanding Redis writes')
  for (const resolve of pendingRedis) resolve(true)
  await closing
  assert.equal(closed, true)
  assert.equal(store._pendingRedisWrites.size, 0, 'settled Redis mirror writes are dropped from the pending set')
})

test('global cache_default bypasses cache_models and echoes requested custom model even when cache_model is set', () => {
  const customCfg = normalizeHealthProbeConfig({
    cache_default: { enabled: true, text: 'ok', pong_text: 'pong' },
    realtime_probe: false,
    cache_model: 'legacy-override-model',
    cache_models: ['only-claude-haiku'],
  })
  const customBody = {
    model: 'deepseek-chat',
    messages: [{ role: 'user', content: 'Reply with pong' }],
  }
  const decision = decideHealthIntercept({
    headers: unofficial,
    body: customBody,
    cfg: customCfg,
    protocol: 'openai.chat',
  })
  assert.equal(decision.action, 'cache')
  assert.equal(decision.snapshot.model, 'deepseek-chat')
  assert.equal(decision.snapshot.text, 'pong')
  const rendered = synthesizeProtocolResponse('openai.chat', customBody, decision.snapshot, customCfg)
  assert.equal(rendered.model, 'deepseek-chat')
  assert.equal(rendered.choices[0].message.content, 'pong')
})

test('handleProtocol and responses-ws short-circuit probes across all platforms and models when cache_default is on while preserving key authz', async () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'kin-hp-all-'))
  try {
    const routing = {
      claude_code_only: true,
      blocked_clients: ['curl'],
      codex: { enabled: false, transport: 'websocket', websocket: true },
      gemini: { enabled: false },
      failover: {},
      sticky: { enabled: false },
      health_probe: {
        realtime_probe: false,
        cache_models: ['only-one'],
        cache_model: 'legacy-override-model',
        cache_default: { enabled: true, text: 'ok', pong_text: 'pong' },
      },
    }
    const routingFile = path.join(root, 'routing.json')
    fs.writeFileSync(routingFile, JSON.stringify(routing))
    const monitor = createHealthProbeMonitor({ config: routing.health_probe })
    const sticky = { get: () => null, set: () => {} }
    const makeRes = () =>
      Object.assign(new EventEmitter(), {
        statusCode: 200,
        headersSent: false,
        body: null,
        chunks: [],
        writableEnded: false,
        setHeader() {},
        write(chunk) {
          this.chunks.push(String(chunk))
        },
        end(chunk) {
          if (chunk) this.chunks.push(String(chunk))
          this.writableEnded = true
        },
      })
    const cfg = {
      rewrite: { enabled: false },
      intercept: { rules: [] },
      distill: { enabled: false },
      limits: { max_body_bytes: 1024 * 1024, upstream_timeout_ms: 5000, stream_idle_timeout_ms: 5000 },
      paths: { data: root, project: root },
    }
    const handleProtocolHarness = createHandleProtocol({
      json(res, status, body) {
        res.setHeader?.('content-type', 'application/json')
        res.statusCode = status
        res.body = body
        res.headersSent = true
        res.end?.(JSON.stringify(body))
      },
      writeSSEHeaders(res) {
        res.setHeader?.('content-type', 'text/event-stream; charset=utf-8')
        res.headersSent = true
      },
      async readBody(req) {
        if (req.body !== undefined) return req.body
        let raw = ''
        for await (const chunk of req) raw += chunk
        return raw ? JSON.parse(raw) : {}
      },
      requireAuth: () => true,
      cfg,
      requestLog: {
        start: (req) => ({ request_id: req.id || 'req-1', mode: 'normal', t0: Date.now() }),
        finish() {},
      },
      stickyRouter: sticky,
      accountQuota: { ingestHeaders() {} },
      apiKeyStore: {},
      apiScheduler: { matchEndpoints: () => ({ ok: false }) },
      apiEndpointStore: {},
      settings: { get: (_k, fallback) => fallback },
      stats: { errors: 0, requests: 0, by_route: {}, passthrough: 0, rewrite: 0, convert: 0 },
      routingConfigPath: routingFile,
      routingConfig: routing,
      groupsRepo: { rateMultiplier: () => 1 },
      poolScheduler: null,
      getHealthMonitor: () => monitor,
      failoverRunner: {
        async run() {
          throw new Error('empty pool must never be reached by cached probe')
        },
      },
    })

    const invoke = async (protocol, urlPath, body, { apiKeyRecord, headers } = {}) => {
      const req = Object.assign(new EventEmitter(), {
        id: `id-${Math.random()}`,
        method: 'POST',
        url: urlPath,
        headers: headers || { 'user-agent': 'curl/8.5.0' },
        apiKeyKind: 'managed',
        apiKeyRecord: apiKeyRecord || { id: 'k-all', group_type: 'all' },
        body,
      })
      const res = makeRes()
      await handleProtocolHarness.handleProtocol(req, res, protocol, urlPath)
      return res
    }

    // 1. Custom unrecognized model on /v1/chat/completions succeeds and echoes model.
    const customChat = await invoke('openai.chat', '/v1/chat/completions', {
      model: 'deepseek-chat',
      messages: [{ role: 'user', content: 'Reply with pong' }],
    })
    assert.equal(customChat.statusCode, 200)
    assert.equal(customChat.body.model, 'deepseek-chat')
    assert.equal(customChat.body.choices[0].message.content, 'pong')

    // 2. /v1/messages third-party probe with blocked UA and max_tokens=1024 bypasses claude_code_only + blocked_clients.
    const antRes = await invoke('anthropic.messages', '/v1/messages', {
      model: 'claude-sonnet-4-6',
      max_tokens: 1024,
      messages: [{ role: 'user', content: 'pong' }],
    })
    assert.equal(antRes.statusCode, 200)
    assert.equal(antRes.body.model, 'claude-sonnet-4-6')
    assert.equal(antRes.body.content[0].text, 'ok')

    // 3. /v1/responses bypasses disabled codex switch.
    const respRes = await invoke('openai.responses', '/v1/responses', {
      model: 'gpt-5.4',
      input: 'pong',
    })
    assert.equal(respRes.statusCode, 200)
    assert.equal(respRes.body.model, 'gpt-5.4')

    // 4. Key allowed_models and group_type remain strictly enforced.
    const deniedModel = await invoke(
      'openai.chat',
      '/v1/chat/completions',
      { model: 'deepseek-chat', messages: [{ role: 'user', content: 'pong' }] },
      { apiKeyRecord: { id: 'k-models', group_type: 'all', allowed_models: ['claude-sonnet-4-6'] } },
    )
    assert.equal(deniedModel.statusCode, 400)
    assert.equal(deniedModel.body.error.code, 'api_key_model_not_allowed')

    const deniedGroup = await invoke(
      'openai.responses',
      '/v1/responses',
      { model: 'gpt-5.4', input: 'pong' },
      { apiKeyRecord: { id: 'k-ant', group_type: 'anthropic' } },
    )
    assert.equal(deniedGroup.statusCode, 403)
    assert.equal(deniedGroup.body.error.code, 'key_group_mismatch')

    // 5. Responses WebSocket skips preDispatch JEV gate and serves custom model probe via handleProtocol bridge.
    let preDispatchCalls = 0
    const wsHandler = createResponsesWsHandler({
      handleProtocol: handleProtocolHarness.handleProtocol,
      requireAuth: (req) => {
        req.apiKeyKind = 'managed'
        req.apiKeyRecord = { id: 'k-all', group_type: 'all' }
        return true
      },
      json(res, status, body) {
        res.statusCode = status
        res.end(JSON.stringify(body))
      },
      getRouting: () => routing,
      cfg,
      apiKeyStore: {},
      getHealthMonitor: () => monitor,
      preDispatch: async () => {
        preDispatchCalls += 1
        return { action: 'block', status: 429, error_code: 'rate_limited', message: 'should be bypassed' }
      },
    })
    const server = http.createServer()
    server.on('upgrade', (req, socket, head) => wsHandler.handleUpgrade(req, socket, head))
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
    try {
      const { port } = server.address()
      const frames = await new Promise((resolve, reject) => {
        const ws = new WebSocket(`ws://127.0.0.1:${port}/v1/responses`)
        const out = []
        ws.on('open', () => {
          ws.send(JSON.stringify({ type: 'response.create', model: 'deepseek-chat', input: 'Reply with pong' }))
        })
        ws.on('message', (data) => {
          const parsed = JSON.parse(String(data))
          out.push(parsed)
          if (parsed.type === 'response.completed' || parsed.type === 'error') {
            ws.close()
            resolve(out)
          }
        })
        ws.on('error', reject)
      })
      assert.equal(preDispatchCalls, 0)
      const completed = frames.find((f) => f.type === 'response.completed')
      assert.ok(completed, `expected response.completed frame, got ${JSON.stringify(frames)}`)
      assert.equal(completed.response.model, 'deepseek-chat')
      assert.equal(completed.response.output[0].content[0].text, 'pong')
    } finally {
      for (const client of wsHandler.wss.clients) {
        try {
          client.terminate()
        } catch {}
      }
      await new Promise((resolve) => wsHandler.wss.close(resolve))
      server.closeAllConnections?.()
      await new Promise((resolve) => server.close(resolve))
    }

    monitor.stop()
  } finally {
    fs.rmSync(root, { recursive: true, force: true })
  }
})
