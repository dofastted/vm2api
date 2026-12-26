#!/usr/bin/env node
/**
 * Multi-scheme Anthropic thinking-signature probe & pool harvester.
 *
 * Tests how an Anthropic-compatible upstream handles thinking signatures across:
 *   - Signature schema harvesting & classification (v0_legacy / v1_env_k<ver> / v2_cais / omitted thinking)
 *   - Resumed conversations (恢复对话): broken/foreign/1-bit-flipped/empty/missing signatures,
 *     redacted_thinking + thinking mix, mismatched/empty thinking plaintext, cross-model resume
 *   - Continuous conversations (连续对话): rolling multi-turn text prompt cache (sticky vs re-random vs V2 vs strip),
 *     2-step interleaved tool loops, prompt cache hit/miss & token overhead, SSE streaming + Claude Code headers
 *
 * Usage:
 *   ANTHROPIC_BASE_URL=https://example.com ANTHROPIC_API_KEY=sk-... \
 *     node tools/test/probe-anthropic-thinking-signatures.mjs [--suite all] [--harvest-out pool.json] [--json]
 */

import fs from 'node:fs'
import path from 'node:path'

const VALID_SUITES = new Set(['all', 'harvest', 'resume', 'continuous', 'cross-model'])
const VALID_HARVEST_SCHEMAS = new Set(['compact-v1', 'compact-v2', 'all'])
const VALID_THINKING_MODES = new Set(['auto', 'enabled', 'adaptive'])

const DEFAULT_CANDIDATE_MODELS = [
  { id: 'claude-sonnet-4-6', thinking: { type: 'enabled', budget_tokens: 1024 } },
  { id: 'claude-opus-4-6', thinking: { type: 'enabled', budget_tokens: 1024 } },
  { id: 'claude-opus-4-7', thinking: { type: 'adaptive' } },
  { id: 'claude-haiku-4-5-20251001', thinking: { type: 'enabled', budget_tokens: 1024 } },
  { id: 'claude-opus-4-5-20251101', thinking: { type: 'enabled', budget_tokens: 1024 } },
  { id: 'claude-opus-4-8', thinking: { type: 'adaptive' } },
  { id: 'claude-sonnet-5', thinking: { type: 'adaptive' } },
  { id: 'claude-opus-5', thinking: { type: 'adaptive' } },
  { id: 'claude-fable-5', thinking: { type: 'adaptive' } },
]

const CALC_TOOLS = [
  {
    name: 'lookup_metric',
    description: 'Lookup a numeric metric by key and return its integer value.',
    input_schema: {
      type: 'object',
      properties: { key: { type: 'string' } },
      required: ['key'],
    },
  },
]

function thinkingParamForModel(model, overrideMode = 'auto') {
  if (overrideMode === 'adaptive') return { type: 'adaptive' }
  if (overrideMode === 'enabled') return { type: 'enabled', budget_tokens: 1024 }
  const lower = String(model || '').toLowerCase()
  if (
    lower.includes('opus-4-7') ||
    lower.includes('opus-4-8') ||
    lower.includes('-5') ||
    lower.includes('fable') ||
    lower.includes('mythos')
  ) {
    return { type: 'adaptive' }
  }
  return { type: 'enabled', budget_tokens: 1024 }
}

function parseArgs(argv) {
  const opts = {
    baseUrl: process.env.ANTHROPIC_BASE_URL || '',
    apiKey: process.env.ANTHROPIC_API_KEY || '',
    suite: 'all',
    primaryModel: 'claude-sonnet-4-6',
    thinkingMode: 'auto',
    harvestOut: null,
    harvestSchema: 'compact-v1',
    json: false,
    timeoutMs: 45_000,
    help: false,
    errors: [],
  }
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i]
    if (arg === '-h' || arg === '--help') {
      opts.help = true
    } else if (arg === '--base-url' && argv[i + 1]) {
      opts.baseUrl = argv[++i]
    } else if (arg === '--api-key' && argv[i + 1]) {
      opts.apiKey = argv[++i]
    } else if (arg === '--suite' && argv[i + 1]) {
      opts.suite = argv[++i]
    } else if (arg === '--model' && argv[i + 1]) {
      opts.primaryModel = argv[++i]
    } else if (arg === '--thinking' && argv[i + 1]) {
      opts.thinkingMode = argv[++i]
    } else if (arg === '--harvest-out' && argv[i + 1]) {
      opts.harvestOut = argv[++i]
    } else if (arg === '--harvest-schema' && argv[i + 1]) {
      opts.harvestSchema = argv[++i]
    } else if (arg === '--timeout-ms' && argv[i + 1]) {
      opts.timeoutMs = Math.max(5_000, Number(argv[++i]) || 45_000)
    } else if (arg === '--json') {
      opts.json = true
    } else {
      opts.errors.push(`Unknown or incomplete argument: ${arg}`)
    }
  }
  if (!VALID_SUITES.has(opts.suite)) {
    opts.errors.push(`Invalid --suite "${opts.suite}" (expected one of: ${[...VALID_SUITES].join(', ')})`)
  }
  if (!VALID_HARVEST_SCHEMAS.has(opts.harvestSchema)) {
    opts.errors.push(
      `Invalid --harvest-schema "${opts.harvestSchema}" (expected one of: ${[...VALID_HARVEST_SCHEMAS].join(', ')})`,
    )
  }
  if (!VALID_THINKING_MODES.has(opts.thinkingMode)) {
    opts.errors.push(
      `Invalid --thinking "${opts.thinkingMode}" (expected one of: ${[...VALID_THINKING_MODES].join(', ')})`,
    )
  }
  return opts
}

function classifySignatureSchema(sig) {
  if (typeof sig !== 'string' || !sig) return 'empty'
  try {
    const buf = Buffer.from(sig, 'base64')
    if (buf.length < 8) return 'short'
    const marker = Buffer.from([0x18, 0x02, 0x2a, 0x40])
    const idx = buf.indexOf(marker)
    const keyVer = idx >= 2 && idx <= 20 && buf[idx - 2] === 0x08 ? buf[idx - 1] : null
    // V2 (Opus 5 / Fable 5): outer field 1 varint = 2 (`08 02 12 ...`), base64 prefix `CAIS`
    if (buf[0] === 0x08 && buf[1] === 0x02 && buf[2] === 0x12) {
      return keyVer !== null ? `v2_cais_k${keyVer}` : 'v2_cais'
    }
    // V1 envelope: outer field 2 (`0x12`), nested `0x0a ... 0x08 <key_ver> 0x18 0x02 0x2a 0x40`
    // Note: <key_ver> (e.g. 14/15/16) rotates across backends rather than being fixed per model.
    if (buf[0] === 0x12 && keyVer !== null) {
      return `v1_env_k${keyVer}`
    }
    // V0 legacy envelope: outer field 2 (`0x12`), without the `18 02 2a 40` header
    if (buf[0] === 0x12) {
      return 'v0_legacy'
    }
    return 'unknown_b64'
  } catch {
    return 'non_b64'
  }
}

function isV2Schema(schema) {
  return typeof schema === 'string' && schema.startsWith('v2_cais')
}

function flipMiddleChar(sig) {
  const mid = Math.floor(sig.length / 2)
  const replacement = sig[mid] === 'A' ? 'B' : 'A'
  return `${sig.slice(0, mid)}${replacement}${sig.slice(mid + 1)}`
}

function extractThinking(json) {
  return (json?.content || []).find((b) => b.type === 'thinking') || null
}

function extractToolUse(json) {
  return (json?.content || []).find((b) => b.type === 'tool_use') || null
}

function makeClient(baseUrl, apiKey, timeoutMs) {
  const normalizedBase = baseUrl.replace(/\/+$/, '')
  const endpoint = normalizedBase.endsWith('/v1/messages')
    ? normalizedBase
    : normalizedBase.endsWith('/v1')
      ? `${normalizedBase}/messages`
      : `${normalizedBase}/v1/messages`

  async function call(body, extraHeaders = {}) {
    const t0 = Date.now()
    const controller = new AbortController()
    const timer = setTimeout(() => controller.abort(), timeoutMs)
    try {
      const res = await fetch(endpoint, {
        method: 'POST',
        signal: controller.signal,
        headers: {
          'content-type': 'application/json',
          'x-api-key': apiKey,
          'anthropic-version': '2023-06-01',
          ...extraHeaders,
        },
        body: JSON.stringify(body),
      })
      const raw = await res.text()
      let json = null
      try {
        json = JSON.parse(raw)
      } catch {}
      const err = json?.error
        ? `${json.error.type || 'error'}: ${json.error.message || ''}`
        : res.status !== 200
          ? raw.slice(0, 240)
          : null
      return { status: res.status, ms: Date.now() - t0, json, raw, err }
    } finally {
      clearTimeout(timer)
    }
  }

  async function callSSE(body, extraHeaders = {}) {
    const t0 = Date.now()
    const controller = new AbortController()
    const timer = setTimeout(() => controller.abort(), timeoutMs)
    try {
      const res = await fetch(endpoint, {
        method: 'POST',
        signal: controller.signal,
        headers: {
          'content-type': 'application/json',
          'x-api-key': apiKey,
          'anthropic-version': '2023-06-01',
          ...extraHeaders,
        },
        body: JSON.stringify({ ...body, stream: true }),
      })
      const raw = await res.text()
      if (res.status !== 200) {
        return {
          status: res.status,
          ms: Date.now() - t0,
          hasThink: false,
          thinkLen: 0,
          sigLen: 0,
          signature: '',
          text: '',
          usage: null,
          err: raw.slice(0, 240),
        }
      }
      let thinking = ''
      let signature = ''
      let hasRedacted = false
      let text = ''
      let usage = null
      let sseErr = null
      for (const line of raw.split(/\r?\n/)) {
        if (!line.startsWith('data:')) continue
        const data = line.slice(5).trim()
        if (!data || data === '[DONE]') continue
        try {
          const ev = JSON.parse(data)
          if (ev.type === 'message_start' && ev.message?.usage) {
            usage = { ...ev.message.usage }
          } else if (ev.type === 'message_delta' && ev.usage) {
            usage = { ...(usage || {}), ...ev.usage }
          } else if (ev.type === 'content_block_start') {
            const cb = ev.content_block
            if (cb?.type === 'thinking') {
              if (cb.thinking) thinking += cb.thinking
              if (cb.signature) signature += cb.signature
            } else if (cb?.type === 'redacted_thinking' && cb.data) {
              hasRedacted = true
            }
          } else if (ev.type === 'content_block_delta') {
            if (ev.delta?.type === 'thinking_delta') {
              thinking += ev.delta.thinking || ''
            } else if (ev.delta?.type === 'signature_delta') {
              signature += ev.delta.signature || ''
            } else if (ev.delta?.type === 'text_delta') {
              text += ev.delta.text || ''
            }
          } else if (ev.type === 'error') {
            sseErr = `${ev.error?.type || 'error'}: ${ev.error?.message || ''}`
          }
        } catch {}
      }
      return {
        status: 200,
        ms: Date.now() - t0,
        hasThink: signature.length > 0 || thinking.length > 0 || hasRedacted,
        thinkLen: thinking.length,
        sigLen: signature.length,
        signature,
        text: text.trim(),
        usage,
        err: sseErr,
      }
    } finally {
      clearTimeout(timer)
    }
  }

  return { endpoint, call, callSSE }
}

function summarizeResult(scenario, scheme, res, expectThinking = true, expectBroken = false) {
  const th = res.json ? extractThinking(res.json) : null
  const hasThink = typeof res.hasThink === 'boolean' ? res.hasThink : Boolean(th)
  const usage = res.usage || res.json?.usage || {}
  const thinkingTokens = usage?.output_tokens_details?.thinking_tokens ?? null
  let outcome = 'ok'
  if (res.status !== 200 || res.err) {
    outcome = `error_${res.status}`
  } else if (expectThinking && !hasThink) {
    outcome = 'silent_downgrade_no_thinking'
  }
  return {
    scenario,
    scheme,
    status: res.status,
    outcome,
    hasThink,
    inTok: usage.input_tokens ?? null,
    cacheRead: usage.cache_read_input_tokens ?? null,
    cacheCreate: usage.cache_creation_input_tokens ?? null,
    thinkTok: thinkingTokens,
    ms: res.ms,
    err: res.err || null,
    _expectBroken: expectBroken,
  }
}

async function harvestSignatures(client, primaryModel, thinkingMode) {
  const harvested = []
  const primaryThinking = thinkingParamForModel(primaryModel, thinkingMode)
  const compactPrompts = [
    { label: 'compact_primary_a', model: primaryModel, thinking: primaryThinking, prompt: 'Reply with only: OK' },
    { label: 'compact_primary_b', model: primaryModel, thinking: primaryThinking, prompt: 'Reply with only: YES' },
    { label: 'compact_primary_c', model: primaryModel, thinking: primaryThinking, prompt: 'Reply with only: ACK' },
    { label: 'compact_v2_a', model: 'claude-opus-5', thinking: { type: 'adaptive' }, prompt: 'Reply with only: OK' },
    { label: 'compact_v2_b', model: 'claude-opus-5', thinking: { type: 'adaptive' }, prompt: 'Reply with only: YES' },
  ]
  for (const spec of compactPrompts) {
    const r = await client.call({
      model: spec.model,
      max_tokens: 2048,
      thinking: spec.thinking,
      messages: [{ role: 'user', content: spec.prompt }],
    })
    const th = extractThinking(r.json)
    if (r.status === 200 && th?.signature) {
      harvested.push({
        label: spec.label,
        model: spec.model,
        schema: classifySignatureSchema(th.signature),
        thinkingLen: (th.thinking || '').length,
        sigLen: th.signature.length,
        thinking: th.thinking || '',
        signature: th.signature,
      })
    }
  }

  for (const m of DEFAULT_CANDIDATE_MODELS) {
    const r = await client.call({
      model: m.id,
      max_tokens: 2048,
      thinking: m.thinking,
      messages: [
        {
          role: 'user',
          content: 'Solve step by step: find smallest positive integer x with x%7=3 and x%11=5.',
        },
      ],
    })
    const th = extractThinking(r.json)
    if (r.status === 200 && th?.signature) {
      harvested.push({
        label: `model_${m.id}`,
        model: m.id,
        schema: classifySignatureSchema(th.signature),
        thinkingLen: (th.thinking || '').length,
        sigLen: th.signature.length,
        thinking: th.thinking || '',
        signature: th.signature,
      })
    }
  }

  // Also harvest one deliberately long signature to measure token-bloat impact.
  const rLong = await client.call({
    model: primaryModel,
    max_tokens: 2048,
    thinking: primaryThinking,
    messages: [
      {
        role: 'user',
        content:
          'Prove step by step why there are infinitely many primes of the form 4k+3, checking edge cases thoroughly.',
      },
    ],
  })
  const thLong = extractThinking(rLong.json)
  if (rLong.status === 200 && thLong?.signature) {
    harvested.push({
      label: 'verbose_long_v1',
      model: primaryModel,
      schema: classifySignatureSchema(thLong.signature),
      thinkingLen: (thLong.thinking || '').length,
      sigLen: thLong.signature.length,
      thinking: thLong.thinking || '',
      signature: thLong.signature,
    })
  }

  return harvested
}

async function runResumeSuite(client, primaryModel, thinkingMode, pool) {
  const rows = []
  const thinkingParam = thinkingParamForModel(primaryModel, thinkingMode)
  const s1 = pool.compact[0]
  const s2 = pool.compact[1] || s1
  const v2 = pool.v2[0] || s1
  const longSig = pool.long || s1

  const baseHistory = (sig1, sig2, t1Text = 'Noted project Nova on port 8443.', t2Text = 'Noted Postgres 18.') => [
    { role: 'user', content: 'Project is Nova, port 8443.' },
    {
      role: 'assistant',
      content: [
        ...(sig1 === null
          ? []
          : [{ type: 'thinking', thinking: t1Text, ...(sig1 === undefined ? {} : { signature: sig1 }) }]),
        { type: 'text', text: 'Recorded Nova on port 8443.' },
      ],
    },
    { role: 'user', content: 'Database is Postgres 18.' },
    {
      role: 'assistant',
      content: [
        ...(sig2 === null
          ? []
          : [{ type: 'thinking', thinking: t2Text, ...(sig2 === undefined ? {} : { signature: sig2 }) }]),
        { type: 'text', text: 'Recorded Postgres 18.' },
      ],
    },
    { role: 'user', content: 'Compute port + 100 step by step and summarize Nova + DB.' },
  ]

  const redactedHistory = [
    { role: 'user', content: 'Project is Nova, port 8443.' },
    {
      role: 'assistant',
      content: [
        { type: 'redacted_thinking', data: 'Zm9yZWlnbl9yZWRhY3RlZF9ibG9i' },
        { type: 'thinking', thinking: '', signature: s1.signature },
        { type: 'text', text: 'Recorded Nova on port 8443.' },
      ],
    },
    { role: 'user', content: 'Compute port + 100 step by step.' },
  ]

  const cases = [
    [
      'resume_text_foreign_broken',
      'scheme1_preserve_raw',
      baseHistory('foreign_broken_sig_1', 'foreign_broken_sig_2'),
      true,
    ],
    ['resume_text_1bit_flipped', 'scheme1_preserve_raw', baseHistory(flipMiddleChar(s1.signature), s2.signature), true],
    ['resume_text_empty_sig', 'scheme1_preserve_raw', baseHistory('', s2.signature), true],
    ['resume_text_missing_sig', 'scheme1_preserve_raw', baseHistory(undefined, s2.signature), true],
    ['resume_text_pool_compact_v1', 'scheme2_pool_compact_v1', baseHistory(s1.signature, s2.signature), false],
    [
      'resume_text_v1_mismatched_text',
      'scheme2_pool_compact_v1',
      baseHistory(s1.signature, s2.signature, 'TAMPERED_UNRELATED_THOUGHT_TEXT', 'OTHER_TEXT'),
      false,
    ],
    ['resume_text_v1_empty_text', 'scheme2_pool_compact_v1', baseHistory(s1.signature, s2.signature, '', ''), false],
    ['resume_text_redacted_plus_pool_v1', 'scheme2_pool_compact_v1', redactedHistory, false],
    ['resume_text_pool_v2_compact', 'scheme3_pool_v2_cais', baseHistory(v2.signature, v2.signature, '', ''), false],
    ['resume_text_pool_long_v1', 'scheme4_pool_long_v1', baseHistory(longSig.signature, longSig.signature), false],
    ['resume_text_strip_history', 'scheme6_strip_keep_thinking', baseHistory(null, null), false],
  ]

  for (const [scenario, scheme, messages, expectBroken] of cases) {
    const r = await client.call({ model: primaryModel, max_tokens: 2048, thinking: thinkingParam, messages })
    rows.push(summarizeResult(scenario, scheme, r, true, expectBroken))
  }
  return rows
}

async function runContinuousAndToolCacheSuite(client, primaryModel, thinkingMode, pool) {
  const rows = []
  const thinkingParam = thinkingParamForModel(primaryModel, thinkingMode)
  const s1 = pool.compact[0]
  const s2 = pool.compact[1] || s1
  const s3 = pool.compact[2] || s1
  const v2a = pool.v2[0] || s1
  const v2b = pool.v2[1] || v2a
  const longSig = pool.long || s1

  const stamp = Math.floor(Date.now() / 1000)

  // Part A: Rolling multi-turn text prompt cache (cache_control placed AFTER replaced historical
  // thinking block) comparing sticky vs re-randomized V1 vs V2 vs stripped history.
  const bigTurn1Reply = Array.from(
    { length: 140 },
    (_, i) => `Section ${i + 1} (${stamp}): Verified invariant for service alpha-${i} and storage shard beta-${i}.`,
  ).join('\n')
  const bigTurn2User = Array.from(
    { length: 60 },
    (_, i) => `Note ${i + 1} (${stamp}): Confirm module gamma-${i} integrates cleanly.`,
  ).join('\n')
  const makeRollingTextReq = (tag, sig1, sig2, extraUser) => ({
    model: primaryModel,
    max_tokens: 2048,
    thinking: thinkingParam,
    messages: [
      { role: 'user', content: `Summarize architecture snapshot ${stamp}-${tag}.` },
      {
        role: 'assistant',
        content: [
          ...(sig1 ? [{ type: 'thinking', thinking: '', signature: sig1 }] : []),
          { type: 'text', text: bigTurn1Reply },
        ],
      },
      {
        role: 'user',
        content: [{ type: 'text', text: bigTurn2User, cache_control: { type: 'ephemeral' } }],
      },
      ...(sig2 !== undefined
        ? [
            {
              role: 'assistant',
              content: [
                ...(sig2 ? [{ type: 'thinking', thinking: '', signature: sig2 }] : []),
                { type: 'text', text: 'Acknowledged all notes.' },
              ],
            },
            { role: 'user', content: extraUser },
          ]
        : []),
    ],
  })

  const rollingCases = [
    ['text_cache_prime_v1', 'scheme2_pool_compact_v1', makeRollingTextReq('v1', s1.signature, undefined)],
    [
      'text_cache_sticky_v1',
      'scheme5_pool_sticky',
      makeRollingTextReq('v1', s1.signature, s2.signature, 'Compute 17*19 step by step.'),
    ],
    [
      'text_cache_rerandom_v1',
      'scheme2_pool_compact_v1',
      makeRollingTextReq('v1', s2.signature, s1.signature, 'Compute 17*23 step by step.'),
    ],
    ['text_cache_prime_v2', 'scheme3_pool_v2_cais', makeRollingTextReq('v2', v2a.signature, undefined)],
    [
      'text_cache_rerandom_v2',
      'scheme3_pool_v2_cais',
      makeRollingTextReq('v2', v2b.signature, v2a.signature, 'Compute 17*29 step by step.'),
    ],
    ['text_cache_strip_prime', 'scheme6_strip_keep_thinking', makeRollingTextReq('strip', null, undefined)],
    [
      'text_cache_strip_turn3',
      'scheme6_strip_keep_thinking',
      makeRollingTextReq('strip', null, null, 'Compute 17*31 step by step.'),
    ],
  ]
  for (const [scenario, scheme, body] of rollingCases) {
    const r = await client.call(body)
    rows.push(summarizeResult(scenario, scheme, r, true, false))
  }

  // Part B: 2-step interleaved tool loop + prompt cache + SSE + Claude Code headers.
  const longSys = Array.from(
    { length: 160 },
    (_, i) => `Directive ${i + 1}: Use lookup_metric accurately and keep arithmetic exact for probe ${stamp}.`,
  ).join('\n')
  const sysCached = [{ type: 'text', text: longSys, cache_control: { type: 'ephemeral' } }]

  const step1 = await client.call({
    model: primaryModel,
    max_tokens: 2048,
    thinking: thinkingParam,
    system: sysCached,
    tools: CALC_TOOLS,
    messages: [
      {
        role: 'user',
        content:
          'Call lookup_metric with key="alpha", then after result call lookup_metric with key="beta", then sum both.',
      },
    ],
  })
  const th1 = extractThinking(step1.json)
  const tu1 = extractToolUse(step1.json)
  rows.push(summarizeResult('continuous_tool_step1_prime', 'scheme1_preserve_genuine', step1, true, false))
  if (!th1 || !tu1) return rows

  const step2 = await client.call({
    model: primaryModel,
    max_tokens: 2048,
    thinking: thinkingParam,
    system: sysCached,
    tools: CALC_TOOLS,
    messages: [
      {
        role: 'user',
        content:
          'Call lookup_metric with key="alpha", then after result call lookup_metric with key="beta", then sum both.',
      },
      { role: 'assistant', content: [th1, tu1] },
      {
        role: 'user',
        content: [
          { type: 'tool_result', tool_use_id: tu1.id, content: 'alpha=120', cache_control: { type: 'ephemeral' } },
        ],
      },
    ],
  })
  const th2 = extractThinking(step2.json)
  const tu2 = extractToolUse(step2.json)
  rows.push(summarizeResult('continuous_tool_step2_genuine', 'scheme1_preserve_genuine', step2, true, false))
  if (!th2 || !tu2) return rows

  const mkStep3 = (b1, b2, thParam = thinkingParam) => ({
    model: primaryModel,
    max_tokens: 2048,
    ...(thParam ? { thinking: thParam } : {}),
    system: sysCached,
    tools: CALC_TOOLS,
    messages: [
      {
        role: 'user',
        content:
          'Call lookup_metric with key="alpha", then after result call lookup_metric with key="beta", then sum both.',
      },
      { role: 'assistant', content: [...b1, tu1] },
      {
        role: 'user',
        content: [
          { type: 'tool_result', tool_use_id: tu1.id, content: 'alpha=120', cache_control: { type: 'ephemeral' } },
        ],
      },
      { role: 'assistant', content: [...b2, tu2] },
      {
        role: 'user',
        content: [
          { type: 'tool_result', tool_use_id: tu2.id, content: 'beta=340', cache_control: { type: 'ephemeral' } },
        ],
      },
    ],
  })

  const step3Matrix = [
    ['tool_step3_genuine', 'scheme1_preserve_genuine', mkStep3([th1], [th2]), true, false],
    [
      'tool_step3_sticky_pass1',
      'scheme5_pool_sticky',
      mkStep3(
        [{ type: 'thinking', thinking: th1.thinking, signature: s1.signature }],
        [{ type: 'thinking', thinking: th2.thinking, signature: s2.signature }],
      ),
      true,
      false,
    ],
    [
      'tool_step3_sticky_pass2_same',
      'scheme5_pool_sticky',
      mkStep3(
        [{ type: 'thinking', thinking: th1.thinking, signature: s1.signature }],
        [{ type: 'thinking', thinking: th2.thinking, signature: s2.signature }],
      ),
      true,
      false,
    ],
    [
      'tool_step3_rerandom_compact',
      'scheme2_pool_compact_v1',
      mkStep3(
        [{ type: 'thinking', thinking: th1.thinking, signature: s3.signature }],
        [{ type: 'thinking', thinking: th2.thinking, signature: s1.signature }],
      ),
      true,
      false,
    ],
    [
      'tool_step3_redacted_plus_pool_v1',
      'scheme2_pool_compact_v1',
      mkStep3(
        [
          { type: 'redacted_thinking', data: 'Zm9yZWlnbl9yZWRhY3RlZF9ibG9i' },
          { type: 'thinking', thinking: th1.thinking, signature: s1.signature },
        ],
        [{ type: 'thinking', thinking: th2.thinking, signature: s2.signature }],
      ),
      true,
      false,
    ],
    [
      'tool_step3_redacted_only',
      'scheme_redacted_only',
      mkStep3(
        [{ type: 'redacted_thinking', data: 'Zm9yZWlnbl9yZWRhY3RlZF9ibG9i' }],
        [{ type: 'redacted_thinking', data: 'Zm9yZWlnbl9yZWRhY3RlZF9ibG9i' }],
      ),
      true,
      false,
    ],
    [
      'tool_step3_v2_compact',
      'scheme3_pool_v2_cais',
      mkStep3(
        [{ type: 'thinking', thinking: '', signature: v2a.signature }],
        [{ type: 'thinking', thinking: '', signature: v2b.signature }],
      ),
      true,
      false,
    ],
    [
      'tool_step3_long_v1_bloat',
      'scheme4_pool_long_v1',
      mkStep3(
        [{ type: 'thinking', thinking: th1.thinking, signature: longSig.signature }],
        [{ type: 'thinking', thinking: th2.thinking, signature: longSig.signature }],
      ),
      true,
      false,
    ],
    ['tool_step3_strip_both_keep_think', 'scheme6_strip_keep_thinking', mkStep3([], []), true, false],
    [
      'tool_step3_hybrid_strip_old_pool_latest',
      'scheme7_hybrid_open_loop_only',
      mkStep3([], [{ type: 'thinking', thinking: th2.thinking, signature: s1.signature }]),
      true,
      false,
    ],
    [
      'tool_step3_fake_step1_genuine_step2',
      'scheme1_preserve_raw_broken',
      mkStep3([{ type: 'thinking', thinking: th1.thinking, signature: 'fake_broken_step1' }], [th2]),
      true,
      true,
    ],
    ['tool_step3_strip_disable_thinking', 'scheme_fallback_disable_thinking', mkStep3([], [], null), false, false],
  ]

  for (const [scenario, scheme, body, expectThinking, expectBroken] of step3Matrix) {
    const r = await client.call(body)
    rows.push(summarizeResult(scenario, scheme, r, expectThinking, expectBroken))
  }

  const ccHeaders = {
    'user-agent': 'claude-cli/2.1.337 (external, cli)',
    'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14',
  }
  const ssePool = await client.callSSE(
    mkStep3(
      [{ type: 'thinking', thinking: th1.thinking, signature: s1.signature }],
      [{ type: 'thinking', thinking: th2.thinking, signature: s2.signature }],
    ),
    ccHeaders,
  )
  rows.push(summarizeResult('sse_cc_tool_loop_pool_v1', 'scheme2_pool_compact_v1', ssePool, true, false))

  const sseBroken = await client.callSSE(
    mkStep3([{ type: 'thinking', thinking: th1.thinking, signature: 'fake_sse_broken_sig' }], [th2]),
    ccHeaders,
  )
  rows.push(summarizeResult('sse_cc_tool_loop_broken_sig', 'scheme1_preserve_raw_broken', sseBroken, true, true))

  return rows
}

async function runCrossModelSuite(client, harvested) {
  const rows = []
  const pick = (prefix) => harvested.find((h) => h.model.startsWith(prefix))
  const sources = [
    ['o45_v0_or_v1', pick('claude-opus-4-5')],
    ['s46_compact', harvested.find((h) => h.label === 'compact_primary_a') || pick('claude-sonnet-4-6')],
    ['o47_env', pick('claude-opus-4-7')],
    ['o5_v2_compact', harvested.find((h) => h.label === 'compact_v2_a') || pick('claude-opus-5')],
  ].filter(([, item]) => Boolean(item))

  const targets = [
    ['claude-sonnet-4-6', { type: 'enabled', budget_tokens: 1024 }],
    ['claude-opus-4-6', { type: 'enabled', budget_tokens: 1024 }],
    ['claude-opus-4-7', { type: 'adaptive' }],
    ['claude-opus-5', { type: 'adaptive' }],
  ].filter(([id]) => harvested.some((h) => h.model === id))

  for (const [targetModel, thinking] of targets) {
    for (const [srcTag, src] of sources) {
      const r = await client.call({
        model: targetModel,
        max_tokens: 2048,
        thinking,
        messages: [
          { role: 'user', content: 'Solve smallest x>0 with x%7=3 and x%11=5.' },
          {
            role: 'assistant',
            content: [
              { type: 'thinking', thinking: src.thinking || '', signature: src.signature },
              { type: 'text', text: '38' },
            ],
          },
          { role: 'user', content: 'Now solve step by step: smallest y>0 with y%7=4 and y%13=5.' },
        ],
      })
      rows.push(summarizeResult(`xmodel_${srcTag}_to_${targetModel}`, `source_${src.schema}`, r, true, false))
    }
  }
  return rows
}

function buildPoolIndex(harvested) {
  const nonVerbose = harvested.filter((h) => h.label !== 'verbose_long_v1')
  const compact = nonVerbose
    .filter((h) => !isV2Schema(h.schema) && h.sigLen <= 1200)
    .sort((a, b) => a.sigLen - b.sigLen)
  const v2 = nonVerbose.filter((h) => isV2Schema(h.schema) && h.sigLen <= 1400).sort((a, b) => a.sigLen - b.sigLen)
  const long = harvested.find((h) => h.label === 'verbose_long_v1') || compact[compact.length - 1] || harvested[0]
  return {
    compact: compact.length ? compact : nonVerbose.length ? nonVerbose : harvested,
    v2,
    long,
  }
}

function selectExportEntries(pool, harvestSchema) {
  if (harvestSchema === 'compact-v1') return pool.compact
  if (harvestSchema === 'compact-v2') return pool.v2.length ? pool.v2 : pool.compact
  return [...pool.compact, ...pool.v2]
}

function printUsage() {
  console.log(`Usage:
  ANTHROPIC_BASE_URL=https://... ANTHROPIC_API_KEY=sk-... \\
    node tools/test/probe-anthropic-thinking-signatures.mjs [options]

Options:
  --base-url <url>           Upstream base URL (or ANTHROPIC_BASE_URL)
  --api-key <key>            Upstream API key (or ANTHROPIC_API_KEY)
  --model <id>               Primary model for resume/continuous suites (default: claude-sonnet-4-6)
  --thinking <mode>          auto | enabled | adaptive (default: auto)
  --suite <name>             all | harvest | resume | continuous | cross-model (default: all)
  --harvest-out <file>       Export compact verified signatures as VM2 thinking-signature-pool JSON
  --harvest-schema <filter>  compact-v1 | compact-v2 | all (default: compact-v1)
  --timeout-ms <ms>          Per-request timeout in ms (default: 45000)
  --json                     Emit full machine-readable JSON report`)
}

async function main() {
  const opts = parseArgs(process.argv.slice(2))
  if (opts.help) {
    printUsage()
    return
  }
  if (opts.errors.length) {
    for (const msg of opts.errors) console.error(msg)
    printUsage()
    process.exitCode = 2
    return
  }
  if (!opts.baseUrl || !opts.apiKey) {
    printUsage()
    process.exitCode = 2
    return
  }

  const client = makeClient(opts.baseUrl, opts.apiKey, opts.timeoutMs)
  const harvested = await harvestSignatures(client, opts.primaryModel, opts.thinkingMode)
  if (harvested.length === 0) {
    console.error('Failed to harvest any thinking signature from upstream.')
    process.exitCode = 1
    return
  }

  const pool = buildPoolIndex(harvested)
  if (opts.harvestOut) {
    const outPath = path.resolve(opts.harvestOut)
    const seen = new Set()
    const exportSigs = []
    for (const entry of selectExportEntries(pool, opts.harvestSchema)) {
      if (entry.label === 'verbose_long_v1') continue
      if (!seen.has(entry.signature)) {
        seen.add(entry.signature)
        exportSigs.push(entry.signature)
      }
    }
    fs.mkdirSync(path.dirname(outPath), { recursive: true })
    fs.writeFileSync(
      outPath,
      JSON.stringify(
        {
          signatures: exportSigs,
          meta: {
            harvested_at: new Date().toISOString(),
            count: exportSigs.length,
            schema_filter: opts.harvestSchema,
            schemas: [...new Set(harvested.map((h) => h.schema))],
          },
        },
        null,
        2,
      ),
      'utf8',
    )
  }

  const results = []
  if (opts.suite === 'all' || opts.suite === 'resume') {
    results.push(...(await runResumeSuite(client, opts.primaryModel, opts.thinkingMode, pool)))
  }
  if (opts.suite === 'all' || opts.suite === 'continuous') {
    results.push(...(await runContinuousAndToolCacheSuite(client, opts.primaryModel, opts.thinkingMode, pool)))
  }
  if (opts.suite === 'all' || opts.suite === 'cross-model') {
    results.push(...(await runCrossModelSuite(client, harvested)))
  }

  const unexpectedFailures = results.filter((r) => !r._expectBroken && r.outcome !== 'ok')
  const publicResults = results.map(({ _expectBroken, ...rest }) => rest)

  const report = {
    endpoint: client.endpoint,
    primaryModel: opts.primaryModel,
    harvested: harvested.map(({ signature: _omit, thinking: _omitT, ...rest }) => rest),
    results: publicResults,
  }

  if (unexpectedFailures.length > 0) {
    process.exitCode = 1
  }

  if (opts.json) {
    console.log(JSON.stringify(report, null, 2))
    return
  }

  console.log(`Endpoint: ${client.endpoint} (model: ${opts.primaryModel})`)
  console.log('\n=== Harvested Thinking Signature Schemas ===')
  console.table(report.harvested)
  if (publicResults.length) {
    console.log('\n=== Multi-Scheme Test Matrix (Resume / Continuous / Tool Loop / Cache / Cross-Model) ===')
    console.table(publicResults)
  }
  if (unexpectedFailures.length > 0) {
    console.error(`\n${unexpectedFailures.length} positive-control scenario(s) failed unexpectedly.`)
  }
}

await main()
