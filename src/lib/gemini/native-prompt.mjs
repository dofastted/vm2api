import { leadingPromptParts, isPromptTextPart } from './prompt-regions.mjs'
import { sideloadCallerPrompt } from './prompt-sideload.mjs'
import {
  detectCliFamily,
  normalizeContentPartText,
  normalizeGeminiOutboundPrompt,
  normalizePromptNormalizationMode,
  normalizeSystemText,
} from './prompt-normalizer.mjs'
import { createPromptRewriteBudget } from './prompt-rewrite-rules.mjs'

// Operate on native text fields only. Never round-trip tool history, reasoning,
// cache metadata or media through the cross-protocol IR. Each attempt starts
// from the original inbound body, so custom replacements run once per dispatch.
export function normalizeCragGeminiNativePrompt(body, { protocol, policy = {}, headers = {} } = {}) {
  if (protocol === 'gemini') {
    return normalizeGeminiOutboundPrompt(body, { target: 'antigravity', policy, headers, escapeSlashes: false })
  }
  const mode = normalizePromptNormalizationMode(policy.normalization)
  const preset = policy.preset === 'zero' ? 'zero' : 'official_full'
  const appliedRules = new Set()
  const scopesTouched = new Set()
  const rewriteBudget = createPromptRewriteBudget()
  let charsDelta = 0
  let systemSample = ''
  let userSample = ''
  const options = {
    normalizeIdentity: policy.normalizeIdentity !== false,
    rewriteOrder: policy.rewriteOrder,
    mode,
    preset,
    appliedRules,
    rewriteBudget,
    rewriteRules: policy.rewriteRules || [],
  }
  const systemText = (text, scope = 'system') => {
    if (scope === 'system') systemSample += text.slice(0, 2048 - systemSample.length)
    const next = normalizeSystemText(text, {
      ...options,
      rewriteScope: scope === 'tools' ? 'tools' : 'prompt',
      deconflictHostTags: scope === 'system' && preset === 'official_full',
    })
    if (next !== text) scopesTouched.add(scope)
    charsDelta += next.length - text.length
    return next
  }
  // Explicit text block allowlist excludes tool_result, thinking, images and
  // provider extensions that happen to have a field named `text`.
  const content = (value, transform) => {
    if (typeof value === 'string') return transform(value, 0)
    if (!Array.isArray(value)) return value
    return value.map((part, partIndex) => {
      if (!isPromptTextPart(part)) return part
      return { ...part, text: transform(part.text, partIndex) }
    })
  }
  const systemContent = (value) => {
    const next = content(value, (text) => systemText(text))
    return Array.isArray(next)
      ? next.filter(
          (part) =>
            !(part?.type === 'text' || part?.type === 'input_text') ||
            typeof part.text !== 'string' ||
            part.text.trim(),
        )
      : next
  }
  const nonemptyMessage = (item) =>
    !['system', 'developer'].includes(item?.role) ||
    (Array.isArray(item.content) ? item.content.length > 0 : typeof item.content !== 'string' || !!item.content.trim())
  let out = { ...body, system_prompt_mode: preset }
  const messages = body.messages || (Array.isArray(body.input) ? body.input : [])
  const leading = policy.injectionScope === 'leading' ? leadingPromptParts(messages) : new Set()
  const userContent = (value, index = 0) => {
    const hasQuery =
      Array.isArray(value) &&
      value.some((part, i) => isPromptTextPart(part) && part.text.trim() && !leading.has(`${index}:${i}`))
    const nextValue = content(value, (text, partIndex) => {
      if (!userSample) userSample = text.slice(0, 2048)
      const next = normalizeContentPartText(text, {
        ...options,
        scopesTouched,
        isInjection: leading.has(`${index}:${partIndex}`),
        allowEmpty:
          hasQuery &&
          leading.has(`${index}:${partIndex}`) &&
          Object.keys(value[partIndex]).every((key) => ['text', 'type'].includes(key)),
        escapeSlashes: false,
      })
      charsDelta += next.length - text.length
      return next
    })
    return Array.isArray(nextValue)
      ? nextValue.filter(
          (part, index) =>
            !(
              part?.text !== value[index]?.text &&
              isPromptTextPart(part) &&
              !part.text.trim() &&
              Object.keys(part).every((key) => ['text', 'type'].includes(key))
            ),
        )
      : nextValue
  }
  const message = (item, index) => {
    if (!item || (item.type && item.type !== 'message')) return item
    if (item.role === 'system' || item.role === 'developer') {
      return { ...item, content: systemContent(item.content) }
    }
    if (item.role === 'user') return { ...item, content: userContent(item.content, index) }
    return item
  }
  if (protocol === 'anthropic') {
    if (body.system != null) out.system = systemContent(body.system)
    out.messages = body.messages.map(message).filter(nonemptyMessage)
  } else if (protocol === 'openai-chat') {
    out.messages = body.messages.map(message).filter(nonemptyMessage)
  } else if (protocol === 'openai-responses') {
    if (typeof body.instructions === 'string') out.instructions = systemText(body.instructions)
    out.input =
      typeof body.input === 'string' ? userContent(body.input) : body.input.map(message).filter(nonemptyMessage)
  }
  const sideload = sideloadCallerPrompt(out, {
    protocol,
    mode: policy.sideloadMode,
    enabled: mode !== 'off',
    originalBody: body,
  })
  out = sideload.body
  charsDelta += sideload.charsDelta
  if (sideload.report.applied) scopesTouched.add('sideload')
  const globalPrompt = typeof policy.globalPrompt === 'string' ? policy.globalPrompt.trim() : ''
  const normalizedGlobal = globalPrompt ? systemText(globalPrompt) : ''
  if (globalPrompt) charsDelta += globalPrompt.length
  if (normalizedGlobal.trim()) {
    const text = normalizedGlobal
    scopesTouched.add('system')
    if (protocol === 'anthropic') {
      if (typeof out.system === 'string' && out.system) charsDelta += 2
      out.system = Array.isArray(out.system)
        ? [{ type: 'text', text }, ...out.system]
        : [text, out.system].filter(Boolean).join('\n\n')
    } else if (protocol === 'openai-responses') {
      if (out.instructions) charsDelta += 2
      out.instructions = [text, out.instructions].filter(Boolean).join('\n\n')
    } else if (protocol === 'openai-chat') {
      out.messages = [{ role: 'system', content: text }, ...out.messages]
    }
  }
  const description = (tool) =>
    typeof tool?.description === 'string' ? { ...tool, description: systemText(tool.description, 'tools') } : tool
  const tools = (items, depth = 0) =>
    !Array.isArray(items)
      ? items
      : items.map((tool) => {
          if (!tool || typeof tool !== 'object') return tool
          if (protocol === 'openai-chat') {
            return tool.type === 'function' && tool.function ? { ...tool, function: description(tool.function) } : tool
          }
          if (protocol === 'openai-responses') {
            if (tool.type === 'namespace' && depth < 8)
              return { ...description(tool), tools: tools(tool.tools, depth + 1) }
            return ['function', 'custom'].includes(tool.type) ? description(tool) : tool
          }
          return description(tool)
        })
  if (policy.sanitizeTools !== false && mode !== 'off') {
    if (body.tools) out.tools = tools(body.tools)
    if (protocol === 'openai-chat' && Array.isArray(body.functions)) out.functions = body.functions.map(description)
    if (protocol === 'openai-responses') {
      if (body.additional_tools) out.additional_tools = tools(body.additional_tools)
      if (Array.isArray(out.input))
        out.input = out.input.map((item) =>
          item?.type === 'additional_tools' && item.tools ? { ...item, tools: tools(item.tools) } : item,
        )
    }
  }
  if (protocol === 'anthropic' && (out.system === '' || (Array.isArray(out.system) && !out.system.length)))
    delete out.system
  return {
    body: out,
    report: {
      profile: 'craggemini',
      normalize_identity: policy.normalizeIdentity !== false,
      injection_scope: policy.injectionScope === 'leading' ? 'leading' : 'explicit',
      rewrite_order: policy.rewriteOrder === 'before_identity' ? 'before_identity' : 'after_identity',
      sideload: sideload.report,
      mode,
      preset,
      cli_family: detectCliFamily({ headers, systemText: systemSample, firstUserText: userSample }),
      changed: scopesTouched.size > 0,
      rules_applied: [...appliedRules],
      scopes_touched: [...scopesTouched],
      chars_delta: charsDelta,
    },
  }
}
