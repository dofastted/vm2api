/**
 * routing.compatibility.blocked_clients — one switch per known third-party client.
 *
 * Some clients drive the official Claude Code CLI (Agent SDK) and append their own
 * agent prompt to its system, so they pass every Claude Code family check. That used
 * to reach the upstream as-is and come back 400 "Third-party apps now draw from your
 * extra usage", because system relocation was gated on `!officialTraffic`. It is not
 * anymore: relocation keys on the content of `system` (`hasForeignSystemBlock`,
 * 78223cdf1), so such a request now has its appended block moved to the first user
 * turn and is served normally.
 *
 * So a switch here is not the fix for that 400 — it is the operator saying they do
 * not want to carry this client's traffic even though it would now be served. It
 * rejects at the gate, before any account is picked and before relocation, which
 * means turning one on gives up a request that would otherwise succeed. Independent
 * of claude_code_only. Every switch defaults off.
 *
 * Detection reads only what the client itself writes: its own `system` prompt and
 * tool names. Conversation messages are never inspected, so a user who merely
 * mentions a client by name is not blocked.
 */
import { makeError, ErrorType, ErrorCode } from '../core/errors.mjs'
import { eachSystemText } from './crs-persona.mjs'

// OpenClaw (github.com/openclaw/openclaw) as captured 2026-11-20 via claude-cli 2.1.281.
const OPENCLAW_SYSTEM_MARKERS = [
  /\brunning inside OpenClaw\b/i,
  /^## OpenClaw Control\b/m,
  /"schema"\s*:\s*"openclaw\.inbound_meta\./,
  /\bdocs\.openclaw\.ai\b/i,
]
const OPENCLAW_TOOL_PREFIX = 'mcp__openclaw__'

// T3 Code uses the Claude Code harness and adds these application-owned markers.
// Keep the signatures specific: merely discussing T3 Code must not match.
const T3_CODE_SYSTEM_MARKERS = [
  /<runtime_info>\s*In case you're asked:\s*you are running in T3 Code through the Claude Code harness\./i,
  /^## T3 Code orchestration\s*$/m,
]
const T3_CODE_TOOL_PREFIX = 'mcp__t3-code__'

export const BLOCKABLE_CLIENTS = Object.freeze([
  Object.freeze({
    id: 'openclaw',
    label: 'OpenClaw',
    systemMarkers: OPENCLAW_SYSTEM_MARKERS,
    toolPrefixes: [OPENCLAW_TOOL_PREFIX],
  }),
  Object.freeze({
    id: 't3_code',
    label: 'T3 Code',
    systemMarkers: T3_CODE_SYSTEM_MARKERS,
    toolPrefixes: [T3_CODE_TOOL_PREFIX],
  }),
])

const CLIENT_IDS = new Set(BLOCKABLE_CLIENTS.map((client) => client.id))

export function isBlockableClientId(id) {
  return CLIENT_IDS.has(id)
}

/** Ids whose switch is on. Unknown ids and non-true values are ignored. */
export function blockedClientsFromRouting(routing) {
  const map = routing?.compatibility?.blocked_clients
  if (!map || typeof map !== 'object' || Array.isArray(map)) return []
  return BLOCKABLE_CLIENTS.filter((client) => map[client.id] === true).map((client) => client.id)
}

/** The client's own system prompt and tool declarations, and nothing a user can author.
 *
 * Read Anthropic `system` and Gemini `systemInstruction`, plus declared tool names.
 * Caller-authored conversation content remains out of detection so a user merely
 * mentioning a client cannot trigger the gate.
 */
function systemTexts(body) {
  const out = [...eachSystemText(body?.system)]
  // Gemini clients carry the same system prompt as `systemInstruction.parts[].text`.
  // Read only that explicit system field; ordinary `contents` remain user-authored.
  const visit = (value) => {
    if (!value || typeof value !== 'object') return
    if (Array.isArray(value)) {
      for (const item of value) visit(item)
      return
    }
    if (typeof value.text === 'string') out.push(value.text)
    for (const [key, child] of Object.entries(value)) {
      if (key !== 'text') visit(child)
    }
  }
  visit(body?.systemInstruction ?? body?.system_instruction)
  return out
}

function toolNames(body) {
  const tools = Array.isArray(body?.tools) ? body.tools : []
  const names = []
  for (const tool of tools) {
    const direct = tool?.name ?? tool?.function?.name
    if (typeof direct === 'string') names.push(direct)
    for (const key of ['functionDeclarations', 'function_declarations']) {
      const declarations = tool?.[key]
      if (!Array.isArray(declarations)) continue
      for (const declaration of declarations) {
        if (typeof declaration?.name === 'string') names.push(declaration.name)
      }
    }
  }
  return names
}

function findBlockableClient(body, clients) {
  if (!body || typeof body !== 'object') return null
  const texts = systemTexts(body)
  const names = toolNames(body)
  for (const client of clients) {
    if (names.some((name) => client.toolPrefixes.some((prefix) => name.startsWith(prefix)))) return client
    if (texts.some((text) => client.systemMarkers.some((re) => re.test(text)))) return client
  }
  return null
}

/** The known client this request comes from, or null. */
export function detectBlockableClient(body = {}) {
  return findBlockableClient(body, BLOCKABLE_CLIENTS)
}

/** The blocked client this request comes from under the current routing, or null. */
export function blockedClientFor(body, routing) {
  const on = blockedClientsFromRouting(routing)
  if (!on.length) return null
  // A disabled signature must not mask a different client whose switch is on.
  return findBlockableClient(
    body,
    BLOCKABLE_CLIENTS.filter((client) => on.includes(client.id)),
  )
}

export function blockedClientError(client) {
  return makeError({
    type: ErrorType.PERMISSION,
    code: ErrorCode.CLIENT_BLOCKED,
    message: `当前不支持 ${client.label} 客户端调用 Claude 模型。`,
    details: { client: client.id },
    status: 403,
  })
}
