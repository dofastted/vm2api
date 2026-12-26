/**
 * 思考指纹库解析与合并（纯逻辑，不依赖浏览器 API，可直接单测）。
 * 与后端 vm2-core / gateway-sanitize 保持同一上限与字符校验契约。
 */

export const MAX_THINKING_SIGNATURES = 2048
export const MAX_THINKING_SIGNATURE_CHARS = 32_768

const WHITESPACE_RE = /[\s\p{White_Space}]/u

export function isValidThinkingSignature(raw: string): boolean {
  if (
    raw.length === 0 ||
    raw.length > MAX_THINKING_SIGNATURE_CHARS ||
    WHITESPACE_RE.test(raw)
  ) {
    return false
  }
  for (let i = 0; i < raw.length; i += 1) {
    const code = raw.charCodeAt(i)
    if (code <= 0x1f || code === 0x7f) return false
  }
  return true
}

export type ParseJsonResult =
  | { ok: true; signatures: string[]; ignored: number }
  | { ok: false; error: string }

export type ParseTextResult =
  | {
      ok: true
      signatures: string[]
      source: 'json' | 'sse' | 'field' | 'raw'
    }
  | { ok: false; error: string }

export type MergeSignaturesResult = {
  next: string[]
  added: number
  duplicates: number
  truncated: number
}

const SIG_FIELD_KEYS = [
  'signature',
  'thinking_signature',
  'fingerprint',
] as const

const SIG_LIST_KEYS = [
  'signatures',
  'fingerprints',
  'pool',
  'thinking_signatures',
] as const

const CONTAINER_KEYS = [
  'anthropic',
  'thinking_signature_pool',
  'thinking_block',
  'thinking_blocks',
  'reasoning_details',
  'blocks',
  'choices',
  'request',
  'response',
  'body',
  'payload',
  'output',
  'result',
  'message',
  'turns',
  'items',
  'entries',
  'records',
  'list',
  'messages',
  'content',
  'content_block',
  'delta',
  'data',
] as const

const STRING_LIST_CONTAINER_KEYS = new Set<string>([
  'items',
  'entries',
  'records',
  'list',
  'data',
])

const BARE_PLACEHOLDER_WORDS = new Set([
  'null',
  'undefined',
  'nan',
  'true',
  'false',
  'none',
  'empty',
  'invalid',
  'missing',
  'n/a',
  'na',
])

const NON_THINKING_BLOCK_TYPES = new Set([
  'error',
  'redacted_thinking',
  'reasoning.encrypted',
  'image',
  'document',
  'tool_use',
  'tool_result',
])

type ListMode = 'none' | 'generic' | 'explicit'

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isPlaceholderWord(value: string): boolean {
  return BARE_PLACEHOLDER_WORDS.has(value.toLowerCase())
}

function isErrorOnlyEnvelope(node: Record<string, unknown>): boolean {
  if (
    typeof node.type === 'string' &&
    node.type.trim().toLowerCase() === 'error'
  ) {
    return true
  }
  if (!('error' in node) || node.error === null || node.error === undefined) {
    return false
  }
  for (const key of SIG_LIST_KEYS) {
    if (key in node) return false
  }
  for (const key of CONTAINER_KEYS) {
    if (!STRING_LIST_CONTAINER_KEYS.has(key) && key in node) {
      return false
    }
  }
  return true
}

function isSimpleExplicitValueWrapper(node: Record<string, unknown>): boolean {
  if (typeof node.value !== 'string') return false
  if ('name' in node || 'key' in node) return false
  for (const key of SIG_FIELD_KEYS) {
    if (key in node) return false
  }
  for (const key of SIG_LIST_KEYS) {
    if (key in node) return false
  }
  for (const key of CONTAINER_KEYS) {
    if (key in node) return false
  }
  return true
}

function collectFromJson(
  node: unknown,
  listMode: ListMode,
  out: string[],
  seen: Set<string>,
  stats: { ignored: number }
): void {
  if (typeof node === 'string') {
    if (listMode === 'none') return
    const trimmed = node.trim()
    if (
      isValidThinkingSignature(trimmed) &&
      (listMode === 'explicit' || !isPlaceholderWord(trimmed))
    ) {
      if (!seen.has(trimmed)) {
        seen.add(trimmed)
        out.push(trimmed)
      }
    } else if (trimmed.length > 0) {
      stats.ignored += 1
    }
    return
  }

  if (Array.isArray(node)) {
    for (const item of node) {
      collectFromJson(item, listMode, out, seen, stats)
    }
    return
  }

  if (!isPlainObject(node)) {
    if (listMode !== 'none' && node !== null && node !== undefined) {
      stats.ignored += 1
    }
    return
  }

  const nodeType =
    typeof node.type === 'string' ? node.type.trim().toLowerCase() : ''
  const allowSigFields = !NON_THINKING_BLOCK_TYPES.has(nodeType)

  if (allowSigFields) {
    for (const key of SIG_FIELD_KEYS) {
      if (!(key in node)) continue
      const val = node[key]
      if (typeof val === 'string') {
        const trimmed = val.trim()
        if (isValidThinkingSignature(trimmed) && !isPlaceholderWord(trimmed)) {
          if (!seen.has(trimmed)) {
            seen.add(trimmed)
            out.push(trimmed)
          }
        } else if (trimmed.length > 0) {
          stats.ignored += 1
        }
      } else if (val !== null && val !== undefined) {
        stats.ignored += 1
      }
    }

    if (listMode === 'explicit' && isSimpleExplicitValueWrapper(node)) {
      const trimmed = (node.value as string).trim()
      if (isValidThinkingSignature(trimmed) && !isPlaceholderWord(trimmed)) {
        if (!seen.has(trimmed)) {
          seen.add(trimmed)
          out.push(trimmed)
        }
      } else if (trimmed.length > 0) {
        stats.ignored += 1
      }
    }
  }

  for (const key of SIG_LIST_KEYS) {
    if (key in node) {
      collectFromJson(node[key], 'explicit', out, seen, stats)
    }
  }

  const errorOnly = isErrorOnlyEnvelope(node)
  for (const key of CONTAINER_KEYS) {
    if (!(key in node)) continue
    const child = node[key]
    // `data` 可能是 redacted_thinking 的字符串载荷，只有数组或对象才继续递归。
    if (key === 'data' && typeof child === 'string') continue
    const childListMode: ListMode =
      !errorOnly && STRING_LIST_CONTAINER_KEYS.has(key) && Array.isArray(child)
        ? 'generic'
        : 'none'
    collectFromJson(child, childListMode, out, seen, stats)
  }
}

function parseJsonValueToSignatures(parsed: unknown): ParseJsonResult {
  const out: string[] = []
  const seen = new Set<string>()
  const stats = { ignored: 0 }
  const rootMode: ListMode =
    typeof parsed === 'string' || Array.isArray(parsed) ? 'generic' : 'none'
  collectFromJson(parsed, rootMode, out, seen, stats)
  if (!out.length) {
    return {
      ok: false,
      error: '未在 JSON 中识别到有效的思考指纹。',
    }
  }
  return { ok: true, signatures: out, ignored: stats.ignored }
}

export function parseThinkingSignatureJson(rawText: string): ParseJsonResult {
  const trimmed = rawText.trim()
  if (!trimmed) {
    return { ok: false, error: 'JSON 内容为空。' }
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(trimmed)
  } catch {
    return { ok: false, error: 'JSON 格式无效，请检查文件内容。' }
  }
  return parseJsonValueToSignatures(parsed)
}

function stripMarkdownCodeFence(text: string): string {
  const match = /^```[a-zA-Z0-9_-]*\r?\n([\s\S]*?)\r?\n```$/.exec(text)
  return match ? match[1].trim() : text
}

function extractFromSseLines(text: string): string[] {
  const lines = text.split(/\r?\n/)
  const dataLines = lines
    .map((line) => line.trim())
    .filter((line) => line.startsWith('data:'))
  if (!dataLines.length) return []

  const deltaByIndex = new Map<number, string>()
  const completed: string[] = []
  const direct: string[] = []
  const seen = new Set<string>()
  const stats = { ignored: 0 }

  const flushIndex = (idx: number) => {
    const combined = deltaByIndex.get(idx)
    if (combined !== undefined) {
      completed.push(combined)
      deltaByIndex.delete(idx)
    }
  }
  const flushAll = () => {
    for (const combined of deltaByIndex.values()) {
      completed.push(combined)
    }
    deltaByIndex.clear()
  }

  for (const line of dataLines) {
    const payload = line.slice(5).trim()
    if (!payload || payload === '[DONE]') {
      flushAll()
      continue
    }
    let parsed: unknown
    try {
      parsed = JSON.parse(payload)
    } catch {
      continue
    }
    if (isPlainObject(parsed)) {
      if (parsed.type === 'message_start' || parsed.type === 'message_stop') {
        flushAll()
      } else if (
        parsed.type === 'content_block_start' ||
        parsed.type === 'content_block_stop'
      ) {
        const idx = typeof parsed.index === 'number' ? parsed.index : 0
        flushIndex(idx)
      }
      if (
        isPlainObject(parsed.delta) &&
        parsed.delta.type === 'signature_delta' &&
        typeof parsed.delta.signature === 'string'
      ) {
        const idx = typeof parsed.index === 'number' ? parsed.index : 0
        deltaByIndex.set(
          idx,
          (deltaByIndex.get(idx) ?? '') + parsed.delta.signature
        )
        continue
      }
    }
    collectFromJson(parsed, 'none', direct, seen, stats)
  }
  flushAll()

  const out: string[] = []
  const finalSeen = new Set<string>()
  for (const combined of completed) {
    const trimmed = combined.trim()
    if (isValidThinkingSignature(trimmed) && !finalSeen.has(trimmed)) {
      finalSeen.add(trimmed)
      out.push(trimmed)
    }
  }
  for (const sig of direct) {
    if (!finalSeen.has(sig)) {
      finalSeen.add(sig)
      out.push(sig)
    }
  }
  return out
}

function extractFromFieldSnippets(text: string): string[] {
  const out: string[] = []
  const seen = new Set<string>()
  const pushCandidate = (raw: string | undefined) => {
    const candidate = (raw ?? '').trim()
    if (
      !candidate ||
      isPlaceholderWord(candidate) ||
      !isValidThinkingSignature(candidate) ||
      seen.has(candidate)
    ) {
      return
    }
    seen.add(candidate)
    out.push(candidate)
  }

  // 优先匹配严格 JSON 双引号键值（避免截断 JSON 正文里出现 signature='...' 时被一并抓取）。
  const strictJsonFieldRe =
    /(?<!\\)"(?:thinking_)?(?:signature|fingerprint)"\s*:\s*"([^"\r\n]+)"/gi
  for (const match of text.matchAll(strictJsonFieldRe)) {
    pushCandidate(match[1])
  }
  if (out.length) return out

  const quotedRe =
    /["']?(?:thinking_)?(?:signature|fingerprint)["']?\s*[:=]\s*(?:"([^"\r\n]+)"|'([^'\r\n]+)')/gi
  for (const match of text.matchAll(quotedRe)) {
    pushCandidate(match[1] ?? match[2])
  }
  if (out.length) return out

  const bareEqRe =
    /\b(?:thinking_)?(?:signature|fingerprint)\s*=\s*([^\s"',;}\]]+)/gi
  for (const match of text.matchAll(bareEqRe)) {
    pushCandidate(match[1])
  }
  const bareColonRe =
    /(?:^|[\r\n,{])\s*(?:thinking_)?(?:signature|fingerprint)\s*:\s*([^\s"',;}\]]+)/gi
  for (const match of text.matchAll(bareColonRe)) {
    pushCandidate(match[1])
  }
  return out
}

function tryParseJsonSyntax(
  text: string
): { parsed: true; value: unknown } | { parsed: false } {
  try {
    return { parsed: true, value: JSON.parse(text) }
  } catch {
    return { parsed: false }
  }
}

export function parseThinkingSignatureTextBlock(
  rawText: string
): ParseTextResult {
  const cleaned = stripMarkdownCodeFence(rawText.trim())
  if (!cleaned) {
    return {
      ok: false,
      error: '请粘贴思考指纹文本或包含 signature 的指纹块。',
    }
  }

  // 1. SSE `data: ...` 事件块（含拆分的 signature_delta）。
  const sseSigs = extractFromSseLines(cleaned)
  if (sseSigs.length) {
    return { ok: true, signatures: sseSigs, source: 'sse' }
  }

  // 2. 完整 JSON（允许复制数组项时带末尾逗号）或不带外层花括号的键值对片段。
  //    一旦语法本身是合法 JSON 对象/数组但未包含有效签名，直接报错而不再回退到正则误抓正文。
  const noTrailingComma = cleaned.replace(/,\s*$/, '').trim()
  const directJson = tryParseJsonSyntax(noTrailingComma)
  if (directJson.parsed) {
    if (typeof directJson.value === 'string') {
      const token = directJson.value.trim()
      if (
        !token.startsWith('{') &&
        !token.startsWith('[') &&
        !token.startsWith('<') &&
        !isPlaceholderWord(token) &&
        isValidThinkingSignature(token)
      ) {
        return { ok: true, signatures: [token], source: 'raw' }
      }
      return {
        ok: false,
        error:
          '未能识别有效的思考指纹块（支持原始签名、thinking JSON 块、SSE signature_delta 或 "signature": "..." 片段）。',
      }
    }
    const extracted = parseJsonValueToSignatures(directJson.value)
    return extracted.ok
      ? { ok: true, signatures: extracted.signatures, source: 'json' }
      : { ok: false, error: extracted.error }
  }

  if (!noTrailingComma.startsWith('{') && !noTrailingComma.startsWith('[')) {
    const wrappedJson = tryParseJsonSyntax(`{${noTrailingComma}}`)
    if (wrappedJson.parsed) {
      const extracted = parseJsonValueToSignatures(wrappedJson.value)
      return extracted.ok
        ? { ok: true, signatures: extracted.signatures, source: 'json' }
        : { ok: false, error: extracted.error }
    }
  }

  // 3. 文本中的 signature/fingerprint 字段片段。
  const fieldSigs = extractFromFieldSnippets(cleaned)
  if (fieldSigs.length) {
    return { ok: true, signatures: fieldSigs, source: 'field' }
  }

  // 4. 单个原始指纹字符串（允许外层引号和末尾逗号）。
  let token = cleaned.replace(/,\s*$/, '').trim()
  if (
    token.length >= 2 &&
    ((token.startsWith('"') && token.endsWith('"')) ||
      (token.startsWith("'") && token.endsWith("'")) ||
      (token.startsWith('`') && token.endsWith('`')))
  ) {
    token = token.slice(1, -1).trim()
  }
  if (
    !token.startsWith('{') &&
    !token.startsWith('[') &&
    !token.startsWith('<') &&
    !isPlaceholderWord(token) &&
    isValidThinkingSignature(token)
  ) {
    return { ok: true, signatures: [token], source: 'raw' }
  }

  return {
    ok: false,
    error:
      '未能识别有效的思考指纹块（支持原始签名、thinking JSON 块、SSE signature_delta 或 "signature": "..." 片段）。',
  }
}

export function mergeThinkingSignatures(
  existing: readonly string[],
  incoming: readonly string[]
): MergeSignaturesResult {
  const next = [...existing]
  const seen = new Set(existing)
  let added = 0
  let duplicates = 0
  let truncated = 0

  for (const raw of incoming) {
    const sig = raw.trim()
    if (!isValidThinkingSignature(sig)) continue
    if (seen.has(sig)) {
      duplicates += 1
      continue
    }
    if (next.length >= MAX_THINKING_SIGNATURES) {
      truncated += 1
      continue
    }
    seen.add(sig)
    next.push(sig)
    added += 1
  }

  return { next, added, duplicates, truncated }
}

export function formatSignaturePreview(sig: string): string {
  if (sig.length <= 44) return sig
  return `${sig.slice(0, 26)}…${sig.slice(-14)}`
}
