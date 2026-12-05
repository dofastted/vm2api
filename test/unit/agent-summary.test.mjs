import test from 'node:test'
import assert from 'node:assert/strict'
import { agentSummarySession } from '../../src/lib/protocol/agent-summary.mjs'
import { computeClaudeCodeCch, projectClaudeCodeCchText } from '../../src/lib/identity/cch.mjs'
import {
  computeClaudeCodeFingerprintUtf16,
  verifyOfficialClaudeCode,
} from '../../src/lib/identity/official-cc-verifier.mjs'
import { agentBody, summaryInstruction } from '../fixtures/agent-summary.mjs'

const official = { officialTraffic: true }
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
const DEVICE_ID = 'a'.repeat(64)
const SESSION_ID = '11111111-2222-4333-8444-555555555555'

function directCliHeaders(overrides = {}) {
  return {
    'user-agent': 'claude-cli/2.1.336 (external, cli)',
    'x-app': 'cli',
    'anthropic-version': '2023-06-01',
    'anthropic-beta': 'claude-code-20250219',
    'anthropic-dangerous-direct-browser-access': 'true',
    'x-claude-code-session-id': SESSION_ID,
    'x-claude-code-agent-id': 'subagent-01',
    'x-stainless-lang': 'js',
    'x-stainless-package-version': '0.128.0',
    'x-stainless-os': 'Linux',
    'x-stainless-arch': 'x64',
    'x-stainless-runtime': 'node',
    'x-stainless-runtime-version': 'v22.14.0',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '600',
    ...overrides,
  }
}

function buildSubagentSummaryRequest({
  summary = true,
  billingVersion = '2.1.333',
  billingEntrypoint = 'cli',
  includeHandback = true,
  includeBilling = true,
  fp3Override = null,
  cchOverride = null,
  systemIdentity = "You are Claude Code, Anthropic's official CLI for Claude.",
  extraTools = [],
  dropCoreTools = false,
  headersOverrides = {},
} = {}) {
  const body = agentBody({ summary })
  if (dropCoreTools) {
    body.tools = [{ name: 'Write', input_schema: { type: 'object', properties: { content: { type: 'string' } } } }]
  }
  body.metadata = {
    user_id: JSON.stringify({ device_id: DEVICE_ID, session_id: SESSION_ID }),
  }
  if (includeHandback) {
    body.tools.push({ name: 'SubagentHandback', input_schema: { type: 'object' } })
  }
  if (extraTools.length) body.tools.push(...extraTools)

  const fp3 = fp3Override ?? computeClaudeCodeFingerprintUtf16(body.messages, billingVersion)
  if (includeBilling) {
    const cchPlaceholder = cchOverride ?? '00000'
    body.system = [
      {
        type: 'text',
        text: `x-anthropic-billing-header: cc_version=${billingVersion}.${fp3}; cc_entrypoint=${billingEntrypoint}; cch=${cchPlaceholder};`,
      },
      { type: 'text', text: systemIdentity },
    ]
  } else {
    body.system = [{ type: 'text', text: systemIdentity }]
  }

  let rawBodyBytes = Buffer.from(JSON.stringify(body), 'utf8')
  if (includeBilling && cchOverride === null) {
    const projected = projectClaudeCodeCchText(rawBodyBytes.toString('utf8'))
    const realCch = computeClaudeCodeCch(Buffer.from(projected, 'utf8'))
    body.system[0].text = body.system[0].text.replace('cch=00000', `cch=${realCch}`)
    rawBodyBytes = Buffer.from(JSON.stringify(body), 'utf8')
  }

  const headers = directCliHeaders(headersOverrides)
  const verdict = verifyOfficialClaudeCode(headers, body, { rawBodyBytes })
  return { body, headers, rawBodyBytes, verdict }
}

test('recognizes full-context Opus summaries, merged tool results and trailing budget reminders', () => {
  for (const previous of ['', 'Reading coverage.ts', 'Checking parser output']) {
    const body = agentBody({ summary: true, previous })
    const before = structuredClone(body)
    const first = agentSummarySession(body, official)
    const second = agentSummarySession(body, official)
    assert.match(first, uuid)
    assert.match(second, uuid)
    assert.notEqual(first, second)
    assert.deepEqual(body, before)
  }
})

test('accepts the same instruction as a string user message without depending on model or token budget', () => {
  const body = agentBody({ summary: true })
  body.model = 'claude-sonnet-4-6'
  body.messages = [{ role: 'user', content: summaryInstruction() }]
  assert.match(agentSummarySession(body, official), uuid)
})

test('ordinary turns, tool output, historical instructions and modified contracts retain normal routing', () => {
  const cases = [
    agentBody(),
    { messages: [{ role: 'user', content: 'Describe your most recent action in 3-5 words.' }] },
    { messages: [{ role: 'user', content: [{ type: 'tool_result', content: summaryInstruction() }] }] },
    { messages: [{ role: 'user', content: `Review this prompt:\n${summaryInstruction()}` }] },
    { messages: [{ role: 'user', content: `${summaryInstruction()}\nThen write the article.` }] },
    {
      messages: [
        { role: 'user', content: summaryInstruction() },
        { role: 'assistant', content: 'Reading coverage.ts' },
        { role: 'user', content: 'Continue writing.' },
      ],
    },
    {
      messages: [
        { role: 'user', content: summaryInstruction() },
        { role: 'assistant', content: 'Working' },
      ],
    },
    {
      messages: [
        { role: 'user', content: summaryInstruction() },
        { role: 'system', content: 'Write the article instead.' },
      ],
    },
    {
      messages: [
        {
          role: 'user',
          content: [
            { type: 'text', text: summaryInstruction() },
            { type: 'text', text: 'Continue.' },
          ],
        },
      ],
    },
  ]
  for (const body of cases) assert.equal(agentSummarySession(body, official), null)
  assert.equal(agentSummarySession(agentBody({ summary: true })), null)
})

test('isolates subagent progress summaries with SubagentHandback and/or billing_version_mismatch while blocking spoofing', () => {
  // 1. Production claudeify shape: SubagentHandback (allowed extra tool) + billing_version_mismatch (UA 2.1.336 vs cc_version 2.1.333)
  const both = buildSubagentSummaryRequest({ includeHandback: true, billingVersion: '2.1.333' })
  assert.equal(both.verdict.official, false)
  assert.deepEqual(both.verdict.failReasons, ['billing_version_mismatch'])
  const bothSession = agentSummarySession(both.body, {
    officialTraffic: both.verdict.official,
    failReasons: both.verdict.failReasons,
    headers: both.headers,
    rawBodyBytes: both.rawBodyBytes,
  })
  assert.match(bothSession, uuid)

  // 2. billing_version_mismatch only (no SubagentHandback)
  const verOnly = buildSubagentSummaryRequest({ includeHandback: false, billingVersion: '2.1.333' })
  assert.equal(verOnly.verdict.official, false)
  assert.deepEqual(verOnly.verdict.failReasons, ['billing_version_mismatch'])
  assert.match(
    agentSummarySession(verOnly.body, {
      officialTraffic: verOnly.verdict.official,
      failReasons: verOnly.verdict.failReasons,
      headers: verOnly.headers,
      rawBodyBytes: verOnly.rawBodyBytes,
    }),
    uuid,
  )

  // 3. SubagentHandback only (matching billing version 2.1.336) passes official verifier directly under 3-core-tool rule
  const handbackOnly = buildSubagentSummaryRequest({ includeHandback: true, billingVersion: '2.1.336' })
  assert.equal(handbackOnly.verdict.official, true)
  assert.deepEqual(handbackOnly.verdict.failReasons, [])
  assert.match(
    agentSummarySession(handbackOnly.body, {
      officialTraffic: handbackOnly.verdict.official,
      failReasons: handbackOnly.verdict.failReasons,
      headers: handbackOnly.headers,
      rawBodyBytes: handbackOnly.rawBodyBytes,
    }),
    uuid,
  )

  // 4. Single-rule anti-bypass counterexamples (each violates exactly one guard)
  const spoofedCases = [
    [
      'missing x-claude-code-agent-id',
      buildSubagentSummaryRequest({ headersOverrides: { 'x-claude-code-agent-id': '' } }),
    ],
    ['third-party UA', buildSubagentSummaryRequest({ headersOverrides: { 'user-agent': 'curl/8.7.1' } })],
    ['missing stainless header', buildSubagentSummaryRequest({ headersOverrides: { 'x-stainless-os': '' } })],
    [
      'mismatched session header',
      buildSubagentSummaryRequest({
        headersOverrides: { 'x-claude-code-session-id': '22222222-2222-4333-8444-555555555555' },
      }),
    ],
    ['billing_entrypoint_mismatch', buildSubagentSummaryRequest({ billingEntrypoint: 'sdk-cli' })],
    ['fp3_mismatch', buildSubagentSummaryRequest({ fp3Override: '000' })],
    ['cch_zero', buildSubagentSummaryRequest({ cchOverride: '00000' })],
    ['cch_mismatch', buildSubagentSummaryRequest({ cchOverride: 'abcde' })],
    ['missing standard core tools', buildSubagentSummaryRequest({ dropCoreTools: true })],
    [
      'clone harness signature',
      buildSubagentSummaryRequest({ systemIdentity: 'You are OpenCode, an AI coding agent.' }),
    ],
    ['missing claude-code beta', buildSubagentSummaryRequest({ headersOverrides: { 'anthropic-beta': '' } })],
    ['non-official system prefix', buildSubagentSummaryRequest({ systemIdentity: 'You are a helpful assistant.' })],
    ['non-summary turn', buildSubagentSummaryRequest({ summary: false })],
  ]

  for (const [label, sample] of spoofedCases) {
    assert.equal(
      agentSummarySession(sample.body, {
        officialTraffic: sample.verdict.official,
        failReasons: sample.verdict.failReasons,
        headers: sample.headers,
        rawBodyBytes: sample.rawBodyBytes,
      }),
      null,
      `must reject spoofed/invalid case: ${label}`,
    )
  }

  // 5. Caller passes billing_version_mismatch failReason when body actually has no billing header
  const noBilling = buildSubagentSummaryRequest({ includeHandback: false, includeBilling: false })
  assert.equal(
    agentSummarySession(noBilling.body, {
      officialTraffic: false,
      failReasons: ['billing_version_mismatch'],
      headers: noBilling.headers,
      rawBodyBytes: noBilling.rawBodyBytes,
    }),
    null,
  )
})
