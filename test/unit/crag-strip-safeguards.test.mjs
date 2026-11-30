import assert from 'node:assert/strict'
import test from 'node:test'
import { prepareCragPrintBody } from '../../src/lib/protocol/crag-print-prompt.mjs'
import {
  cragStripSafeguardsForced,
  sanitizeCragBodyWhitelist,
  sanitizeSafeguardsForCrag,
} from '../../src/lib/protocol/crag-whitelist.mjs'

const CAPS = [
  'generation_controls_v3',
  'linux_tui_native_queue',
  'prompt_append',
  'prompt_replace',
  'system_text_cache_v3',
  'request_safeguards',
]

const SAFEGUARDS = [
  { type: 'dangerous_tool_use', classifier_context: { v: 1, permission_mode: 'auto', platform: 'windows' } },
]

function body() {
  return {
    model: 'claude-opus-5-5',
    max_tokens: 64,
    stream: true,
    messages: [{ role: 'user', content: [{ type: 'text', text: 'hi' }] }],
    safeguards: structuredClone(SAFEGUARDS),
  }
}

function withEnv(value, fn) {
  const prev = process.env.VM2API_CRAG_STRIP_SAFEGUARDS
  if (value === undefined) delete process.env.VM2API_CRAG_STRIP_SAFEGUARDS
  else process.env.VM2API_CRAG_STRIP_SAFEGUARDS = value
  try {
    return fn()
  } finally {
    if (prev === undefined) delete process.env.VM2API_CRAG_STRIP_SAFEGUARDS
    else process.env.VM2API_CRAG_STRIP_SAFEGUARDS = prev
  }
}

test('cragStripSafeguardsForced only turns on for explicit truthy values', () => {
  for (const v of ['1', 'true', 'ON', ' yes '])
    assert.equal(cragStripSafeguardsForced({ VM2API_CRAG_STRIP_SAFEGUARDS: v }), true, v)
  for (const v of [undefined, '', '0', 'false', 'off']) {
    assert.equal(cragStripSafeguardsForced({ VM2API_CRAG_STRIP_SAFEGUARDS: v }), false, String(v))
  }
})

test('safeguards still reach a request_safeguards kernel when the switch is off', () => {
  withEnv(undefined, () => {
    assert.deepEqual(sanitizeSafeguardsForCrag(SAFEGUARDS, CAPS), { value: SAFEGUARDS, stripped: false })
    assert.deepEqual(prepareCragPrintBody(body(), { capabilities: CAPS }).safeguards, SAFEGUARDS)
    assert.deepEqual(
      prepareCragPrintBody(body(), { capabilities: CAPS, strictPassthrough: true }).safeguards,
      SAFEGUARDS,
    )
  })
})

test('VM2API_CRAG_STRIP_SAFEGUARDS=1 drops safeguards on every CRAG path', () => {
  withEnv('1', () => {
    assert.deepEqual(sanitizeSafeguardsForCrag(SAFEGUARDS, CAPS), { value: undefined, stripped: true })
    assert.equal('safeguards' in prepareCragPrintBody(body(), { capabilities: CAPS }), false)
    assert.equal('safeguards' in prepareCragPrintBody(body(), { capabilities: CAPS, strictPassthrough: true }), false)
    const wl = sanitizeCragBodyWhitelist(body(), { capabilities: CAPS })
    const out = wl?.body ?? wl
    assert.equal('safeguards' in out, false)
  })
})
