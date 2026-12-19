import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import test from 'node:test'
import { handleCodexProtocol } from '../../src/lib/protocol/handle-codex.mjs'
import { SchedulerRuntime } from '../../src/lib/scheduler/scheduler-runtime.mjs'

test('Codex switches only on an uncommitted audio capability rejection and replays the audio intact', async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codex-audio-'))
  t.after(() => fs.rmSync(root, { recursive: true, force: true }))
  const nodes = ['vm-gpt-a', 'vm-gpt-b']
  for (const id of nodes) {
    fs.mkdirSync(path.join(root, 'vms', id), { recursive: true })
    fs.writeFileSync(
      path.join(root, 'vms', `${id}.json`),
      JSON.stringify({
        id,
        platform: 'openai',
        family: 'codex',
        status: 'running',
        has_token: true,
        schedulable: true,
      }),
    )
  }
  const audio = { type: 'input_audio', audio_url: 'data:audio/wav;base64,UklGRg==' }
  const input = [{ type: 'message', role: 'user', content: [audio] }]
  const error = {
    type: 'invalid_request_error',
    code: 'invalid_value',
    param: 'input',
    message: 'Audio input is not supported by this model.',
  }
  const wrapped = { code: 'upstream_status', message: `upstream status 400: ${JSON.stringify({ error })}` }
  for (const [payload, rejection, committed, expected, pin, previous] of [
    [input, error, false, 200],
    [input, wrapped, false, 200],
    [input, error, true, 400],
    [input, { ...error, details: { retryable: false } }, false, 400],
    ['text', error, false, 400],
    [input, { ...error, message: 'Audio input format is not supported by this model.' }, false, 400],
    [input, { ...error, message: 'Stereo audio input is not supported by this model.' }, false, 400],
    [input, error, false, 400, 'x-kin-pin-vm'],
    [input, error, false, 400, 'x-kin-vm'],
    [input, error, false, 400, null, 'resp_uncached'],
    [input, error, false, 400, null, 'resp_moved'],
  ]) {
    const hops = []
    const switches = []
    const lease = (id) => ({ lease_id: id, selected_node: { node_type: 'codex_vm', node_id: id } })
    const schedulerRuntime = new SchedulerRuntime({
      routingConfig: { pool: { keep_pin_on_model_gate: true } },
      client: {
        acquire(params) {
          assert.equal(Boolean(params.input_audio), payload === input)
          assert.equal(params.pin_node_key, pin ? `codex_vm:${nodes[0]}` : null)
          if (previous) {
            assert.equal(params.is_tool_continuation, true)
            assert.equal(params.session_id, 'audio-home')
            if (previous === 'resp_moved') return { ...lease(nodes[1]), prior_node_key: `codex_vm:${nodes[0]}` }
            throw Object.assign(new Error('audio backoff'), {
              explain: { order: [], excluded: [{ detail: 'codex_audio_unsupported' }] },
            })
          }
          return lease(nodes[0])
        },
        switchLease(body) {
          switches.push(body)
          return lease(nodes[1])
        },
        commit() {},
        release() {},
      },
    })
    const result = await handleCodexProtocol({
      req: {
        headers: { 'session-id': 'audio-home', ...(pin ? { [pin]: nodes[0] } : {}) },
        apiKeyKind: pin ? 'master' : 'user',
      },
      res: { headersSent: false },
      protocol: 'openai.responses',
      ctx: {
        path: '/v1/responses',
        body: { model: 'gpt-6.3-astra', input: payload, stream: false, previous_response_id: previous },
      },
      inbound: { stream: false },
      logBag: {},
      stats: { errors: 0, requests: 0, by_route: {} },
      json: (_res, status, body) => ({ status, body }),
      projectRoot: root,
      schedulerRuntime,
      routing: {},
      ops: {
        writeCodexKernelConfig() {},
        ensureCodexKernel: async () => ({ ok: true }),
        streamCodexKernel: async ({ exec, body, onEvent }) => {
          hops.push(exec.vm.id)
          if (payload === input) assert.deepEqual(body.input[0].content[0], audio)
          if (hops.length === 1)
            return { ok: false, status: 400, upstreamSent: '1', committed, body: { error: rejection } }
          await onEvent('data: {"type":"response.completed"}')
          return { ok: true, status: 200, terminalState: 'verified' }
        },
      },
    })
    assert.equal(result.status, expected)
    assert.deepEqual(hops, previous ? [] : expected === 200 ? nodes : [nodes[0]])
    if (expected === 200) {
      assert.equal(switches[0].next_attempt.keep_pin_on_model_gate, true)
      assert.deepEqual(switches[0].next_attempt.model_gated_node_keys, [`codex_vm:${nodes[0]}`])
    }
    assert.deepEqual(
      switches.map((s) => s.failure.error_signature),
      expected === 200 ? ['codex_audio_unsupported'] : [],
    )
  }
})
