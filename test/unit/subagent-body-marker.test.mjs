import assert from 'node:assert/strict'
import test from 'node:test'
import {
  agentSessionId,
  BODY_AGENT_ID_PREFIX,
  claudeCodeAgentId,
  claudeCodeAgentRootSession,
  claudeCodeBodyAgentId,
  extractCallerSession,
  isClaudeCodeSubagentBody,
  resolveInboundIdentity,
  resolveSchedulerIdentity,
  subagentRootSession,
} from '../../src/lib/identity/identity-rewrite.mjs'
import { prepareInboundProtocolContext } from '../../src/lib/protocol/handle-protocol.mjs'

// Shapes follow what Claude Code 2.1.334 sends (captured against a local mock):
// the billing block is system[0]; sub-agent hops add `cc_is_subagent=true;`.
const ROOT = '3e038d51-dd8f-4f38-8354-9a2ca3f9638e'
const MAIN_BILLING = 'x-anthropic-billing-header: cc_version=2.1.334.969; cc_entrypoint=claude-desktop-3p;'
const SUB_BILLING =
  'x-anthropic-billing-header: cc_version=2.1.334.fa8; cc_entrypoint=claude-desktop-3p; cc_is_subagent=true;'
const REMINDER = '<system-reminder>\n# Environment\nPrimary working directory: /work/app\n</system-reminder>'

function hop({ billing, instruction, turns = 0, system = null }) {
  const messages = [
    {
      role: 'user',
      content: [
        { type: 'text', text: REMINDER },
        { type: 'text', text: instruction },
      ],
    },
  ]
  for (let i = 0; i < turns; i++) {
    messages.push({ role: 'assistant', content: [{ type: 'tool_use', id: `toolu_${i}`, name: 'Read', input: {} }] })
    messages.push({ role: 'user', content: [{ type: 'tool_result', tool_use_id: `toolu_${i}`, content: 'ok' }] })
  }
  return {
    model: 'claude-opus-4-6',
    max_tokens: 64000,
    stream: true,
    system: system ?? [
      { type: 'text', text: billing },
      { type: 'text', text: "You are a Claude agent, built on Anthropic's Claude Agent SDK." },
      { type: 'text', text: 'Agent instructions.' },
    ],
    metadata: { user_id: JSON.stringify({ device_id: 'd'.repeat(64), account_uuid: '', session_id: ROOT }) },
    tools: [{ name: 'Read', input_schema: { type: 'object' } }],
    messages,
  }
}

const mainHop = (turns = 2) => hop({ billing: MAIN_BILLING, instruction: 'Refactor the payment module.', turns })
const agentA = (turns = 0) =>
  hop({ billing: SUB_BILLING, instruction: 'Explore src/pay and list entry points.', turns })
const agentB = (turns = 0) =>
  hop({ billing: SUB_BILLING, instruction: 'Run the payment tests and report failures.', turns })

test('cc_is_subagent is read from the billing system block only', () => {
  assert.equal(isClaudeCodeSubagentBody(agentA()), true)
  assert.equal(isClaudeCodeSubagentBody(mainHop()), false)
  assert.equal(isClaudeCodeSubagentBody({ system: SUB_BILLING }), true)
  assert.equal(isClaudeCodeSubagentBody({ system: `${MAIN_BILLING} cc_is_subagent=true;` }), true)
  assert.equal(isClaudeCodeSubagentBody({ system: 'x-anthropic-billing-header: cc_is_subagent=truex;' }), false)
  // Anywhere else it is ordinary text, not a client marker.
  const inUserText = hop({ billing: MAIN_BILLING, instruction: 'cc_is_subagent=true;' })
  assert.equal(isClaudeCodeSubagentBody(inUserText), false)
  const inOtherBlock = hop({
    billing: MAIN_BILLING,
    instruction: 'x',
    system: [
      { type: 'text', text: MAIN_BILLING },
      { type: 'text', text: 'x-anthropic-billing-header: cc_is_subagent=true;' },
    ],
  })
  assert.equal(isClaudeCodeSubagentBody(inOtherBlock), false)
  assert.equal(isClaudeCodeSubagentBody({ system: 'Agent instructions. cc_is_subagent=true;' }), false)
  assert.equal(isClaudeCodeSubagentBody({}), false)
  assert.equal(isClaudeCodeSubagentBody(null), false)
})

test('a header-less sub-agent hop keeps one agent id for its whole lifetime and differs from other agents', () => {
  const a0 = claudeCodeBodyAgentId(agentA(0))
  assert.ok(a0.startsWith(BODY_AGENT_ID_PREFIX))
  assert.equal(claudeCodeBodyAgentId(agentA(5)), a0, 'later turns append messages; the first instruction stays')
  assert.notEqual(claudeCodeBodyAgentId(agentB()), a0)
  assert.equal(claudeCodeBodyAgentId(mainHop()), '', 'the main thread is never a body agent')
  // Only reminders and no instruction: nothing stable to anchor on.
  const remindersOnly = agentA()
  remindersOnly.messages[0].content = [{ type: 'text', text: REMINDER }]
  assert.equal(claudeCodeBodyAgentId(remindersOnly), '')
  // The header is used as-is; the body only fills in when it is missing.
  assert.equal(claudeCodeAgentId({ 'x-claude-code-agent-id': 'a1077eba1de3e3910' }, agentA()), 'a1077eba1de3e3910')
  assert.equal(claudeCodeAgentId({}, agentA()), a0)
  assert.equal(claudeCodeAgentId({}), '', 'callers that pass no body keep the header-only behaviour')
})

test('scheduler identity: header-less sub-agents leave the main session FIFO, the main thread keeps the root', () => {
  const main = resolveSchedulerIdentity({ inbound: mainHop(), headers: {} })
  const a0 = resolveSchedulerIdentity({ inbound: agentA(0), headers: {} })
  const a3 = resolveSchedulerIdentity({ inbound: agentA(3), headers: {} })
  const b0 = resolveSchedulerIdentity({ inbound: agentB(0), headers: {} })

  assert.equal(main.sessionId, ROOT)
  assert.equal(main.sessionSource, 'explicit')
  assert.equal(main.agentId, null)

  assert.notEqual(a0.sessionId, ROOT)
  assert.equal(a0.sessionId, agentSessionId(ROOT, claudeCodeBodyAgentId(agentA())))
  assert.equal(a0.sessionId, a3.sessionId)
  assert.notEqual(a0.sessionId, b0.sessionId)
  assert.equal(a0.parentSessionId, ROOT)
  assert.equal(b0.parentSessionId, ROOT)
  assert.equal(a0.sessionSource, 'subagent')

  // A real header wins over the body marker (same derivation as before this change).
  const withHeader = resolveSchedulerIdentity({
    inbound: agentA(),
    headers: { 'x-claude-code-agent-id': 'agent-alpha' },
  })
  assert.equal(withHeader.sessionId, agentSessionId(ROOT, 'agent-alpha'))
  assert.equal(withHeader.agentId, 'agent-alpha')
})

test('every caller-session helper agrees on the header-less sub-agent', () => {
  const body = agentA(1)
  const expected = agentSessionId(ROOT, claudeCodeBodyAgentId(body))
  assert.equal(extractCallerSession({ inbound: body, headers: {} }), expected)
  assert.equal(extractCallerSession({ body, headers: {} }), expected)
  assert.equal(resolveInboundIdentity({ inbound: body, headers: {} }).sessionId, expected)
  assert.equal(claudeCodeAgentRootSession({ inbound: body, headers: {} }), ROOT)
  assert.equal(subagentRootSession(body, {}), ROOT)

  const main = mainHop()
  assert.equal(extractCallerSession({ inbound: main, headers: {} }), ROOT)
  assert.equal(claudeCodeAgentRootSession({ inbound: main, headers: {} }), '')
  assert.equal(subagentRootSession(main, {}), null)
})

test('prepareInboundProtocolContext freezes the derived sub-agent identity for the scheduler', () => {
  const { ctx } = prepareInboundProtocolContext({
    inbound: agentB(2),
    headers: { 'user-agent': 'claude-cli/2.1.334 (external, claude-desktop-3p, agent-sdk/0.3.330)' },
    pathName: '/v1/messages',
    protocol: 'anthropic.messages',
    poolId: 'pool_01',
    apiKeyId: 'key_01',
  })
  assert.equal(ctx.inboundIdentity.sessionId, agentSessionId(ROOT, claudeCodeBodyAgentId(agentB())))
  assert.equal(ctx.inboundIdentity.parentSessionId, ROOT)
  assert.equal(ctx.inboundIdentity.sessionSource, 'subagent')
})
