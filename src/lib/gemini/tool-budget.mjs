/**
 * Antigravity (CRAGGemini / agy) MCP tool byte-budget governance.
 *
 * Background:
 * - When CRAGGemini's `CustomizationBudget` hook is skipped on newer `agy` binaries
 *   (>= 1.5.20), `agy` falls back to its default `customizationTokenBudget` (20000)
 *   and evicts larger client tools first when the MCP tool catalog exceeds ~60-64 KiB,
 *   silently dropping core tools such as Codex's `exec_command` (~2.7 KB).
 * - This module provides a deterministic control-plane safeguard until the closed-source
 *   CRAGGemini hook is ported to `agy >= 1.5.20`.
 *
 * Design invariants:
 * - Zero-diff fast path: requests already within budget are returned reference-identically.
 * - Pure, deterministic, and strictly idempotent (`f(f(x)) === f(x)`).
 * - Never mutates caller objects or arrays in place; never renames tools; never drops
 *   tools solely based on name length (session-1 9-char prefixes accept 47-55 char names).
 * - Compaction eligibility depends strictly on static `baseTier`, NEVER on conversation
 *   history or `tool_choice`, so appending tool calls across turns keeps `tools` byte-stable
 *   for prompt caching. History and `tool_choice` only govern Phase 4 eviction priority.
 */

export const DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES = 48 * 1024 // 49,152 B (safe margin below ~64 KiB agy cliff)
export const PER_FUNCTION_MCP_OVERHEAD_BYTES = 96

const MIN_BUDGET_BYTES = 4 * 1024
const MAX_BUDGET_BYTES = 512 * 1024

const COMPACT_PASS1_DESC_CHARS = 160
const COMPACT_PASS1_NS_DESC_CHARS = 80
const COMPACT_PASS2_DESC_CHARS = 64
const COMPACT_PASS2_NS_DESC_CHARS = 48
const COMPACT_CORE_DESC_CHARS = 320

function isPlainObj(v) {
  return Boolean(v && typeof v === 'object' && !Array.isArray(v))
}

function jsonBytes(val) {
  return Buffer.byteLength(JSON.stringify(val), 'utf8')
}

function parseBoolEnv(raw, defaultValue = true) {
  if (raw === undefined || raw === null || raw === '') return defaultValue
  const lower = String(raw).trim().toLowerCase()
  if (lower === '0' || lower === 'false' || lower === 'off' || lower === 'no') return false
  if (lower === '1' || lower === 'true' || lower === 'on' || lower === 'yes') return true
  return defaultValue
}

function parseIntEnv(raw, defaultValue, min, max) {
  if (raw === undefined || raw === null || raw === '') return defaultValue
  const n = Number.parseInt(String(raw).trim(), 10)
  if (!Number.isFinite(n)) return defaultValue
  if (n < min) return min
  if (n > max) return max
  return n
}

export function resolveAntigravityToolBudgetOptions(overrides = null) {
  const enabled =
    typeof overrides?.enabled === 'boolean'
      ? overrides.enabled
      : parseBoolEnv(process.env.VM2API_GEMINI_TOOL_BUDGET_ENABLED, true)
  const budgetBytes =
    Number.isInteger(overrides?.budgetBytes) && overrides.budgetBytes >= MIN_BUDGET_BYTES
      ? Math.min(MAX_BUDGET_BYTES, overrides.budgetBytes)
      : parseIntEnv(
          process.env.VM2API_GEMINI_TOOL_BUDGET_BYTES,
          DEFAULT_AGY_MCP_TOOL_BUDGET_BYTES,
          MIN_BUDGET_BYTES,
          MAX_BUDGET_BYTES,
        )
  return { enabled, budgetBytes }
}

/**
 * Truncates text safely on UTF-16 code-unit boundaries without splitting surrogate pairs.
 */
function safeTruncateText(raw, maxChars) {
  if (typeof raw !== 'string') return raw
  const collapsed = raw.replace(/\s+/g, ' ').trim()
  if (collapsed.length <= maxChars) return collapsed
  if (maxChars <= 1) return collapsed.slice(0, Math.max(0, maxChars))
  let end = maxChars - 1
  const code = collapsed.charCodeAt(end - 1)
  if (code >= 0xd800 && code <= 0xdbff) end -= 1
  return `${collapsed.slice(0, Math.max(0, end)).trimEnd()}…`
}

/**
 * Recursively strips non-structural verbose text fields (`description`, `title`, `examples`, `$comment`)
 * from a JSON Schema while strictly preserving all structural validation keys
 * (`type`, `properties`, `required`, `enum`, `items`, `anyOf`, `oneOf`, `allOf`, `additionalProperties`, etc.).
 */
function stripVerboseSchemaDocs(schema) {
  if (!isPlainObj(schema)) return schema
  let changed = false
  const out = {}
  for (const [k, v] of Object.entries(schema)) {
    if (k === 'description' || k === 'title' || k === 'examples' || k === '$comment') {
      changed = true
      continue
    }
    if (k === 'properties' && isPlainObj(v)) {
      let propsChanged = false
      const nextProps = {}
      for (const [pk, pv] of Object.entries(v)) {
        const nextPv = stripVerboseSchemaDocs(pv)
        if (nextPv !== pv) propsChanged = true
        nextProps[pk] = nextPv
      }
      out[k] = propsChanged ? nextProps : v
      if (propsChanged) changed = true
      continue
    }
    if (k === 'items') {
      if (Array.isArray(v)) {
        let arrChanged = false
        const nextArr = v.map((el) => {
          const nextEl = stripVerboseSchemaDocs(el)
          if (nextEl !== el) arrChanged = true
          return nextEl
        })
        out[k] = arrChanged ? nextArr : v
        if (arrChanged) changed = true
      } else if (isPlainObj(v)) {
        const nextV = stripVerboseSchemaDocs(v)
        out[k] = nextV
        if (nextV !== v) changed = true
      } else {
        out[k] = v
      }
      continue
    }
    if (k === 'anyOf' || k === 'oneOf' || k === 'allOf' || k === 'prefixItems') {
      if (Array.isArray(v)) {
        let arrChanged = false
        const nextArr = v.map((el) => {
          const nextEl = stripVerboseSchemaDocs(el)
          if (nextEl !== el) arrChanged = true
          return nextEl
        })
        out[k] = arrChanged ? nextArr : v
        if (arrChanged) changed = true
      } else {
        out[k] = v
      }
      continue
    }
    if ((k === 'additionalProperties' || k === '$defs' || k === 'definitions') && isPlainObj(v)) {
      if (k === '$defs' || k === 'definitions') {
        let defsChanged = false
        const nextDefs = {}
        for (const [dk, dv] of Object.entries(v)) {
          const nextDv = stripVerboseSchemaDocs(dv)
          if (nextDv !== dv) defsChanged = true
          nextDefs[dk] = nextDv
        }
        out[k] = defsChanged ? nextDefs : v
        if (defsChanged) changed = true
      } else {
        const nextV = stripVerboseSchemaDocs(v)
        out[k] = nextV
        if (nextV !== v) changed = true
      }
      continue
    }
    out[k] = v
  }
  return changed ? out : schema
}

function makeToolKey(ns, name) {
  const cleanNs = typeof ns === 'string' && ns && ns !== 'functions' ? ns.trim() : ''
  const cleanName = typeof name === 'string' ? name.trim() : ''
  return JSON.stringify([cleanNs, cleanName])
}

function collectPinnedToolKeys(protocol, body) {
  const forced = new Set()
  const history = new Set()

  const addForced = (name, ns = '') => {
    const clean = typeof name === 'string' ? name.trim() : ''
    if (!clean) return
    forced.add(makeToolKey(ns, clean))
    if (ns) forced.add(makeToolKey('', `${ns}_${clean}`))
  }
  const addHistory = (name, ns = '') => {
    const clean = typeof name === 'string' ? name.trim() : ''
    if (!clean) return
    history.add(makeToolKey(ns, clean))
    if (!ns) history.add(makeToolKey('', clean))
  }

  if (protocol === 'openai-responses') {
    const tc = body?.tool_choice
    if (isPlainObj(tc)) {
      if (tc.type === 'allowed_tools' && Array.isArray(tc.tools)) {
        for (const item of tc.tools) {
          if (!isPlainObj(item)) continue
          const ns = typeof item.namespace === 'string' ? item.namespace : ''
          const nm = item.name || item.function?.name || item.custom?.name || ''
          addForced(nm, ns)
        }
      } else {
        const ns = typeof tc.namespace === 'string' ? tc.namespace : ''
        const nm = tc.name || tc.function?.name || tc.custom?.name || ''
        addForced(nm, ns)
      }
    }
    if (Array.isArray(body?.input)) {
      for (const item of body.input) {
        if (!isPlainObj(item)) continue
        if (item.type === 'function_call' || item.type === 'custom_tool_call') {
          const ns = typeof item.namespace === 'string' ? item.namespace : ''
          addHistory(item.name || item.function?.name || '', ns)
        }
      }
    }
  } else if (protocol === 'openai-chat') {
    const tc = body?.tool_choice ?? body?.function_call
    if (isPlainObj(tc)) {
      if (tc.type === 'allowed_tools') {
        const cfg = isPlainObj(tc.allowed_tools) ? tc.allowed_tools : tc
        for (const item of Array.isArray(cfg.tools) ? cfg.tools : []) {
          if (!isPlainObj(item)) continue
          addForced(item.function?.name || item.custom?.name || item.name || '')
        }
      } else {
        addForced(tc.function?.name || tc.custom?.name || tc.name || '')
      }
    }
    if (Array.isArray(body?.messages)) {
      for (const msg of body.messages) {
        if (!isPlainObj(msg)) continue
        if (Array.isArray(msg.tool_calls)) {
          for (const call of msg.tool_calls) {
            addHistory(call?.function?.name || call?.custom?.name || call?.name || '')
          }
        }
        if (isPlainObj(msg.function_call)) addHistory(msg.function_call.name || '')
        if (msg.role === 'function' && typeof msg.name === 'string') addHistory(msg.name)
      }
    }
  } else if (protocol === 'anthropic') {
    const tc = body?.tool_choice
    if (isPlainObj(tc)) {
      addForced(tc.name || tc.function?.name || '')
    }
    if (Array.isArray(body?.messages)) {
      for (const msg of body.messages) {
        if (!isPlainObj(msg) || !Array.isArray(msg.content)) continue
        for (const blk of msg.content) {
          if (isPlainObj(blk) && blk.type === 'tool_use') addHistory(blk.name || '')
        }
      }
    }
  } else if (protocol === 'gemini') {
    const cfg = body?.toolConfig || body?.tool_config
    const fcc = cfg?.functionCallingConfig || cfg?.function_calling_config
    const allowed = fcc?.allowedFunctionNames || fcc?.allowed_function_names
    if (Array.isArray(allowed)) {
      for (const nm of allowed) addForced(nm)
    }
    if (Array.isArray(body?.contents)) {
      for (const turn of body.contents) {
        if (!isPlainObj(turn) || !Array.isArray(turn.parts)) continue
        for (const part of turn.parts) {
          if (isPlainObj(part?.functionCall)) addHistory(part.functionCall.name || '')
          if (isPlainObj(part?.functionResponse)) addHistory(part.functionResponse.name || '')
        }
      }
    }
  }

  return { forced, history }
}

/**
 * Static tool class (independent of conversation history or `tool_choice`) used strictly
 * for compaction eligibility so prompt-cache prefixes stay byte-identical across turns:
 * - 0: core top-level non-MCP / built-in tools (e.g. `exec_command`, `write_stdin`, `Bash`)
 * - 1: local/core MCP tools and non-connector namespaces (e.g. `multi_agent_v1`, `mcp__codex_app`)
 * - 2: third-party connector app namespaces/tools (`mcp__codex_apps__*`)
 */
function classifyStaticBaseTier({ name, namespace, isBuiltin }) {
  if (isBuiltin) return 0
  if (namespace) {
    const nsLower = namespace.toLowerCase()
    if (nsLower.startsWith('mcp__codex_apps__') || nsLower.startsWith('mcp_codex_apps_')) return 2
    return 1
  }
  const lower = String(name || '').toLowerCase()
  if (lower.startsWith('mcp__codex_apps__') || lower.startsWith('mcp_codex_apps_')) return 2
  if (lower.startsWith('mcp__')) return 1
  return 0
}

/**
 * Eviction priority (lower number is kept first when packing into `budgetBytes`):
 * - 0: forced by `tool_choice` / `allowedFunctionNames`
 * - 1: referenced in conversation history (affects eviction order only, never compaction)
 * - 2..4: `baseTier + 2` (core > local MCP > third-party connectors)
 */
function classifyKeepPriority({ name, namespace, baseTier, forced, history }) {
  const key = makeToolKey(namespace, name)
  const wireName = namespace ? `${namespace}_${name}` : name
  const wireKey = makeToolKey('', wireName)
  if (forced.has(key) || (wireName && forced.has(wireKey))) return 0
  if (history.has(key) || (wireName && history.has(wireKey))) return 1
  return baseTier + 2
}

function compactSingleToolObject(obj, { maxDescChars, stripSchemaDocs }) {
  if (!isPlainObj(obj)) return { value: obj, descChanged: false, schemaChanged: false }
  let descChanged = false
  let schemaChanged = false
  let next = obj

  const updateDescAndSchema = (target, schemaKey) => {
    let tNext = target
    let tDescChanged = false
    let tSchemaChanged = false
    if (typeof target.description === 'string' && target.description.length > 0 && maxDescChars != null) {
      const shortened = safeTruncateText(target.description, maxDescChars)
      if (shortened !== target.description) {
        tNext = tNext === target ? { ...target, description: shortened } : { ...tNext, description: shortened }
        tDescChanged = true
      }
    }
    if (stripSchemaDocs && schemaKey && isPlainObj(target[schemaKey])) {
      const stripped = stripVerboseSchemaDocs(target[schemaKey])
      if (stripped !== target[schemaKey]) {
        tNext = tNext === target ? { ...target, [schemaKey]: stripped } : { ...tNext, [schemaKey]: stripped }
        tSchemaChanged = true
      }
    }
    return { value: tNext, descChanged: tDescChanged, schemaChanged: tSchemaChanged }
  }

  if (obj.type === 'function' && isPlainObj(obj.function)) {
    const res = updateDescAndSchema(obj.function, 'parameters')
    if (res.value !== obj.function) next = { ...obj, function: res.value }
    return { value: next, descChanged: res.descChanged, schemaChanged: res.schemaChanged }
  }
  if (obj.type === 'custom' && isPlainObj(obj.custom)) {
    const res = updateDescAndSchema(obj.custom, null)
    if (res.value !== obj.custom) next = { ...obj, custom: res.value }
    return { value: next, descChanged: res.descChanged, schemaChanged: res.schemaChanged }
  }

  const schemaKeys = ['parameters', 'input_schema', 'parametersJsonSchema']
  if (typeof obj.description === 'string' && obj.description.length > 0 && maxDescChars != null) {
    const shortened = safeTruncateText(obj.description, maxDescChars)
    if (shortened !== obj.description) {
      next = { ...next, description: shortened }
      descChanged = true
    }
  }
  if (stripSchemaDocs) {
    for (const sk of schemaKeys) {
      if (isPlainObj(next[sk])) {
        const stripped = stripVerboseSchemaDocs(next[sk])
        if (stripped !== next[sk]) {
          next = next === obj ? { ...obj, [sk]: stripped } : { ...next, [sk]: stripped }
          schemaChanged = true
        }
      }
    }
  }
  return { value: next, descChanged, schemaChanged }
}

/**
 * Extracts flat descriptor records from `body.tools` (or legacy `body.functions`),
 * preserving container structure so rebuilt output stays byte-deterministic and
 * protocol-faithful.
 */
function extractToolPlan(protocol, list, pinned) {
  const containers = []
  const items = []

  for (let topIdx = 0; topIdx < list.length; topIdx += 1) {
    const entry = list[topIdx]
    if (!isPlainObj(entry)) {
      containers.push({ kind: 'passthrough', topIdx, raw: entry, bytes: jsonBytes(entry) })
      continue
    }

    // OpenAI Responses `namespace` container
    if (protocol === 'openai-responses' && entry.type === 'namespace' && Array.isArray(entry.tools)) {
      const nsName = typeof entry.name === 'string' ? entry.name.trim() : ''
      const containerId = containers.length
      const shellClone = { ...entry, tools: [] }
      containers.push({
        kind: 'namespace',
        topIdx,
        raw: entry,
        nsName,
        shell: shellClone,
        shellBytes: jsonBytes(shellClone),
      })
      for (let childIdx = 0; childIdx < entry.tools.length; childIdx += 1) {
        const child = entry.tools[childIdx]
        if (!isPlainObj(child)) continue
        const childFn = child.type === 'function' && isPlainObj(child.function) ? child.function : null
        const childName = String(
          (childFn ? childFn.name : child.type === 'custom' ? child.name || child.custom?.name : child.name) || '',
        ).trim()
        const baseTier = classifyStaticBaseTier({ name: childName, namespace: nsName, isBuiltin: false })
        const keepPriority = classifyKeepPriority({
          name: childName,
          namespace: nsName,
          baseTier,
          forced: pinned.forced,
          history: pinned.history,
        })
        items.push({
          order: items.length,
          containerId,
          childIdx,
          name: childName,
          namespace: nsName,
          baseTier,
          keepPriority,
          isFunctionDecl: true,
          value: child,
          rawBytes: jsonBytes(child),
        })
      }
      continue
    }

    // Gemini `functionDeclarations` container
    if (protocol === 'gemini' && Array.isArray(entry.functionDeclarations)) {
      const containerId = containers.length
      const shellClone = { ...entry, functionDeclarations: [] }
      containers.push({
        kind: 'gemini_decls',
        topIdx,
        raw: entry,
        shell: shellClone,
        shellBytes: jsonBytes(shellClone),
      })
      for (let childIdx = 0; childIdx < entry.functionDeclarations.length; childIdx += 1) {
        const decl = entry.functionDeclarations[childIdx]
        if (!isPlainObj(decl)) continue
        const declName = typeof decl.name === 'string' ? decl.name.trim() : ''
        const baseTier = classifyStaticBaseTier({ name: declName, namespace: '', isBuiltin: false })
        const keepPriority = classifyKeepPriority({
          name: declName,
          namespace: '',
          baseTier,
          forced: pinned.forced,
          history: pinned.history,
        })
        items.push({
          order: items.length,
          containerId,
          childIdx,
          name: declName,
          namespace: '',
          baseTier,
          keepPriority,
          isFunctionDecl: true,
          value: decl,
          rawBytes: jsonBytes(decl),
        })
      }
      continue
    }

    // Top-level standalone tool (Responses function/custom/builtin, Chat function, Anthropic tool)
    const typeLower = typeof entry.type === 'string' ? entry.type.trim().toLowerCase() : ''
    const isBuiltin =
      (protocol === 'openai-responses' &&
        (typeLower.startsWith('web_search') ||
          typeLower === 'image_generation' ||
          typeLower === 'computer' ||
          typeLower === 'computer_use_preview' ||
          typeLower === 'local_shell' ||
          typeLower === 'shell' ||
          typeLower === 'apply_patch' ||
          typeLower === 'tool_search')) ||
      (protocol === 'openai-chat' && typeLower.startsWith('web_search')) ||
      (protocol === 'anthropic' &&
        (typeLower.startsWith('web_search') ||
          typeLower.startsWith('web_fetch') ||
          typeLower.startsWith('bash_') ||
          typeLower.startsWith('text_editor_') ||
          typeLower === 'str_replace_editor' ||
          typeLower.startsWith('memory_') ||
          typeLower.startsWith('computer_'))) ||
      (protocol === 'gemini' && !Array.isArray(entry.functionDeclarations))

    const name =
      typeLower === 'function' && isPlainObj(entry.function)
        ? String(entry.function.name || '').trim()
        : typeLower === 'custom' && isPlainObj(entry.custom)
          ? String(entry.custom.name || entry.name || '').trim()
          : String(entry.name || '').trim()

    const containerId = containers.length
    containers.push({ kind: 'standalone', topIdx, raw: entry, shellBytes: 0 })
    const baseTier = classifyStaticBaseTier({ name, namespace: '', isBuiltin })
    const keepPriority = classifyKeepPriority({
      name,
      namespace: '',
      baseTier,
      forced: pinned.forced,
      history: pinned.history,
    })
    items.push({
      order: items.length,
      containerId,
      childIdx: 0,
      name,
      namespace: '',
      baseTier,
      keepPriority,
      isFunctionDecl: !isBuiltin && Boolean(name),
      value: entry,
      rawBytes: jsonBytes(entry),
    })
  }

  return { containers, items }
}

function estimatePlanBytes(containers, activeItems) {
  let total = 2 // outer JSON array `[]`
  const usedContainers = new Set()
  for (const c of containers) {
    if (c.kind === 'passthrough') total += c.bytes + 1
  }
  for (const it of activeItems) {
    if (!usedContainers.has(it.containerId)) {
      usedContainers.add(it.containerId)
      const c = containers[it.containerId]
      if (c && c.shellBytes) total += c.shellBytes + 1
    }
    total += it.rawBytes + 1 + (it.isFunctionDecl ? PER_FUNCTION_MCP_OVERHEAD_BYTES : 0)
  }
  return total
}

function rebuildToolList(containers, keptItems) {
  const byContainer = new Map()
  for (const it of keptItems) {
    if (!byContainer.has(it.containerId)) byContainer.set(it.containerId, [])
    byContainer.get(it.containerId).push(it)
  }
  const out = []
  for (let cid = 0; cid < containers.length; cid += 1) {
    const c = containers[cid]
    if (c.kind === 'passthrough') {
      out.push(c.raw)
      continue
    }
    const group = byContainer.get(cid)
    if (!group || !group.length) continue
    group.sort((a, b) => a.childIdx - b.childIdx)
    if (c.kind === 'standalone') {
      out.push(group[0].value)
    } else if (c.kind === 'namespace') {
      out.push({ ...c.shell, tools: group.map((it) => it.value) })
    } else if (c.kind === 'gemini_decls') {
      out.push({ ...c.shell, functionDeclarations: group.map((it) => it.value) })
    }
  }
  return out
}

function governToolArray(protocol, list, pinned, { budgetBytes }) {
  const { containers, items } = extractToolPlan(protocol, list, pinned)
  if (!items.length) return { value: list, changed: false, stats: null }

  const originalFunctions = items.length
  const originalRawBytes = jsonBytes(list)
  const originalEstBytes = estimatePlanBytes(containers, items)

  // Fast path: already fits budget — zero modification.
  if (originalEstBytes <= budgetBytes) {
    return { value: list, changed: false, stats: null }
  }

  let active = items.slice()
  let droppedOverBudget = 0
  let compactedDescriptions = 0
  let strippedSchemaDescriptions = 0

  const compactNamespaceShells = (maxNsDescChars) => {
    for (const c of containers) {
      if (c.kind !== 'namespace') continue
      if (typeof c.shell.description === 'string' && c.shell.description.length > maxNsDescChars) {
        const shortened = safeTruncateText(c.shell.description, maxNsDescChars)
        if (shortened !== c.shell.description) {
          c.shell = { ...c.shell, description: shortened }
          c.shellBytes = jsonBytes(c.shell)
          compactedDescriptions += 1
        }
      }
    }
  }

  // Compaction strictly uses static `baseTier` (never `keepPriority` / history / `tool_choice`)
  // so calling a tool in turn N never expands its declaration in turn N+1.
  const applyCompactPass = (minBaseTier, { maxDescChars, stripSchemaDocs }) => {
    for (const it of active) {
      if (it.baseTier < minBaseTier || !it.isFunctionDecl) continue
      const res = compactSingleToolObject(it.value, { maxDescChars, stripSchemaDocs })
      if (res.value !== it.value) {
        it.value = res.value
        it.rawBytes = jsonBytes(res.value)
        if (res.descChanged) compactedDescriptions += 1
        if (res.schemaChanged) strippedSchemaDescriptions += 1
      }
    }
  }

  // Phase 1A: gently compact descriptions of MCP / plugin tools (`baseTier >= 1`)
  if (estimatePlanBytes(containers, active) > budgetBytes) {
    compactNamespaceShells(COMPACT_PASS1_NS_DESC_CHARS)
    applyCompactPass(1, { maxDescChars: COMPACT_PASS1_DESC_CHARS, stripSchemaDocs: false })
  }

  // Phase 1B: aggressively compact descriptions & verbose schema docs of MCP / plugin tools (`baseTier >= 1`)
  if (estimatePlanBytes(containers, active) > budgetBytes) {
    compactNamespaceShells(COMPACT_PASS2_NS_DESC_CHARS)
    applyCompactPass(1, { maxDescChars: COMPACT_PASS2_DESC_CHARS, stripSchemaDocs: true })
  }

  // Phase 2: only if static core tools (`baseTier === 0`) alone exceed 85% of budget, compact core descriptions gently
  const coreItems = active.filter((it) => it.baseTier === 0)
  if (
    estimatePlanBytes(containers, active) > budgetBytes &&
    estimatePlanBytes(containers, coreItems) > budgetBytes * 0.85
  ) {
    applyCompactPass(0, { maxDescChars: COMPACT_CORE_DESC_CHARS, stripSchemaDocs: false })
    if (estimatePlanBytes(containers, active) > budgetBytes && estimatePlanBytes(containers, coreItems) > budgetBytes) {
      applyCompactPass(0, { maxDescChars: COMPACT_PASS1_DESC_CHARS, stripSchemaDocs: true })
    }
  }

  // Phase 3: deterministic priority-first packing into `budgetBytes`
  // (`tool_choice` forced > history > core > local MCP > app connectors)
  if (estimatePlanBytes(containers, active) > budgetBytes) {
    const ranked = active
      .slice()
      .sort((a, b) => (a.keepPriority !== b.keepPriority ? a.keepPriority - b.keepPriority : a.order - b.order))
    let usedBytes = 2
    for (const c of containers) {
      if (c.kind === 'passthrough') usedBytes += c.bytes + 1
    }
    const usedContainers = new Set()
    const packed = []

    for (const it of ranked) {
      const container = containers[it.containerId]
      const shellDelta = !usedContainers.has(it.containerId) && container?.shellBytes ? container.shellBytes + 1 : 0
      const itemDelta = it.rawBytes + 1 + (it.isFunctionDecl ? PER_FUNCTION_MCP_OVERHEAD_BYTES : 0)
      const totalDelta = shellDelta + itemDelta

      // Always keep `keepPriority === 0` (`tool_choice` forced targets); keep everything else while within budget.
      if (it.keepPriority === 0 || usedBytes + totalDelta <= budgetBytes) {
        usedContainers.add(it.containerId)
        usedBytes += totalDelta
        packed.push(it)
      } else {
        droppedOverBudget += 1
      }
    }

    packed.sort((a, b) => a.order - b.order)
    active = packed
  }

  const mutated = droppedOverBudget > 0 || compactedDescriptions > 0 || strippedSchemaDescriptions > 0
  if (!mutated) return { value: list, changed: false, stats: null }

  const rebuilt = rebuildToolList(containers, active)
  const finalRawBytes = jsonBytes(rebuilt)
  const finalEstBytes = estimatePlanBytes(containers, active)
  return {
    value: rebuilt,
    changed: true,
    stats: {
      original_functions: originalFunctions,
      kept_functions: active.length,
      dropped_over_budget: droppedOverBudget,
      compacted_descriptions: compactedDescriptions,
      stripped_schema_descriptions: strippedSchemaDescriptions,
      original_bytes: originalRawBytes,
      final_bytes: finalRawBytes,
      final_est_mcp_bytes: finalEstBytes,
      budget_bytes: budgetBytes,
    },
  }
}

/**
 * Applies Antigravity MCP tool byte-budget governance to a canonicalized request body.
 * Returns `{ body, changed, stats }` without mutating caller inputs.
 */
export function applyAntigravityToolBudget(protocol, body, options = null) {
  if (!isPlainObj(body)) return { body, changed: false, stats: null }
  const cfg = resolveAntigravityToolBudgetOptions(options)
  if (!cfg.enabled) return { body, changed: false, stats: null }

  const hasTools = Array.isArray(body.tools) && body.tools.length > 0
  const hasLegacyFns = protocol === 'openai-chat' && Array.isArray(body.functions) && body.functions.length > 0
  if (!hasTools && !hasLegacyFns) return { body, changed: false, stats: null }

  const pinned = collectPinnedToolKeys(protocol, body)

  if (hasTools) {
    const res = governToolArray(protocol, body.tools, pinned, cfg)
    if (!res.changed) return { body, changed: false, stats: null }
    const nextBody = { ...body }
    if (res.value.length > 0) {
      nextBody.tools = res.value
    } else {
      delete nextBody.tools
      if (
        nextBody.tool_choice === 'auto' ||
        nextBody.tool_choice === 'none' ||
        (isPlainObj(nextBody.tool_choice) &&
          (nextBody.tool_choice.type === 'auto' || nextBody.tool_choice.type === 'none'))
      ) {
        delete nextBody.tool_choice
      }
    }
    return { body: nextBody, changed: true, stats: res.stats }
  }

  const res = governToolArray(protocol, body.functions, pinned, cfg)
  if (!res.changed) return { body, changed: false, stats: null }
  const nextBody = { ...body }
  if (res.value.length > 0) {
    nextBody.functions = res.value
  } else {
    delete nextBody.functions
    if (nextBody.function_call === 'auto' || nextBody.function_call === 'none') delete nextBody.function_call
  }
  return { body: nextBody, changed: true, stats: res.stats }
}
