import assert from 'node:assert/strict'
import test from 'node:test'
import { DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES, applyAntigravityToolBudget } from '../../src/lib/gemini/tool-budget.mjs'
import { canonicalizeInboundForAntigravity, cleanMcpToolNameForMatch } from '../../src/lib/gemini/prompt-normalizer.mjs'

function makeRealisticCodexCoreTools() {
  return [
    {
      type: 'function',
      name: 'exec_command',
      description:
        'Runs a command in a PTY, returning output or a session ID for ongoing interaction. ' + 'E'.repeat(1800),
      parameters: {
        type: 'object',
        properties: {
          cmd: { type: 'string', description: 'Shell command to execute.' },
          justification: { type: 'string', description: 'User-facing approval question for require_escalated.' },
          login: { type: 'boolean', description: 'Request login-shell startup.' },
          max_output_tokens: { type: 'number', description: 'Output token budget.' },
          prefix_rule: { type: 'array', items: { type: 'string' }, description: 'Reusable approval prefix.' },
          sandbox_permissions: {
            type: 'string',
            enum: ['use_default', 'require_escalated'],
            description: 'Per-command sandbox override.',
          },
          shell: { type: 'string', description: 'Shell binary to launch.' },
          tty: { type: 'boolean', description: 'True allocates a PTY.' },
          workdir: { type: 'string', description: 'Working directory for the command.' },
          yield_time_ms: { type: 'number', description: 'Wait before yielding output.' },
        },
        required: ['cmd'],
      },
    },
    {
      type: 'function',
      name: 'write_stdin',
      description:
        'Writes characters to an existing unified exec session and returns recent output. ' + 'W'.repeat(400),
      parameters: {
        type: 'object',
        properties: {
          session_id: { type: 'number', description: 'Identifier of the running unified exec session.' },
          chars: { type: 'string', description: 'Bytes to write to stdin.' },
          max_output_tokens: { type: 'number', description: 'Output token budget.' },
          yield_time_ms: { type: 'number', description: 'Wait time before yielding output.' },
        },
        required: ['session_id'],
      },
    },
    {
      type: 'function',
      name: 'list_mcp_resources',
      description: 'Lists resources provided by MCP servers.',
      parameters: { type: 'object', properties: { cursor: { type: 'string' }, server: { type: 'string' } } },
    },
    {
      type: 'function',
      name: 'list_mcp_resource_templates',
      description: 'Lists resource templates provided by MCP servers.',
      parameters: { type: 'object', properties: { cursor: { type: 'string' }, server: { type: 'string' } } },
    },
    {
      type: 'function',
      name: 'read_mcp_resource',
      description: 'Read a specific resource from an MCP server given the server name and resource URI.',
      parameters: {
        type: 'object',
        properties: { server: { type: 'string' }, uri: { type: 'string' } },
        required: ['server', 'uri'],
      },
    },
    {
      type: 'function',
      name: 'request_user_input',
      description: 'Request user input for one to three short questions and wait for the response.',
      parameters: {
        type: 'object',
        properties: { questions: { type: 'array', items: { type: 'object' } } },
        required: ['questions'],
      },
    },
    {
      type: 'function',
      name: 'view_image',
      description: 'View a local image file from the filesystem when visual inspection is needed.',
      parameters: { type: 'object', properties: { path: { type: 'string' } }, required: ['path'] },
    },
  ]
}

function makeRealisticCodexLargeCatalog() {
  const core = makeRealisticCodexCoreTools()
  const localNamespaces = [
    {
      type: 'namespace',
      name: 'multi_agent_v1',
      description: 'Multi-agent coordination tools ' + 'M'.repeat(200),
      tools: ['spawn_agent', 'wait_agent', 'send_input', 'close_agent'].map((nm) => ({
        type: 'function',
        name: nm,
        description: `Manage ${nm} with detailed guidelines. ` + 'D'.repeat(800),
        parameters: {
          type: 'object',
          properties: {
            target: { type: 'string', description: 'Verbose target parameter doc ' + 'P'.repeat(200) },
            message: { type: 'string', description: 'Verbose message doc ' + 'Q'.repeat(160) },
          },
          required: ['target'],
        },
      })),
    },
    {
      type: 'namespace',
      name: 'mcp__codex_app',
      description: 'Codex Desktop app tools ' + 'C'.repeat(160),
      tools: Array.from({ length: 12 }, (_, i) => ({
        type: 'function',
        name: `thread_op_${String(i).padStart(2, '0')}`,
        description: `Desktop thread operation ${i}. ` + 'T'.repeat(700),
        parameters: {
          type: 'object',
          properties: {
            threadId: { type: 'string', description: 'Thread identifier ' + 'I'.repeat(140) },
            mode: { type: 'string', enum: ['recent', 'history'], description: 'Listing mode' },
          },
          required: ['threadId'],
        },
      })),
    },
    {
      type: 'namespace',
      name: 'mcp__cua_repl',
      description: 'Control native apps or browsers',
      tools: [
        {
          type: 'function',
          name: 'js',
          description: 'Execute JavaScript in cua_repl runtime. ' + 'B'.repeat(1500),
          parameters: {
            type: 'object',
            properties: { code: { type: 'string', description: 'JS code to execute' } },
            required: ['code'],
          },
        },
      ],
    },
  ]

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
          properties: {
            cloudId: { type: 'string', description: 'Cloud ID ' + 'C'.repeat(150) },
          },
          required: ['cloudId'],
        },
      })),
    },
    {
      type: 'namespace',
      name: 'mcp__codex_apps__github',
      description: 'GitHub connector',
      tools: Array.from({ length: 260 }, (_, i) => ({
        type: 'function',
        name: `op_${String(i).padStart(3, '0')}`,
        description: `GitHub operation ${i} ` + 'H'.repeat(950),
        parameters: {
          type: 'object',
          properties: {
            repo: { type: 'string', description: 'Repository full name ' + 'R'.repeat(180) },
            num: { type: 'integer', description: 'Issue or PR number' },
          },
          required: ['repo'],
        },
      })),
    },
  ]

  return { core, tools: [...core, ...localNamespaces, ...appNamespaces] }
}

test('zero-diff fast path preserves small catalogs intact including 47-55 char tool names', () => {
  const tool47 = 'mcp__github__create_repo_dispatch_event_len_47x'
  const tool52 = 'mcp__github__create_repo_dispatch_event_len_52_chars'
  assert.equal(tool47.length, 47)
  assert.equal(tool52.length, 52)
  const body = {
    model: 'gemini-4-neon-xhigh',
    stream: true,
    input: [{ role: 'user', content: 'hi' }],
    tools: [
      ...makeRealisticCodexCoreTools(),
      {
        type: 'function',
        name: tool47,
        description: '47-char tool valid under session-1 9-char prefix',
        parameters: { type: 'object', properties: { q: { type: 'string' } }, required: ['q'] },
      },
      {
        type: 'function',
        name: tool52,
        description: '52-char tool valid under session-1 9-char prefix',
        parameters: { type: 'object', properties: { q: { type: 'string' } }, required: ['q'] },
      },
    ],
  }
  const res = applyAntigravityToolBudget('openai-responses', body)
  assert.equal(res.changed, false)
  assert.equal(res.body, body)
  assert.equal(res.stats, null)
  assert.ok(res.body.tools.some((t) => t.name === tool47))
  assert.ok(res.body.tools.some((t) => t.name === tool52))
})

test('realistic Codex Desktop 430+ tool / >500KB catalog preserves core tools, keeps required schema fields, and is strictly idempotent', () => {
  const { core, tools } = makeRealisticCodexLargeCatalog()
  const body = {
    model: 'gemini-4-neon-xhigh',
    stream: true,
    tool_choice: 'auto',
    input: [{ role: 'user', content: 'run a command' }],
    tools,
  }
  const snapshotBefore = JSON.stringify(body)

  const canon = canonicalizeInboundForAntigravity('openai-responses', body, {
    targetSupportsAcpAdmission: true,
  })

  // Never mutate caller input
  assert.equal(JSON.stringify(body), snapshotBefore)

  const stats = canon.report.tool_budget
  assert.ok(stats, 'report.tool_budget should be recorded')
  assert.equal(stats.original_functions, 7 + 4 + 12 + 1 + 150 + 260)
  assert.ok(stats.original_bytes > 500_000)
  assert.ok(stats.final_est_mcp_bytes <= DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES)
  assert.ok(stats.stripped_schema_descriptions > 0)
  assert.ok(canon.report.rules_applied.includes('agy_tool_budget'))

  // All 7 core tools must survive completely intact (description & 10-param schema untouched)
  const outTools = canon.body.tools
  for (let i = 0; i < core.length; i += 1) {
    assert.equal(outTools[i].name, core[i].name)
    assert.equal(outTools[i].description, core[i].description)
    assert.deepEqual(outTools[i].parameters, core[i].parameters)
  }

  // Local namespaces survive ahead of third-party app connectors, and compacted schemas MUST keep `required` & `enum`
  const multiAgent = outTools.find((t) => t.type === 'namespace' && t.name === 'multi_agent_v1')
  assert.ok(multiAgent, 'multi_agent_v1 namespace should survive')
  const spawn = multiAgent.tools.find((t) => t.name === 'spawn_agent')
  assert.ok(spawn)
  assert.deepEqual(spawn.parameters.required, ['target'])
  assert.equal(spawn.parameters.properties.target.type, 'string')
  assert.equal(spawn.parameters.properties.target.description, undefined)

  const codexApp = outTools.find((t) => t.type === 'namespace' && t.name === 'mcp__codex_app')
  assert.ok(codexApp, 'mcp__codex_app namespace should survive')
  const op0 = codexApp.tools.find((t) => t.name === 'thread_op_00')
  assert.ok(op0)
  assert.deepEqual(op0.parameters.required, ['threadId'])
  assert.deepEqual(op0.parameters.properties.mode.enum, ['recent', 'history'])

  // Strict idempotency
  const second = applyAntigravityToolBudget('openai-responses', canon.body)
  assert.equal(second.changed, false)
  assert.equal(second.body, canon.body)
})

test('appending history calls to visible compacted tools across turns keeps tools byte-identical for prompt cache', () => {
  const { tools } = makeRealisticCodexLargeCatalog()
  const turn1 = canonicalizeInboundForAntigravity(
    'openai-responses',
    {
      model: 'gemini-4-neon-xhigh',
      stream: true,
      tool_choice: 'auto',
      input: [{ role: 'user', content: 'turn 1' }],
      tools,
    },
    { targetSupportsAcpAdmission: true },
  )
  const turn1ToolsJson = JSON.stringify(turn1.body.tools)

  // Pick a visible compacted local-MCP tool (`mcp__codex_app.thread_op_00`) and a visible app connector tool
  const appNs = turn1.body.tools.find((t) => t.type === 'namespace' && t.name.startsWith('mcp__codex_apps__'))
  assert.ok(appNs && appNs.tools.length > 0, 'at least one compacted app connector tool should fit in budget')
  const visibleAppTool = appNs.tools[0]
  assert.ok(visibleAppTool.description.length <= 65, 'visible app connector tool must be compacted on turn 1')

  // Turn 2: append history call to the compacted app connector tool -> tools bytes MUST NOT change
  const turn2 = canonicalizeInboundForAntigravity(
    'openai-responses',
    {
      model: 'gemini-4-neon-xhigh',
      stream: true,
      tool_choice: 'auto',
      input: [
        { role: 'user', content: 'turn 1' },
        {
          type: 'function_call',
          call_id: 'call_turn2_app',
          namespace: appNs.name,
          name: visibleAppTool.name,
          arguments: '{}',
        },
        { type: 'function_call_output', call_id: 'call_turn2_app', output: 'ok' },
        { role: 'user', content: 'turn 2' },
      ],
      tools,
    },
    { targetSupportsAcpAdmission: true },
  )
  assert.equal(
    JSON.stringify(turn2.body.tools),
    turn1ToolsJson,
    'adding a historical call to a compacted plugin tool must not un-compact it or shift tools bytes',
  )

  // Turn 3: append another history call to `mcp__codex_app.thread_op_00` -> tools bytes STILL identical
  const turn3 = canonicalizeInboundForAntigravity(
    'openai-responses',
    {
      model: 'gemini-4-neon-xhigh',
      stream: true,
      tool_choice: 'auto',
      input: [
        { role: 'user', content: 'turn 1' },
        {
          type: 'function_call',
          call_id: 'call_turn2_app',
          namespace: appNs.name,
          name: visibleAppTool.name,
          arguments: '{}',
        },
        { type: 'function_call_output', call_id: 'call_turn2_app', output: 'ok' },
        { role: 'user', content: 'turn 2' },
        {
          type: 'function_call',
          call_id: 'call_turn3_local',
          namespace: 'mcp__codex_app',
          name: 'thread_op_00',
          arguments: '{"threadId":"t1"}',
        },
        { type: 'function_call_output', call_id: 'call_turn3_local', output: 'ok' },
        { role: 'user', content: 'turn 3' },
      ],
      tools,
    },
    { targetSupportsAcpAdmission: true },
  )
  assert.equal(JSON.stringify(turn3.body.tools), turn1ToolsJson)
})

test('history affects eviction priority without un-compacting a tail plugin tool', () => {
  const { tools } = makeRealisticCodexLargeCatalog()
  // Confirm tail tool `mcp__codex_apps__github.op_259` is evicted on turn 1 when not in history
  const turn1 = applyAntigravityToolBudget('openai-responses', {
    model: 'gemini-4-neon-xhigh',
    input: [{ role: 'user', content: 'hi' }],
    tools,
  })
  const gh1 = turn1.body.tools.find((t) => t.type === 'namespace' && t.name === 'mcp__codex_apps__github')
  assert.equal(Boolean(gh1?.tools?.some((t) => t.name === 'op_259')), false)

  // When `op_259` appears in conversation history, Phase 3 retains it while keeping it compacted
  const turn2 = applyAntigravityToolBudget('openai-responses', {
    model: 'gemini-4-neon-xhigh',
    input: [
      { role: 'user', content: 'hi' },
      {
        type: 'function_call',
        call_id: 'call_tail',
        namespace: 'mcp__codex_apps__github',
        name: 'op_259',
        arguments: '{"repo":"a/b"}',
      },
      { type: 'function_call_output', call_id: 'call_tail', output: 'ok' },
    ],
    tools,
  })
  const gh2 = turn2.body.tools.find((t) => t.type === 'namespace' && t.name === 'mcp__codex_apps__github')
  const pinnedTail = gh2?.tools?.find((t) => t.name === 'op_259')
  assert.ok(pinnedTail, 'history-referenced tail tool must be retained by eviction priority')
  assert.ok(pinnedTail.description.length <= 65, 'history-referenced plugin tool must remain compacted')
  assert.deepEqual(pinnedTail.parameters.required, ['repo'])
  assert.ok(turn2.stats.final_est_mcp_bytes <= DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES)
})

test('over-budget packing always preserves tool_choice forced targets across all 4 protocols (including Anthropic)', () => {
  // 1. OpenAI Responses: force tail tool `mcp__codex_apps__github.op_259` under tight budget
  const { tools: respTools } = makeRealisticCodexLargeCatalog()
  const respRes = applyAntigravityToolBudget(
    'openai-responses',
    {
      model: 'gemini-4-neon-xhigh',
      input: [{ role: 'user', content: 'force tail' }],
      tool_choice: { type: 'function', namespace: 'mcp__codex_apps__github', name: 'op_259' },
      tools: respTools,
    },
    { budgetBytes: 8192 },
  )
  const respGh = respRes.body.tools.find((t) => t.type === 'namespace' && t.name === 'mcp__codex_apps__github')
  assert.ok(
    respGh?.tools?.some((t) => t.name === 'op_259'),
    'OpenAI Responses tool_choice target must survive over-budget eviction',
  )

  // 2. Anthropic: force tail tool `{ type: 'tool', name: 'mcp__codex_apps__tail_199' }` under tight budget
  const anthTools = [
    {
      name: 'Bash',
      description: 'Run shell ' + 'B'.repeat(2400),
      input_schema: { type: 'object', properties: { command: { type: 'string' } }, required: ['command'] },
    },
    ...Array.from({ length: 200 }, (_, i) => ({
      name: `mcp__codex_apps__tail_${String(i).padStart(3, '0')}`,
      description: `Anthropic connector tool ${i} ` + 'X'.repeat(600),
      input_schema: {
        type: 'object',
        properties: { q: { type: 'string', description: 'Query ' + 'Q'.repeat(120) } },
        required: ['q'],
      },
    })),
  ]
  const anthRes = applyAntigravityToolBudget(
    'anthropic',
    {
      model: 'claude-sonnet-4-5',
      messages: [{ role: 'user', content: 'force anthropic tail' }],
      tool_choice: { type: 'tool', name: 'mcp__codex_apps__tail_199' },
      tools: anthTools,
    },
    { budgetBytes: 6144 },
  )
  assert.equal(anthRes.changed, true)
  const anthForced = anthRes.body.tools.find((t) => t.name === 'mcp__codex_apps__tail_199')
  assert.ok(anthForced, 'Anthropic tool_choice target must survive over-budget eviction')
  assert.deepEqual(anthForced.input_schema.required, ['q'])

  // 3. OpenAI Chat: force tail tool under tight budget
  const chatTools = [
    {
      type: 'function',
      function: {
        name: 'exec_command',
        description: 'Run ' + 'E'.repeat(2400),
        parameters: { type: 'object', properties: { cmd: { type: 'string' } }, required: ['cmd'] },
      },
    },
    ...Array.from({ length: 200 }, (_, i) => ({
      type: 'function',
      function: {
        name: `mcp__codex_apps__chat_${String(i).padStart(3, '0')}`,
        description: 'Chat connector ' + 'C'.repeat(600),
        parameters: { type: 'object', properties: { id: { type: 'string' } }, required: ['id'] },
      },
    })),
  ]
  const chatRes = applyAntigravityToolBudget(
    'openai-chat',
    {
      model: 'gemini-4-neon-xhigh',
      messages: [{ role: 'user', content: 'force chat tail' }],
      tool_choice: { type: 'function', function: { name: 'mcp__codex_apps__chat_199' } },
      tools: chatTools,
    },
    { budgetBytes: 6144 },
  )
  assert.ok(
    chatRes.body.tools.some((t) => t.function?.name === 'mcp__codex_apps__chat_199'),
    'OpenAI Chat tool_choice target must survive over-budget eviction',
  )

  // 4. Gemini: force tail tool via allowedFunctionNames under tight budget
  const gemRes = applyAntigravityToolBudget(
    'gemini',
    {
      contents: [{ role: 'user', parts: [{ text: 'force gemini tail' }] }],
      toolConfig: { functionCallingConfig: { mode: 'ANY', allowedFunctionNames: ['mcp__codex_apps__gem_199'] } },
      tools: [
        {
          functionDeclarations: [
            {
              name: 'exec_command',
              description: 'Run ' + 'E'.repeat(2400),
              parameters: { type: 'object', properties: {} },
            },
            ...Array.from({ length: 200 }, (_, i) => ({
              name: `mcp__codex_apps__gem_${String(i).padStart(3, '0')}`,
              description: 'Gem connector ' + 'G'.repeat(600),
              parameters: { type: 'object', properties: { k: { type: 'string' } }, required: ['k'] },
            })),
          ],
        },
      ],
    },
    { budgetBytes: 6144 },
  )
  assert.ok(
    gemRes.body.tools[0].functionDeclarations.some((d) => d.name === 'mcp__codex_apps__gem_199'),
    'Gemini allowedFunctionNames target must survive over-budget eviction',
  )

  // 5. Even when a forced tool's own schema alone exceeds budgetBytes, keepPriority===0 MUST force-keep it
  const hugeForcedProps = {}
  for (let i = 0; i < 160; i += 1) {
    hugeForcedProps[`field_${String(i).padStart(3, '0')}`] = { type: 'string', enum: ['alpha', 'beta', 'gamma'] }
  }
  const hugeForcedRes = applyAntigravityToolBudget(
    'openai-responses',
    {
      model: 'gemini-4-neon-xhigh',
      input: [{ role: 'user', content: 'force huge tool' }],
      tool_choice: { type: 'function', name: 'mcp__codex_apps__huge_forced' },
      tools: [
        {
          type: 'function',
          name: 'mcp__codex_apps__huge_forced',
          description: 'Forced huge schema tool',
          parameters: { type: 'object', properties: hugeForcedProps, required: ['field_000'] },
        },
        {
          type: 'function',
          name: 'exec_command',
          description: 'Run command',
          parameters: { type: 'object', properties: { cmd: { type: 'string' } }, required: ['cmd'] },
        },
      ],
    },
    { budgetBytes: 4096 },
  )
  assert.ok(
    hugeForcedRes.body.tools.some((t) => t.name === 'mcp__codex_apps__huge_forced'),
    'forced tool_choice target exceeding budgetBytes alone must still be kept',
  )
})

test('supports emoji surrogate-safe truncation, extreme core-only overflow, and env kill-switch', () => {
  const anthropicTools = [
    {
      name: 'Bash',
      description: 'Execute shell command',
      input_schema: { type: 'object', properties: { command: { type: 'string' } }, required: ['command'] },
    },
    ...Array.from({ length: 120 }, (_, i) => ({
      name: `mcp__plugin_${String(i).padStart(3, '0')}`,
      description: `Plugin ${i} ` + '🚀'.repeat(400),
      input_schema: {
        type: 'object',
        properties: { arg: { type: 'string', description: 'Doc ' + 'x'.repeat(200) } },
        required: ['arg'],
      },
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
  for (const t of aRes.body.tools) {
    assert.equal(t.description.isWellFormed(), true)
  }

  // Extreme core-only overflow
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
  const coreRes = applyAntigravityToolBudget('openai-responses', {
    model: 'gemini-4-neon-xhigh',
    input: [{ role: 'user', content: 'run' }],
    tools: bigCore,
  })
  assert.equal(coreRes.changed, true)
  assert.equal(coreRes.body.tools[0].name, 'exec_command')
  assert.deepEqual(coreRes.body.tools[0].parameters.required, ['cmd'])
  assert.ok(coreRes.stats.final_est_mcp_bytes <= DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES)
  assert.equal(applyAntigravityToolBudget('openai-responses', coreRes.body).changed, false)

  // Kill switch
  const prev = process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED
  process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED = '0'
  try {
    const body = { model: 'gemini-4-neon-xhigh', input: [{ role: 'user', content: 'hi' }], tools: bigCore }
    const disabled = applyAntigravityToolBudget('openai-responses', body)
    assert.equal(disabled.changed, false)
    assert.equal(disabled.body, body)
  } finally {
    if (prev === undefined) delete process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED
    else process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED = prev
  }
})

test('cleanMcpToolNameForMatch strips session-scoped 8-hex prefix without mis-stripping genuine hex-prefixed tools like deadbeef_x', () => {
  const known = new Set(['exec_command', 'deadbeef_x', 'x'])
  assert.equal(cleanMcpToolNameForMatch('mcp_crag_29a35362_exec_command', known), 'exec_command')
  assert.equal(cleanMcpToolNameForMatch('mcp_crag_29a35362_deadbeef_x', known), 'deadbeef_x')
  assert.equal(cleanMcpToolNameForMatch('mcp_crag_29a35362_x', known), 'x')
  // Session-1 9-char prefix on `deadbeef_x` MUST stay `deadbeef_x`, never mis-stripped to `x`
  assert.equal(cleanMcpToolNameForMatch('mcp_crag_deadbeef_x', known), 'deadbeef_x')
  // Without knownNames, safe fallback strips only static 9-char prefix
  assert.equal(cleanMcpToolNameForMatch('mcp_crag_deadbeef_x'), 'deadbeef_x')

  // End-to-end history pairing through canonicalizeInboundForAntigravity (Gemini protocol)
  const canon = canonicalizeInboundForAntigravity('gemini', {
    tools: [
      {
        functionDeclarations: [
          { name: 'exec_command', description: 'Run cmd', parameters: { type: 'object', properties: {} } },
          { name: 'deadbeef_x', description: 'Hex tool', parameters: { type: 'object', properties: {} } },
          { name: 'x', description: 'Short tool', parameters: { type: 'object', properties: {} } },
        ],
      },
    ],
    contents: [
      { role: 'user', parts: [{ text: 'go' }] },
      {
        role: 'model',
        parts: [
          { functionCall: { name: 'mcp_crag_29a35362_exec_command', args: {} } },
          { functionCall: { name: 'mcp_crag_deadbeef_x', args: {} } },
        ],
      },
      {
        role: 'user',
        parts: [
          { functionResponse: { name: 'exec_command', response: { result: 'ok1' } } },
          { functionResponse: { name: 'deadbeef_x', response: { result: 'ok2' } } },
        ],
      },
    ],
  })
  // Both tool calls must pair cleanly (not degraded into synthetic orphan notes)
  const userToolParts = canon.body.contents[2].parts
  assert.equal(userToolParts.filter((p) => p.functionResponse).length, 2)
  assert.equal(userToolParts[0].functionResponse.name, 'exec_command')
  assert.equal(userToolParts[1].functionResponse.name, 'deadbeef_x')
})
