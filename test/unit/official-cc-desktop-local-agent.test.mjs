import assert from 'node:assert/strict'
import { describe, it } from 'node:test'
import { verifyOfficialClaudeCode } from '../../src/lib/identity/official-cc-verifier.mjs'

const SESSION_ID = '4b15791f-0ce3-4dd8-a856-33c395d0fa10'
const DEVICE_ID = 'a6861d9133d3eeba52cc75a838d0897dbb11f4636ab58f4e24954c0c85794738'
const PROMPT = '我现在连接的url是哪个？'

function makeDesktop21345Headers(overrides = {}) {
  return {
    'user-agent': 'claude-cli/2.1.345 (external, local-agent, agent-sdk/0.3.345)',
    'x-app': 'cli',
    'anthropic-version': '2023-06-01',
    'anthropic-dangerous-direct-browser-access': 'true',
    'anthropic-beta': 'claude-code-20250219,interleaved-thinking-2025-05-14',
    'x-stainless-lang': 'js',
    'x-stainless-os': 'MacOS',
    'x-stainless-arch': 'arm64',
    'x-stainless-runtime': 'node',
    'x-stainless-runtime-version': 'v26.12.1',
    'x-stainless-package-version': '0.128.0',
    'x-stainless-retry-count': '0',
    'x-stainless-timeout': '900',
    'x-claude-code-session-id': SESSION_ID,
    ...overrides,
  }
}

function makeDesktop21345Body(overrides = {}) {
  const fp3 = '2b3'
  return {
    model: 'claude-opus-5-5',
    max_tokens: 1024,
    system: [
      {
        type: 'text',
        text: `x-anthropic-billing-header: cc_version=2.1.345.${fp3}; cc_entrypoint=local-agent;`,
      },
      {
        type: 'text',
        text: "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
      },
      {
        type: 'text',
        text: '<application_details>\nClaude is operating as an agent inside the Claude desktop app. This agent capability is currently a research preview.\n</application_details>',
      },
    ],
    tools: [
      { name: 'Agent', input_schema: { type: 'object' } },
      { name: 'Edit', input_schema: { type: 'object' } },
      { name: 'Read', input_schema: { type: 'object' } },
      { name: 'Write', input_schema: { type: 'object' } },
      { name: 'mcp__cowork__present_files', input_schema: { type: 'object' } },
      { name: 'mcp__workspace__bash', input_schema: { type: 'object' } },
      { name: 'DeferredToolPlaceholder', input_schema: { type: 'object' } },
    ],
    metadata: {
      user_id: JSON.stringify({
        device_id: DEVICE_ID,
        account_uuid: '',
        session_id: SESSION_ID,
      }),
    },
    messages: [{ role: 'user', content: [{ type: 'text', text: PROMPT }] }],
    ...overrides,
  }
}

describe('Claude Desktop 2.1.345 local-agent verification', () => {
  it('allows direct Claude Desktop 2.1.345 local-agent without anthropic-client-platform when Cowork envelope is verified', () => {
    const verdict = verifyOfficialClaudeCode(makeDesktop21345Headers(), makeDesktop21345Body())
    assert.equal(verdict.tier, 'official_direct')
    assert.equal(verdict.official, true)
    assert.equal(verdict.hasForeignSystem, false)
    assert.deepEqual(verdict.failReasons, [])
  })

  it('rejects spoofed local-agent missing agent-sdk/ in User-Agent', () => {
    const verdict = verifyOfficialClaudeCode(
      makeDesktop21345Headers({ 'user-agent': 'claude-cli/2.1.345 (external, local-agent)' }),
      makeDesktop21345Body(),
    )
    assert.equal(verdict.tier, 'spoofed_cc')
    assert.equal(verdict.official, false)
    assert.ok(verdict.failReasons.includes('clone:omp_local_agent'))
  })

  it('rejects spoofed local-agent missing desktop <application_details> block', () => {
    const body = makeDesktop21345Body()
    body.system = body.system.slice(0, 2)
    const verdict = verifyOfficialClaudeCode(makeDesktop21345Headers(), body)
    assert.equal(verdict.tier, 'spoofed_cc')
    assert.equal(verdict.official, false)
    assert.ok(verdict.failReasons.includes('clone:omp_local_agent'))
  })

  it('rejects spoofed local-agent with non-official tool', () => {
    const body = makeDesktop21345Body()
    body.tools.push({ name: 'read_file', input_schema: { type: 'object' } })
    const verdict = verifyOfficialClaudeCode(makeDesktop21345Headers(), body)
    assert.equal(verdict.tier, 'spoofed_cc')
    assert.equal(verdict.official, false)
    assert.ok(verdict.failReasons.includes('missing_standard_tools'))
  })

  it('allows direct Claude Desktop 2.1.345 local-agent subagent with cc_is_subagent=true and official subagent prompt', () => {
    const body = makeDesktop21345Body()
    body.system = [
      {
        type: 'text',
        text: 'x-anthropic-billing-header: cc_version=2.1.345.2b3; cc_entrypoint=local-agent; cc_is_subagent=true;',
      },
      {
        type: 'text',
        text: "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
      },
      {
        type: 'text',
        text: "You are an agent for Claude Code, Anthropic's official CLI for Claude. Given the user's message, you should use the tools available to complete the task.",
      },
    ]
    const verdict = verifyOfficialClaudeCode(makeDesktop21345Headers(), body)
    assert.equal(verdict.tier, 'official_direct')
    assert.equal(verdict.official, true)
    assert.deepEqual(verdict.failReasons, [])
  })

  it('rejects spoofed local-agent subagent with custom system[2] prompt', () => {
    const body = makeDesktop21345Body()
    body.system = [
      {
        type: 'text',
        text: 'x-anthropic-billing-header: cc_version=2.1.345.2b3; cc_entrypoint=local-agent; cc_is_subagent=true;',
      },
      {
        type: 'text',
        text: "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
      },
      {
        type: 'text',
        text: 'You are a custom third-party assistant.',
      },
    ]
    const verdict = verifyOfficialClaudeCode(makeDesktop21345Headers(), body)
    assert.equal(verdict.tier, 'spoofed_cc')
    assert.equal(verdict.official, false)
    assert.ok(verdict.failReasons.includes('clone:omp_local_agent'))
  })
})
