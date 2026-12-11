import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  DEFAULT_CODEX_USER_AGENT,
  codexIdentityFromUserAgent,
  codexUserAgentOverride,
  computedUpstreamTransport,
  inferenceWebsocketEnabled,
  isCodexProtocolAllowed,
  isCodexVm,
  listCodexVms,
  normalizeCodexRouting,
  validateInferenceWebsocketPatch,
} from '../../src/lib/protocol/codex-route.mjs'

test('default routing allows responses and chat, rejects anthropic', () => {
  const routing = { codex: normalizeCodexRouting() }
  assert.equal(isCodexProtocolAllowed('openai.responses', routing).ok, true)
  assert.equal(isCodexProtocolAllowed('openai.chat', routing).mode, 'convert')
  assert.equal(isCodexProtocolAllowed('anthropic.messages', routing).ok, false)
  assert.equal(isCodexProtocolAllowed('anthropic.messages', routing).code, 'protocol_not_allowed')
})

test('disabled hop rejects every protocol', () => {
  const routing = { codex: normalizeCodexRouting({ enabled: false }) }
  assert.equal(isCodexProtocolAllowed('openai.responses', routing).code, 'codex_disabled')
})

test('retired rotate plugin is not revived from saved routing', () => {
  const routing = normalizeCodexRouting({
    plugin: { rotate: { enabled: true, inject_state: true, auto_collect: true } },
  })
  assert.equal(routing.plugin, undefined)
})

test('codex vm filter ignores Claude slots', () => {
  const vms = [
    { id: 'vm-claude', inference_engine: 'rust' },
    { id: 'vm-codex', platform: 'openai', family: 'codex' },
    { id: 'vm-codex-legacy', codex_kernel: true },
    { id: 'vm-codex-engine', inference_engine: 'codex' },
  ]
  assert.equal(isCodexVm(vms[0]), false)
  assert.deepEqual(
    listCodexVms(vms).map((v) => v.id),
    ['vm-codex', 'vm-codex-legacy', 'vm-codex-engine'],
  )
})

test('either websocket gate forces HTTP and disables inbound WS', () => {
  assert.equal(inferenceWebsocketEnabled({}), true)
  assert.equal(computedUpstreamTransport({}), 'prefer_websocket')
  assert.equal(inferenceWebsocketEnabled({ websocket: { enabled: false } }), false)
  assert.equal(computedUpstreamTransport({ websocket: { enabled: false } }), 'http')
  assert.equal(
    inferenceWebsocketEnabled({ websocket: { enabled: true }, codex: { websocket: { enabled: false } } }),
    false,
  )
  assert.equal(
    computedUpstreamTransport({
      websocket: { enabled: true },
      codex: { websocket: { enabled: true }, upstream_transport: 'prefer_websocket' },
    }),
    'prefer_websocket',
  )
  assert.equal(
    computedUpstreamTransport({
      websocket: { enabled: true },
      codex: { websocket: { enabled: true }, upstream_transport: 'http' },
    }),
    'http',
  )
})

test('PUT websocket patch rejects non-booleans and illegal transport', () => {
  assert.throws(
    () => validateInferenceWebsocketPatch({ websocket: { enabled: 'yes' } }),
    (err) => {
      assert.equal(err.code, 'invalid_websocket')
      return true
    },
  )
  assert.throws(
    () => validateInferenceWebsocketPatch({ codex: { websocket: true } }),
    (err) => {
      assert.equal(err.code, 'invalid_codex_websocket')
      return true
    },
  )
  assert.throws(
    () => validateInferenceWebsocketPatch({ codex: { upstream_transport: 'ws' } }),
    (err) => {
      assert.equal(err.code, 'invalid_upstream_transport')
      return true
    },
  )
  assert.throws(
    () => validateInferenceWebsocketPatch({ codex: { user_agent: '  ' } }),
    (err) => {
      assert.equal(err.code, 'invalid_user_agent')
      return true
    },
  )
  assert.throws(
    () => validateInferenceWebsocketPatch({ codex: { client_features: { enabled: 1 } } }),
    (err) => {
      assert.equal(err.code, 'invalid_client_features')
      return true
    },
  )
  assert.throws(
    () => validateInferenceWebsocketPatch({ codex: { analytics: { enabled: 'no' } } }),
    (err) => {
      assert.equal(err.code, 'invalid_codex_analytics')
      return true
    },
  )
  validateInferenceWebsocketPatch({
    websocket: { enabled: false },
    codex: {
      websocket: { enabled: true },
      upstream_transport: 'http',
      user_agent: 'codex_cli_rs/0.160.0 (linux x86_64)',
      client_features: { enabled: false },
      analytics: { enabled: false },
    },
  })
  validateInferenceWebsocketPatch({ codex: { user_agent: 'auto' } })
  assert.throws(
    () => validateInferenceWebsocketPatch({ codex: { user_agent: 'bad\nua' } }),
    (err) => {
      assert.equal(err.code, 'invalid_user_agent')
      return true
    },
  )
  assert.throws(
    () => validateInferenceWebsocketPatch({ codex: { user_agent: 'a'.repeat(513) } }),
    (err) => {
      assert.equal(err.code, 'invalid_user_agent')
      return true
    },
  )
})

test('codex.user_agent prefers manual override and falls back to built-in auto', () => {
  assert.equal(DEFAULT_CODEX_USER_AGENT, 'auto')
  assert.equal(normalizeCodexRouting().user_agent, 'auto')
  assert.equal(normalizeCodexRouting({ user_agent: '   ' }).user_agent, 'auto')
  assert.equal(normalizeCodexRouting({ user_agent: 'AUTO' }).user_agent, 'auto')
  assert.equal(
    normalizeCodexRouting({ user_agent: 'codex_cli_rs/0.170.0 (linux x86_64)' }).user_agent,
    'codex_cli_rs/0.170.0 (linux x86_64)',
  )
  assert.equal(normalizeCodexRouting({ user_agent: '  custom-cli/0.1.0  ' }).user_agent, 'custom-cli/0.1.0')
})

test('codexUserAgentOverride returns the panel value, and null for auto / unset / junk routing', () => {
  assert.equal(codexUserAgentOverride({ codex: { user_agent: '  custom-cli/0.1.0 (x)  ' } }), 'custom-cli/0.1.0 (x)')
  for (const routing of [undefined, null, [], {}, { codex: {} }, { codex: { user_agent: 'auto' } }]) {
    assert.equal(codexUserAgentOverride(routing), null, JSON.stringify(routing))
  }
  assert.equal(codexUserAgentOverride({ codex: { user_agent: ' AUTO ' } }), null)
  assert.equal(codexUserAgentOverride({ codex: { user_agent: '   ' } }), null)
  assert.equal(codexUserAgentOverride({ codex: { user_agent: 42 } }), null)
})

test('codexIdentityFromUserAgent follows the kernel rule: first product token, both parts HTTP tokens', () => {
  assert.deepEqual(codexIdentityFromUserAgent('custom-cli/0.1.0 (linux x86_64)'), {
    originator: 'custom-cli',
    version: '0.1.0',
  })
  assert.deepEqual(codexIdentityFromUserAgent('  codex_exec/0.163.0'), { originator: 'codex_exec', version: '0.163.0' })
  for (const ua of ['', 'nope', '/1', 'a/', 'bad name/1', 'ok/1;2', 'a b/1', 'ok/1/2x']) {
    assert.equal(codexIdentityFromUserAgent(ua), null, JSON.stringify(ua))
  }
})
