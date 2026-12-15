import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { describe, it } from 'node:test'
import { fileURLToPath } from 'node:url'
import { sealClaudeCodeCch } from '../../src/lib/identity/cch.mjs'
import { claudeCodeOnlyError, isClaudeCodeFamilyRequest } from '../../src/lib/identity/claude-code-only.mjs'
import {
  computeFingerprintFromTextUtf16,
  isOfficialClaudeToolName,
  verifyOfficialClaudeCode,
} from '../../src/lib/identity/official-cc-verifier.mjs'

const COMPAT_FIXTURE = JSON.parse(
  fs.readFileSync(
    path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../../../test/fixtures/official-cc-compatibility.json'),
    'utf8',
  ),
)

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

  const { localAgentFp3 } = COMPAT_FIXTURE
  for (const { name, entrypoint = 'local-agent', turns, fp3, omitEnvelope, failure } of localAgentFp3.cases) {
    it(`#3920 ${name}`, () => {
      const version = '2.1.345'
      const sdk = entrypoint === 'cli' ? '' : ', agent-sdk/0.3.345'
      const headers = makeDesktop21345Headers({ 'user-agent': `claude-cli/${version} (external, ${entrypoint}${sdk})` })
      const body = makeDesktop21345Body({
        messages: turns.map((turn) => ({
          role: 'user',
          content: turn.map((block) => ({ type: 'text', text: localAgentFp3.blocks[block] })),
        })),
      })
      const fingerprint = computeFingerprintFromTextUtf16(localAgentFp3.blocks[fp3], version)
      body.system[0].text = `x-anthropic-billing-header: cc_version=${version}.${fingerprint}; cc_entrypoint=${entrypoint};`
      if (entrypoint !== 'local-agent') {
        body.system[1].text = "You are Claude Code, Anthropic's official CLI for Claude."
        body.tools = ['Bash', 'Read', 'Edit'].map((tool) => ({ name: tool, input_schema: { type: 'object' } }))
      }
      if (omitEnvelope || entrypoint !== 'local-agent') body.system.pop()

      const verdict = verifyOfficialClaudeCode(headers, body)
      assert.deepEqual(verdict.failReasons, failure ? [failure] : [])
      assert.equal(verdict.official, !failure)
      assert.equal(verdict.billing.fp3Verified, failure !== 'fp3_mismatch')
    })
  }
})

describe('Agent SDK web_search side-query verification (#4038, #4113)', () => {
  it('verifies shared golden fixture cases via verifyOfficialClaudeCode and claude_code_only gate', () => {
    const spec = COMPAT_FIXTURE.agentSdkWebSearch
    const version = spec.version
    const routing = { compatibility: { claude_code_only: true, detect_proxied_official_cc: true } }
    const userId = JSON.stringify({
      device_id: DEVICE_ID,
      account_uuid: '',
      session_id: SESSION_ID,
    })

    for (const c of spec.cases) {
      const headers = makeDesktop21345Headers({
        'user-agent': spec.userAgent,
        ...(c.headers || {}),
      })
      const body = structuredClone(spec.body)
      body.metadata = { user_id: userId }
      if (c.model) body.model = c.model
      if (c.tools) body.tools = c.tools
      if (c.prompt) body.messages = [{ role: 'user', content: [{ type: 'text', text: c.prompt }] }]
      const promptText = body.messages[0].content[0].text
      const fp3 = computeFingerprintFromTextUtf16(promptText, version)
      const entrypoint = c.entrypoint || spec.entrypoint
      body.system[0].text = `x-anthropic-billing-header: cc_version=${version}.${fp3}; cc_entrypoint=${entrypoint}; cch=00000;`
      const rawBodyBytes = sealClaudeCodeCch(JSON.stringify(body))
      const sealedBody = JSON.parse(rawBodyBytes)

      const verdict = verifyOfficialClaudeCode(headers, sealedBody, {
        rawBodyBytes,
        detectProxiedOfficialCc: true,
      })
      const allowed = isClaudeCodeFamilyRequest(headers, sealedBody, { routing, rawBodyBytes })
      const expectedTier = c.tier || 'spoofed_cc'
      assert.equal(verdict.tier, expectedTier, c.name)
      assert.equal(verdict.official, !c.failure, c.name)
      assert.equal(verdict.auxiliary, expectedTier === 'official_auxiliary', c.name)
      assert.equal(allowed, !c.failure, c.name)
      if (c.failure) {
        assert.deepEqual(verdict.failReasons, [c.failure], c.name)
        assert.equal(claudeCodeOnlyError().status, 403, c.name)
      } else {
        assert.deepEqual(verdict.failReasons, [], c.name)
      }
    }
  })
})

describe('CLI 2.1.346 Fable naming suffix, Haiku subagent, and 2-block zero-tool fail-closed (#4224)', () => {
  it('verifies shared cliNaming and tools golden fixtures on Node', () => {
    const naming = COMPAT_FIXTURE.cliNaming
    const userId = JSON.stringify({
      device_id: DEVICE_ID,
      account_uuid: '',
      session_id: SESSION_ID,
    })
    for (const c of naming.cases) {
      const headers = makeDesktop21345Headers({
        'user-agent': naming.userAgent,
        ...(c.headers || {}),
      })
      const body = structuredClone(naming.body)
      body.metadata = { user_id: userId }
      if (c.tools) body.tools = c.tools
      if (c.omitTools) delete body.tools
      if (c.seal) body.system[0].text = `${body.system[0].text} cch=00000;`
      if (c.prompt) body.system[2].text = c.prompt
      if (c.repeatPrompt) body.system[2].text = body.system[2].text.repeat(c.repeatPrompt)
      if (c.omitIdentity) body.system.splice(1, 1)
      if (c.extraBlock) body.system.push({ type: 'text', text: c.extraBlock })
      if (c.append) body.system[2].text = `${body.system[2].text}${c.append}`

      const rawBodyBytes = sealClaudeCodeCch(JSON.stringify(body))
      const sealedBody = JSON.parse(rawBodyBytes)
      const verdict = verifyOfficialClaudeCode(headers, sealedBody, {
        rawBodyBytes,
        detectProxiedOfficialCc: true,
      })
      const expectedTier = c.tier || 'spoofed_cc'
      assert.equal(verdict.tier, expectedTier, c.name)
      assert.equal(verdict.official, !c.failure, c.name)
      assert.equal(verdict.auxiliary, expectedTier === 'official_auxiliary', c.name)
      assert.equal(verdict.allowPassthrough, !c.failure, c.name)
      assert.deepEqual(verdict.failReasons, c.failure ? [c.failure] : [], c.name)
    }

    for (const tool of COMPAT_FIXTURE.tools) {
      assert.equal(isOfficialClaudeToolName(tool.name), tool.valid, tool.name)
    }
  })

  it('verifies shared cli21346Subagent golden matrix (B1, B2, B3, and C fail-closed)', () => {
    const spec = COMPAT_FIXTURE.cli21346Subagent
    const routing = { compatibility: { claude_code_only: true, detect_proxied_official_cc: true } }
    const userId = JSON.stringify({
      device_id: DEVICE_ID,
      account_uuid: '',
      session_id: SESSION_ID,
    })
    const fp3 = computeFingerprintFromTextUtf16(spec.prompt, spec.version)

    for (const c of spec.cases) {
      const headers = makeDesktop21345Headers({
        'user-agent': spec.userAgent,
        'anthropic-beta': 'claude-code-20250219',
        ...(c.agentId ? { 'x-claude-code-agent-id': spec.agentId } : {}),
        ...(c.headers || {}),
      })
      const subagentSeg = c.subagentFlag ? ' cc_is_subagent=true;' : ''
      const tools = structuredClone(c.tools ?? spec.tools)
      if (c.extraTool) tools.push(c.extraTool)
      const body = {
        model: c.model,
        max_tokens: 4096,
        stream: true,
        system: [
          {
            type: 'text',
            text: `x-anthropic-billing-header: cc_version=${spec.version}.${fp3}; cc_entrypoint=${spec.entrypoint}; cch=00000;${subagentSeg}`,
          },
          {
            type: 'text',
            text: c.systemIdentity,
          },
        ],
        tools,
        metadata: { user_id: userId },
        messages: [{ role: 'user', content: [{ type: 'text', text: spec.prompt }] }],
      }
      const rawBodyBytes = sealClaudeCodeCch(JSON.stringify(body))
      const sealedBody = JSON.parse(rawBodyBytes)

      const verdict = verifyOfficialClaudeCode(headers, sealedBody, {
        rawBodyBytes,
        detectProxiedOfficialCc: true,
      })
      const allowed = isClaudeCodeFamilyRequest(headers, sealedBody, { routing, rawBodyBytes })
      const expectedTier = c.tier || 'spoofed_cc'
      assert.equal(verdict.tier, expectedTier, c.name)
      assert.equal(verdict.official, !c.failure, c.name)
      assert.equal(verdict.allowPassthrough, !c.failure, c.name)
      assert.equal(allowed, !c.failure, c.name)
      assert.deepEqual(verdict.failReasons, c.failure ? [c.failure] : [], c.name)
    }
  })
})
