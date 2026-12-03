import assert from 'node:assert/strict'
import test from 'node:test'
import {
  DEFAULT_AGY_MAX_WIRE_TOOL_NAME_CHARS,
  DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES,
  applyAntigravityToolBudget,
} from '../../src/lib/gemini/tool-budget.mjs'
import { canonicalizeInboundForAntigravity } from '../../src/lib/gemini/prompt-normalizer.mjs'

function makeCoreResponsesTools() {
  return [
    {
      type: 'function',
      name: 'exec_command',
      description: 'Runs a command in a PTY, returning output or a session ID. ' + 'E'.repeat(2100),
      parameters: {
        type: 'object',
        properties: {
          cmd: { type: 'string', description: 'Shell command to execute.' },
          workdir: { type: 'string', description: 'Working directory.' },
          yield_time_ms: { type: 'number', description: 'Yield wait time.' },
        },
        required: ['cmd'],
      },
    },
    {
      type: 'function',
      name: 'write_stdin',
      description: 'Writes characters to an existing unified exec session. ' + 'W'.repeat(450),
      parameters: {
        type: 'object',
        properties: {
          session_id: { type: 'number', description: 'Session ID.' },
          chars: { type: 'string', description: 'Bytes to write.' },
        },
        required: ['session_id'],
      },
    },
    {
      type: 'function',
      name: 'list_mcp_resources',
      description: 'Lists resources provided by MCP servers.',
      parameters: { type: 'object', properties: { server: { type: 'string' } } },
    },
    {
      type: 'function',
      name: 'list_mcp_resource_templates',
      description: 'Lists resource templates provided by MCP servers.',
      parameters: { type: 'object', properties: { server: { type: 'string' } } },
    },
    {
      type: 'function',
      name: 'read_mcp_resource',
      description: 'Read a specific resource from an MCP server.',
      parameters: {
        type: 'object',
        properties: { server: { type: 'string' }, uri: { type: 'string' } },
        required: ['server', 'uri'],
      },
    },
    {
      type: 'function',
      name: 'request_user_input',
      description: 'Request user input for one to three short questions.',
      parameters: { type: 'object', properties: { questions: { type: 'array' } }, required: ['questions'] },
    },
    {
      type: 'function',
      name: 'view_image',
      description: 'View a local image file from the filesystem.',
      parameters: { type: 'object', properties: { path: { type: 'string' } }, required: ['path'] },
    },
  ]
}

test('zero-diff fast path: small valid tool sets pass through reference-identically', () => {
  const body = {
    model: 'gemini-4-neon-xhigh',
    stream: true,
    input: [{ role: 'user', content: 'hi' }],
    tools: makeCoreResponsesTools(),
  }
  const res = applyAntigravityToolBudget('openai-responses', body)
  assert.equal(res.changed, false)
  assert.equal(res.body, body)
  assert.equal(res.stats, null)
})

test('Codex Desktop 500+ tool / >500KB payload preserves all core tools intact, drops >46-char names, stays under 48KiB, and is strictly idempotent', () => {
  const core = makeCoreResponsesTools()
  const localNamespaces = [
    {
      type: 'namespace',
      name: 'multi_agent_v1',
      description: 'Multi-agent coordination tools ' + 'M'.repeat(200),
      tools: ['spawn_agent', 'wait_agent', 'send_input', 'close_agent'].map((nm) => ({
        type: 'function',
        name: nm,
        description: `Manage ${nm} with detailed docs ` + 'D'.repeat(800),
        parameters: {
          type: 'object',
          properties: {
            target: { type: 'string', description: 'Very verbose target param doc ' + 'P'.repeat(200) },
          },
          required: ['target'],
        },
      })),
    },
    {
      type: 'namespace',
      name: 'mcp__cua_repl',
      description: 'Browser control',
      tools: [
        {
          type: 'function',
          name: 'js',
          description: 'Run JS in browser ' + 'B'.repeat(1500),
          parameters: {
            type: 'object',
            properties: { code: { type: 'string', description: 'JS code' } },
            required: ['code'],
          },
        },
      ],
    },
  ]

  // 250 overlong connector tools (>46 chars) + 250 short connector tools (<=46 chars) -> >500KB total
  const appNamespaces = [
    {
      type: 'namespace',
      name: 'mcp__codex_apps__atlassian_rovo__legacy',
      description: 'Atlassian Rovo connector',
      tools: Array.from({ length: 150 }, (_, i) => ({
        type: 'function',
        name: `atlassian_rovo_legacy_action_${String(i).padStart(3, '0')}`,
        description: 'Long Atlassian docs ' + 'A'.repeat(900),
        parameters: {
          type: 'object',
          properties: { cloudId: { type: 'string', description: 'Cloud ID ' + 'C'.repeat(150) } },
        },
      })),
    },
    {
      type: 'namespace',
      name: 'mcp__codex_apps__github',
      description: 'GitHub connector',
      tools: [
        // 100 overlong names (>46 chars when joined with `mcp__codex_apps__github_`)
        ...Array.from({ length: 100 }, (_, i) => ({
          type: 'function',
          name: `add_reaction_to_pull_request_review_comment_${String(i).padStart(3, '0')}`,
          description: 'Long GitHub reaction doc ' + 'G'.repeat(900),
          parameters: { type: 'object', properties: { id: { type: 'integer', description: 'ID' } } },
        })),
        // 250 short valid names (`mcp__codex_apps__github_op_000` = 30 chars <= 46)
        ...Array.from({ length: 250 }, (_, i) => ({
          type: 'function',
          name: `op_${String(i).padStart(3, '0')}`,
          description: 'Short GitHub op doc ' + 'H'.repeat(900),
          parameters: {
            type: 'object',
            properties: {
              repo: { type: 'string', description: 'Repository full name ' + 'R'.repeat(180) },
              num: { type: 'integer', description: 'Issue or PR number' },
            },
            required: ['repo'],
          },
        })),
      ],
    },
  ]

  const body = {
    model: 'gemini-4-neon-xhigh',
    stream: true,
    tool_choice: 'auto',
    input: [
      { role: 'user', content: 'run a command' },
      // History calls a Tier 4 short tool `op_249` at the tail of github namespace -> must be pinned!
      {
        type: 'function_call',
        call_id: 'call_hist_1',
        namespace: 'mcp__codex_apps__github',
        name: 'op_249',
        arguments: '{"repo":"a/b"}',
      },
      { type: 'function_call_output', call_id: 'call_hist_1', output: 'ok' },
    ],
    tools: [...core, ...localNamespaces, ...appNamespaces],
  }
  const snapshotBefore = JSON.stringify(body)

  const canon = canonicalizeInboundForAntigravity('openai-responses', body, {
    targetSupportsAcpAdmission: true,
  })

  // Must never mutate caller input
  assert.equal(JSON.stringify(body), snapshotBefore)

  const stats = canon.report.tool_budget
  assert.ok(stats, 'report.tool_budget should be recorded')
  assert.equal(stats.original_functions, 7 + 4 + 1 + 150 + 100 + 250)
  assert.equal(stats.dropped_overlong, 250)
  assert.ok(stats.final_est_mcp_bytes <= DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES)
  assert.ok(canon.report.rules_applied.includes('agy_tool_budget'))

  // All 7 core tools must survive completely intact (description & parameters untouched!)
  const outTools = canon.body.tools
  for (let i = 0; i < core.length; i += 1) {
    assert.equal(outTools[i].name, core[i].name)
    assert.equal(outTools[i].description, core[i].description)
    assert.deepEqual(outTools[i].parameters, core[i].parameters)
  }

  // Local namespaces (`multi_agent_v1`, `mcp__cua_repl`) must survive ahead of `mcp__codex_apps__*`
  const nsNames = outTools.filter((t) => t.type === 'namespace').map((t) => t.name)
  assert.ok(nsNames.includes('multi_agent_v1'))
  assert.ok(nsNames.includes('mcp__cua_repl'))
  // Empty `atlassian_rovo__legacy` (all children overlong) must be removed
  assert.ok(!nsNames.includes('mcp__codex_apps__atlassian_rovo__legacy'))

  // History-pinned Tier 4 tool `op_249` must survive, and its required schema structure must remain valid
  const ghNs = outTools.find((t) => t.type === 'namespace' && t.name === 'mcp__codex_apps__github')
  assert.ok(ghNs, 'github namespace should survive with pinned op_249')
  const pinnedOp = ghNs.tools.find((t) => t.name === 'op_249')
  assert.ok(pinnedOp, 'history-referenced op_249 must be pinned')
  assert.deepEqual(pinnedOp.parameters.required, ['repo'])
  assert.equal(pinnedOp.parameters.properties.repo.type, 'string')

  // No surviving tool may exceed 46 chars wire name
  for (const t of outTools) {
    if (t.type === 'namespace') {
      for (const c of t.tools) {
        assert.ok(`${t.name}_${c.name}`.length <= DEFAULT_AGY_MAX_WIRE_TOOL_NAME_CHARS)
      }
    } else if (t.name) {
      assert.ok(t.name.length <= DEFAULT_AGY_MAX_WIRE_TOOL_NAME_CHARS)
    }
  }

  // Strict idempotency
  const second = applyAntigravityToolBudget('openai-responses', canon.body)
  assert.equal(second.changed, false)
  assert.equal(second.body, canon.body)
})

test('tool_choice forced tool is always preserved even if overlong or in Tier 4', () => {
  const longName = 'mcp__codex_apps__atlassian_rovo__legacy_very_long_tool_name_over_46'
  const body = {
    model: 'gemini-4-neon-xhigh',
    messages: [{ role: 'user', content: 'hi' }],
    tool_choice: { type: 'function', function: { name: longName } },
    tools: [
      {
        type: 'function',
        function: {
          name: longName,
          description: 'Forced tool',
          parameters: { type: 'object', properties: { x: { type: 'string' } } },
        },
      },
      {
        type: 'function',
        function: {
          name: 'another_very_long_tool_name_that_exceeds_forty_six_characters_limit',
          description: 'Unforced overlong tool',
          parameters: { type: 'object', properties: {} },
        },
      },
      {
        type: 'function',
        function: {
          name: 'exec_command',
          description: 'Run command',
          parameters: { type: 'object', properties: { cmd: { type: 'string' } } },
        },
      },
    ],
  }
  const res = applyAntigravityToolBudget('openai-chat', body)
  assert.equal(res.changed, true)
  const names = res.body.tools.map((t) => t.function.name)
  assert.deepEqual(names, [longName, 'exec_command'])
  assert.equal(res.stats.dropped_overlong, 1)
})

test('supports anthropic and gemini functionDeclarations protocols and preserves emoji truncation safety', () => {
  const anthropicTools = [
    {
      name: 'Bash',
      description: 'Execute shell command',
      input_schema: { type: 'object', properties: { command: { type: 'string' } }, required: ['command'] },
    },
    ...Array.from({ length: 120 }, (_, i) => ({
      name: `mcp__plugin_${String(i).padStart(3, '0')}`,
      description: `Plugin ${i} ` + '🚀'.repeat(400),
      input_schema: { type: 'object', properties: { arg: { type: 'string', description: 'Doc ' + 'x'.repeat(200) } } },
    })),
  ]
  const aRes = applyAntigravityToolBudget('anthropic', {
    model: 'claude-sonnet-4-5',
    messages: [{ role: 'user', content: 'run' }],
    tools: anthropicTools,
  })
  assert.equal(aRes.changed, true)
  assert.equal(aRes.body.tools[0].name, 'Bash')
  assert.ok(aRes.stats.final_est_mcp_bytes <= DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES)
  // Verify no lone surrogates introduced when truncating emoji strings
  for (const t of aRes.body.tools) {
    assert.equal(t.description.isWellFormed(), true)
  }

  const geminiBody = {
    contents: [{ role: 'user', parts: [{ text: 'hi' }] }],
    tools: [
      {
        functionDeclarations: [
          {
            name: 'exec_command',
            description: 'Run cmd',
            parameters: { type: 'object', properties: { cmd: { type: 'string' } } },
          },
          ...Array.from({ length: 120 }, (_, i) => ({
            name: `mcp__codex_apps__t_${String(i).padStart(3, '0')}`,
            description: 'App tool ' + 'Z'.repeat(800),
            parameters: { type: 'object', properties: { q: { type: 'string', description: 'Q'.repeat(200) } } },
          })),
        ],
      },
    ],
  }
  const gRes = applyAntigravityToolBudget('gemini', geminiBody)
  assert.equal(gRes.changed, true)
  assert.equal(gRes.body.tools[0].functionDeclarations[0].name, 'exec_command')
  assert.ok(gRes.stats.final_est_mcp_bytes <= DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES)
})

test('extreme core-only overflow compacts core descriptions safely while keeping exec_command intact first', () => {
  const bigCore = Array.from({ length: 30 }, (_, i) => ({
    type: 'function',
    name: i === 0 ? 'exec_command' : `core_tool_${String(i).padStart(2, '0')}`,
    description: `Core tool ${i} ` + 'K'.repeat(2800),
    parameters: {
      type: 'object',
      properties: { cmd: { type: 'string', description: 'Arg doc ' + 'A'.repeat(400) } },
      required: ['cmd'],
    },
  }))
  const res = applyAntigravityToolBudget('openai-responses', {
    model: 'gemini-4-neon-xhigh',
    input: [{ role: 'user', content: 'run' }],
    tools: bigCore,
  })
  assert.equal(res.changed, true)
  assert.equal(res.body.tools[0].name, 'exec_command')
  assert.deepEqual(res.body.tools[0].parameters.required, ['cmd'])
  assert.ok(res.stats.final_est_mcp_bytes <= DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES)
  assert.equal(applyAntigravityToolBudget('openai-responses', res.body).changed, false)
})

test('env kill-switch VM2API_GEMINI_TOOL_BUDGET_ENABLED=0 disables governance immediately', () => {
  const prev = process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED
  process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED = '0'
  try {
    const body = {
      model: 'gemini-4-neon-xhigh',
      input: [{ role: 'user', content: 'hi' }],
      tools: Array.from({ length: 120 }, (_, i) => ({
        type: 'function',
        name: `mcp__codex_apps__very_long_name_exceeding_46_chars_${i}`,
        description: 'X'.repeat(900),
        parameters: { type: 'object', properties: {} },
      })),
    }
    const res = applyAntigravityToolBudget('openai-responses', body)
    assert.equal(res.changed, false)
    assert.equal(res.body, body)
  } finally {
    if (prev === undefined) delete process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED
    else process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED = prev
  }
})
