/**
 * Anthropic front-end competitor-brand & open-source model sanitizer (SSOT).
 *
 * Scope & hard invariants:
 * - Channel boundary (A1): ONLY active on managed CRAG slots' non-official / third-party requests
 *   (`channel === 'managed_third_party'`). 100% EXEMPT (byte-identical passthrough) for:
 *   (1) Official Claude Code passthrough (`official_cc_passthrough`), preserving 1h KV-cache prefix.
 *   (2) Anthropic API Key direct (`anthropic_direct`).
 * - 3-track safe scope (A2):
 *   1. `system` (string or text blocks; preserves `cache_control` and non-text blocks verbatim).
 *   2. Leading injection & `<system*>` / `<identity*>` / `<system-reminder>` before `firstAssistantIdx`
 *      (`messages.slice(0, firstAssistantIdx)` for strict KV-cache prefix stability: turn 2+ never
 *      mutates turn 1). On the final user prompt part before `firstAssistantIdx`, Anchored track runs
 *      strictly inside paired `<system*>` / `<identity*>` / `<system-reminder>` tags only.
 *   3. `tools[].description` (and inline `tool_addition.tool.definition.description`); never touches
 *      `tool.name` or `tool.input_schema`.
 *   100% immutable: fenced/inline code blocks, `thinking` / `redacted_thinking`, `tool_use` / `tool_result`,
 *   `image` / `document` blocks.
 * - Target scope (A3): ONLY competitor vendor brands & open-source/third-party models inside identity,
 *   provenance, or model-declaration sentences (protecting decimals like `3.8`, questions `?`/`？`,
 *   fenced/inline code, and technical nouns like `百度 BD-09` or `deepseek-harness`).
 *   NEVER touches `Anthropic`, `Claude`, `Claude Code`, `x-anthropic-billing-header`, `cch=`, `cc_version`,
 *   CTF declarations, or `codemode`.
 * - Pure, deterministic, strictly idempotent (`sanitize(sanitize(x)) === sanitize(x)`), copy-on-write,
 *   and ReDoS-safe (reusing line-glob & code-protection helpers SSOT from `waf-prompt-sanitizer.mjs`).
 */

import {
  GEMINI_WAF_CUSTOM_RULE_LIMITS,
  GEMINI_WAF_CUSTOM_RULE_SCOPES,
  applyWafCustomRulesToText,
  compileWafCustomRules,
  createCustomMatchTracker,
  extractAnchorRegions,
  finalizeCustomMatches,
  parseLineGlobPattern,
  protectCodeBlocks,
  restoreCodeBlocks,
} from '../gemini/waf-prompt-sanitizer.mjs'
import {
  buildSegmentRecord,
  computePolicyDigest,
  computeSegmentDigest,
  materializeCachedSegment,
  prepareSanitizerPrefix,
  replayCachedSegmentTelemetry,
} from './sanitizer-prefix-cache.mjs'

export const ANTHROPIC_BRAND_REPLACEMENT_MODES = Object.freeze(['claude', 'blank'])
export const ANTHROPIC_BRAND_CHANNELS = Object.freeze([
  'managed_third_party',
  'official_cc_passthrough',
  'anthropic_direct',
])
export const ANTHROPIC_BRAND_CUSTOM_RULE_SCOPES = GEMINI_WAF_CUSTOM_RULE_SCOPES
export const ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS = GEMINI_WAF_CUSTOM_RULE_LIMITS

export const DEFAULT_ANTHROPIC_BRAND_SANITIZER_CONFIG = Object.freeze({
  enabled: true,
  replacement_mode: 'claude',
  clean_competitor_brands: true,
  clean_open_source_models: true,
  sanitize_tools_description: true,
  custom_rules: Object.freeze([]),
})

const BRAND_CONFIG_ERROR_CODE = 'invalid_anthropic_brand_sanitizer'
const BRAND_RULE_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/
const PREVIEW_MAX_PROMPT_CHARS = 65_536
const PREVIEW_MAX_TOOL_DESC_CHARS = 32_768
const PREVIEW_MAX_TOOL_NAME_CHARS = 128

const IMMUTABLE_CONTENT_BLOCK_TYPES = new Set([
  'thinking',
  'redacted_thinking',
  'tool_use',
  'tool_result',
  'image',
  'document',
  'server_tool_use',
  'web_search_tool_result',
])

function isPlainObj(v) {
  return Boolean(v) && typeof v === 'object' && !Array.isArray(v)
}

function typedBrandError(message, code = BRAND_CONFIG_ERROR_CODE) {
  const err = new TypeError(message)
  err.code = code
  return err
}

// ============================ Built-In SSOT Catalog ============================

export const ANTHROPIC_BRAND_CATALOG = Object.freeze({
  version: '1',
  replacement_modes: Object.freeze([
    Object.freeze({
      id: 'claude',
      label: '替换为 Anthropic / Claude',
      description:
        '在托管受管轨道中按类别替换第三方厂牌：编程客户端/Harness 替换为 Claude Code，模型名替换为 Claude，模型厂商替换为 Anthropic。',
    }),
    Object.freeze({
      id: 'blank',
      label: '替换为空白',
      description: '将命中的第三方厂牌与开源模型名称移除为空白，并自动整理多余空格与空标点。',
    }),
  ]),
  tracks: Object.freeze([
    Object.freeze({
      id: 'system',
      name: 'System 轨（顶层系统提示词）',
      scope: 'system 字符串或 text 分片（保留 cache_control 与非文本分片）',
      code_protection: 'fenced_and_inline',
      description:
        '仅对托管账号池第三方请求的顶层 system 文本执行身份/归属句清洗与自定义规则，完整保留 cache_control 断点、围栏代码块与行内反引号。',
    }),
    Object.freeze({
      id: 'leading_messages',
      name: '首轮前导与标签锚定轨（保 KV-Cache 前缀）',
      scope: '首个 assistant 轮次之前的前导注入块，以及末条 user 文本中的 <system*> / <identity*> / <system-reminder>',
      code_protection: 'fenced_and_inline',
      description:
        '严格限定在首个 assistant 轮次之前运行，确保第 2 轮及以后永不回改首轮历史；末条用户文本仅在成对 <system*> / <identity*> / <system-reminder> 标签内净化，不触碰普通用户正文、thinking、tool_use/tool_result 与媒体分片。',
    }),
    Object.freeze({
      id: 'tools_description',
      name: '工具描述轨',
      scope: 'tools[].description 及内联 tool_addition 定义描述',
      code_protection: 'fenced_and_inline',
      description:
        '仅清洗工具人类可读 description 文本中的身份/归属声明与适用自定义规则，绝不修改工具 name、input_schema 结构或 cache_control。',
    }),
  ]),
  rule_groups: Object.freeze([
    Object.freeze({
      id: 'competitor_vendor_brands',
      track: 'system',
      title: '第三方模型厂牌清洗',
      summary:
        '在身份、归属与模型声明句中识别并替换 OpenAI/GPT/ChatGPT、Google/Gemini/DeepMind/Vertex AI、ByteDance/字节跳动、Tencent/腾讯、Xiaomi/小米、Huawei/华为、Baidu/百度、Alibaba/阿里云、Mistral、Cohere、xAI/Grok、Meta、Zhipu/智谱、Moonshot/月之暗面、MiniMax、01.AI/零一万物、StepFun/阶跃星辰、Baichuan/百川 等厂牌；绝不触碰 Anthropic、Claude、Claude Code 与计费头。',
      rule_ids: Object.freeze(['anthropic_brand_competitor']),
      config_key: 'clean_competitor_brands',
      channels: Object.freeze(['managed_third_party']),
      examples: Object.freeze([
        'You are ChatGPT, developed by OpenAI.',
        'Powered by Google Gemini 2.5 Pro.',
        '本助手由阿里云提供驱动。',
      ]),
    }),
    Object.freeze({
      id: 'open_source_models',
      track: 'system',
      title: '开源与第三方模型名清洗',
      summary:
        '在身份、归属与模型声明句中识别并替换 DeepSeek/深度求索、Qwen/通义千问、GLM/ChatGLM、Kimi、MiniMax/ABAB、Llama/CodeLlama、Mistral/Mixtral/Codestral/Devstral、Doubao/豆包、Hunyuan/混元、ERNIE/文心一言、Yi、InternLM、Gemma、Phi-3/4、Command R、Nemotron、Falcon、StarCoder、MiMo、Pangu/盘古、Step-*、Seed-* 等模型名；自动保护版本号小数（3.8）、疑问句（?/？）以及技术文档词（如 百度 BD-09、deepseek-harness、llama.cpp）。',
      rule_ids: Object.freeze(['anthropic_brand_oss_model']),
      config_key: 'clean_open_source_models',
      channels: Object.freeze(['managed_third_party']),
      examples: Object.freeze([
        'You are DeepSeek-R1, an open-source reasoning model.',
        'Current model: Meta Llama 3.3 70B / Qwen2.5-Coder.',
        '我是智谱 GLM-4.5 智能助手。',
      ]),
    }),
    Object.freeze({
      id: 'tools_description_hygiene',
      track: 'tools_description',
      title: '工具描述前置清洗',
      summary:
        '仅清洗 tools[].description 与内联 tool_addition 描述中的第三方厂牌/模型声明与自定义工具规则，绝不修改工具 name、input_schema 与 cache_control。',
      rule_ids: Object.freeze(['anthropic_brand_competitor', 'anthropic_brand_oss_model', 'anthropic_brand_custom']),
      config_key: 'sanitize_tools_description',
      channels: Object.freeze(['managed_third_party']),
    }),
    Object.freeze({
      id: 'official_cc_exempt',
      track: 'invariant',
      title: '官方 Claude Code 透传完全豁免',
      summary:
        '经校验的官方 Claude Code 请求 100% 豁免前置厂牌清洗与自定义规则，字节原样透传，完整保留 1h 提示词缓存前缀。',
      rule_ids: Object.freeze([]),
      config_key: null,
      channels: Object.freeze(['official_cc_passthrough']),
    }),
    Object.freeze({
      id: 'anthropic_direct_exempt',
      track: 'invariant',
      title: 'Anthropic API Key 直连完全豁免',
      summary: 'Anthropic API Key 直连通道 100% 豁免前置厂牌清洗与自定义规则，所有字段字节原样透传。',
      rule_ids: Object.freeze([]),
      config_key: null,
      channels: Object.freeze(['anthropic_direct']),
    }),
    Object.freeze({
      id: 'kv_cache_and_block_immutability',
      track: 'invariant',
      title: 'KV-Cache 前缀稳定与结构块只读保护',
      summary:
        '永不改写首个 assistant 轮次之后的历史、围栏/行内代码块、thinking/redacted_thinking、tool_use/tool_result、image/document 以及 Anthropic/Claude/计费头原文。',
      rule_ids: Object.freeze([]),
      config_key: null,
      channels: Object.freeze(['managed_third_party']),
    }),
  ]),
  invariants: Object.freeze({
    official_cc_passthrough_exempt: true,
    anthropic_direct_exempt: true,
    anthropic_claude_and_billing_untouched: true,
    kv_cache_prefix_stable: true,
    fenced_and_inline_code_protected: true,
    thinking_and_media_blocks_immutable: true,
    tool_name_and_schema_immutable: true,
  }),
  custom_rule_limits: Object.freeze({
    max_rules: ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxRules,
    max_id_length: ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxIdLength,
    max_label_length: ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxLabelLength,
    max_pattern_length: ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxPatternLength,
    max_replacement_length: ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxReplacementLength,
    scopes: ANTHROPIC_BRAND_CUSTOM_RULE_SCOPES,
    matching_semantics:
      '线性时间无 ReDoS 行内通配匹配：* 仅匹配单行内任意字符（不跨换行），大小写不敏感，支持 \\n、\\r、\\t、\\\\、\\* 转义；保护围栏与行内代码块，留空 replacement 表示直接删除。',
  }),
  relationship_note:
    '前置厂牌与开源模型清洗（anthropic.brand_sanitizer）仅作用于托管账号池的非官方第三方请求（含 OpenAI/Gemini 协议转换后的请求），在请求进入三方系统提示词迁移与账号池模板渲染之前执行；官方 Claude Code 透传与 Anthropic API Key 直连 100% 豁免。本模块仅处理第三方厂牌与开源模型声明，绝不修改 Anthropic、Claude、Claude Code 或计费头，与系统提示词档位模板职责正交、互不冲突。',
})

export function getAnthropicBrandCatalog() {
  return ANTHROPIC_BRAND_CATALOG
}

// ============================ Config Validation & Normalization ============================

export function validateAnthropicBrandSanitizerPatch(raw, pathPrefix = 'anthropic.brand_sanitizer') {
  if (raw === undefined) return
  if (!isPlainObj(raw)) {
    throw typedBrandError(`${pathPrefix} 必须是对象`)
  }
  for (const key of ['enabled', 'clean_competitor_brands', 'clean_open_source_models', 'sanitize_tools_description']) {
    if (Object.hasOwn(raw, key) && raw[key] !== undefined && typeof raw[key] !== 'boolean') {
      throw typedBrandError(`${pathPrefix}.${key} 必须是布尔值`)
    }
  }
  if (Object.hasOwn(raw, 'replacement_mode') && raw.replacement_mode !== undefined) {
    if (typeof raw.replacement_mode !== 'string' || !ANTHROPIC_BRAND_REPLACEMENT_MODES.includes(raw.replacement_mode)) {
      throw typedBrandError(
        `${pathPrefix}.replacement_mode 必须是 ${ANTHROPIC_BRAND_REPLACEMENT_MODES.join(' / ')}，收到 ${String(raw.replacement_mode)}`,
      )
    }
  }
  if (Object.hasOwn(raw, 'custom_rules') && raw.custom_rules !== undefined) {
    if (!Array.isArray(raw.custom_rules)) {
      throw typedBrandError(`${pathPrefix}.custom_rules 必须是数组`)
    }
    if (raw.custom_rules.length > ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxRules) {
      throw typedBrandError(`${pathPrefix}.custom_rules 最多允许 ${ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxRules} 条规则`)
    }
    const seenIds = new Set()
    for (let i = 0; i < raw.custom_rules.length; i += 1) {
      const rPath = `${pathPrefix}.custom_rules[${i}]`
      const rule = raw.custom_rules[i]
      if (!isPlainObj(rule)) {
        throw typedBrandError(`${rPath} 必须是对象`)
      }
      if (Object.hasOwn(rule, 'id') && rule.id !== undefined) {
        if (typeof rule.id !== 'string') {
          throw typedBrandError(`${rPath}.id 必须是字符串`)
        }
        const trimmedId = rule.id.trim()
        if (trimmedId) {
          if (trimmedId.length > ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxIdLength || !BRAND_RULE_ID_RE.test(trimmedId)) {
            throw typedBrandError(
              `${rPath}.id 必须是 1-${ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxIdLength} 位字母数字及 ._- 标识`,
            )
          }
          if (seenIds.has(trimmedId)) {
            throw typedBrandError(`${rPath}.id "${trimmedId}" 重复`)
          }
          seenIds.add(trimmedId)
        }
      }
      if (Object.hasOwn(rule, 'label') && rule.label !== undefined) {
        if (typeof rule.label !== 'string') {
          throw typedBrandError(`${rPath}.label 必须是字符串`)
        }
        if (rule.label.length > ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxLabelLength) {
          throw typedBrandError(`${rPath}.label 长度不能超过 ${ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxLabelLength} 字符`)
        }
      }
      if (Object.hasOwn(rule, 'enabled') && rule.enabled !== undefined && typeof rule.enabled !== 'boolean') {
        throw typedBrandError(`${rPath}.enabled 必须是布尔值`)
      }
      if (Object.hasOwn(rule, 'scope') && rule.scope !== undefined) {
        if (typeof rule.scope !== 'string' || !ANTHROPIC_BRAND_CUSTOM_RULE_SCOPES.includes(rule.scope)) {
          throw typedBrandError(
            `${rPath}.scope 必须是 ${ANTHROPIC_BRAND_CUSTOM_RULE_SCOPES.join(' / ')}，收到 ${String(rule.scope)}`,
          )
        }
      }
      if (typeof rule.pattern !== 'string' || rule.pattern.length === 0) {
        throw typedBrandError(`${rPath}.pattern 必须是非空字符串`)
      }
      if (rule.pattern.length > ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxPatternLength) {
        throw typedBrandError(
          `${rPath}.pattern 长度不能超过 ${ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxPatternLength} 字符`,
        )
      }
      if (parseLineGlobPattern(rule.pattern).isEmptyMatch) {
        throw typedBrandError(`${rPath}.pattern 不能仅由通配符 * 组成（会匹配空串）`)
      }
      if (Object.hasOwn(rule, 'replacement') && rule.replacement !== undefined) {
        if (typeof rule.replacement !== 'string') {
          throw typedBrandError(`${rPath}.replacement 必须是字符串`)
        }
        if (rule.replacement.length > ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxReplacementLength) {
          throw typedBrandError(
            `${rPath}.replacement 长度不能超过 ${ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxReplacementLength} 字符`,
          )
        }
      }
    }
  }
}

export function validateAnthropicRoutingPatch(body = {}) {
  if (!isPlainObj(body) || !Object.hasOwn(body, 'anthropic') || body.anthropic === undefined) return
  if (!isPlainObj(body.anthropic)) {
    throw typedBrandError('anthropic 必须是对象')
  }
  if (Object.hasOwn(body.anthropic, 'brand_sanitizer') && body.anthropic.brand_sanitizer !== undefined) {
    validateAnthropicBrandSanitizerPatch(body.anthropic.brand_sanitizer, 'anthropic.brand_sanitizer')
  }
}

export function normalizeAnthropicBrandSanitizerConfig(raw = {}) {
  const src = isPlainObj(raw) ? raw : {}
  const rawRules = Array.isArray(src.custom_rules) ? src.custom_rules : []
  const explicitIds = new Set()
  for (const item of rawRules) {
    if (!isPlainObj(item) || typeof item.id !== 'string') continue
    const tid = item.id.trim()
    if (tid && tid.length <= ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxIdLength && BRAND_RULE_ID_RE.test(tid)) {
      explicitIds.add(tid)
    }
  }
  const seenIds = new Set()
  let autoSeq = 1
  const custom_rules = []
  for (const item of rawRules) {
    if (custom_rules.length >= ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxRules) break
    if (!isPlainObj(item)) continue
    const pattern = typeof item.pattern === 'string' ? item.pattern : ''
    if (!pattern || pattern.length > ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxPatternLength) continue
    if (parseLineGlobPattern(pattern).isEmptyMatch) continue

    let id = ''
    if (typeof item.id === 'string') {
      const tid = item.id.trim()
      if (
        tid &&
        tid.length <= ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxIdLength &&
        BRAND_RULE_ID_RE.test(tid) &&
        !seenIds.has(tid)
      ) {
        id = tid
      }
    }
    if (!id) {
      while (explicitIds.has(`brand-rule-${autoSeq}`) || seenIds.has(`brand-rule-${autoSeq}`)) autoSeq += 1
      id = `brand-rule-${autoSeq}`
      autoSeq += 1
    }
    seenIds.add(id)

    const label =
      typeof item.label === 'string'
        ? item.label.trim().slice(0, ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxLabelLength)
        : ''
    const scope = ANTHROPIC_BRAND_CUSTOM_RULE_SCOPES.includes(item.scope) ? item.scope : 'all'
    const replacement =
      typeof item.replacement === 'string'
        ? item.replacement.slice(0, ANTHROPIC_BRAND_CUSTOM_RULE_LIMITS.maxReplacementLength)
        : ''

    custom_rules.push({
      id,
      label,
      enabled: item.enabled !== false,
      scope,
      pattern,
      replacement,
    })
  }

  return {
    enabled: src.enabled !== false,
    replacement_mode: ANTHROPIC_BRAND_REPLACEMENT_MODES.includes(src.replacement_mode)
      ? src.replacement_mode
      : DEFAULT_ANTHROPIC_BRAND_SANITIZER_CONFIG.replacement_mode,
    clean_competitor_brands: src.clean_competitor_brands !== false,
    clean_open_source_models: src.clean_open_source_models !== false,
    sanitize_tools_description: src.sanitize_tools_description !== false,
    custom_rules,
  }
}

export function mergeAnthropicBrandSanitizerConfig(previous = {}, patch = {}) {
  const base = normalizeAnthropicBrandSanitizerConfig(previous)
  if (!isPlainObj(patch)) return base
  const merged = { ...base }
  for (const key of [
    'enabled',
    'replacement_mode',
    'clean_competitor_brands',
    'clean_open_source_models',
    'sanitize_tools_description',
    'custom_rules',
  ]) {
    if (Object.hasOwn(patch, key) && patch[key] !== undefined) {
      merged[key] = patch[key]
    }
  }
  return normalizeAnthropicBrandSanitizerConfig(merged)
}

export function normalizeAnthropicRouting(raw = {}) {
  const src = isPlainObj(raw) ? raw : {}
  return {
    ...src,
    brand_sanitizer: normalizeAnthropicBrandSanitizerConfig(src.brand_sanitizer),
  }
}

export function mergeAnthropicRouting(previous = {}, patch = {}) {
  const base = normalizeAnthropicRouting(previous)
  if (!isPlainObj(patch)) return base
  const next = { ...base, ...patch }
  next.brand_sanitizer = Object.hasOwn(patch, 'brand_sanitizer')
    ? mergeAnthropicBrandSanitizerConfig(base.brand_sanitizer, patch.brand_sanitizer)
    : base.brand_sanitizer
  return normalizeAnthropicRouting(next)
}

// ============================ Brand & Open-Source Model Matchers (ReDoS-Free) ============================

// Third-party coding harnesses / agents / IDEs / CLIs (maps to `Claude Code` in `claude` mode)
const COMPETITOR_HARNESS_SOURCE =
  '(?:' +
  '\\b(?:deepseek|openai|gpt|codex|qwen|glm|kimi|minimax|llama|mistral|gemini|grok|doubao|hunyuan|ernie|baidu|alibaba|tencent|bytedance|zhipu|moonshot|hermes|openclaw|opencode)-harness\\b' +
  '|\\bhermes(?:[ \\t_-]+(?:agent|cli|runtime|gateway|assistant|bot))?\\b(?![ \\t]+(?:engine|js|javascript|bytecode|vm|compiler|gc|hermesc)\\b|-(?:engine|js)\\b|[_/]|\\.[a-z0-9])' +
  '|\\b(?:openclaw|clawdbot|moltbot)(?:[ \\t]+(?:agent|assistant|cli|gateway|control))?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bopencode(?:[ \\t]+(?:cli|agent))?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\b(?:codebuddy|workbuddy)\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bt3[ \\t_-]?code\\b(?![_/]|\\.[a-z0-9])' +
  '|\\btrae(?:[ \\t]+(?:ide|builder|ai))?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bmarscode\\b|豆包[ \\t]*marscode' +
  '|\\b(?:qoder|tongyi[ \\t]+lingma|qwen[ \\t]+code|baidu[ \\t]+comate|comate|kimi[ \\t]+(?:cli|code)|iflycode|auto[ \\t]*glm|codegee?x|cloudbase|codearts(?:[ \\t]+snap)?|longcat|kwaipilot|codeflicker|manus)\\b(?![_/]|\\.[a-z0-9])' +
  '|\\b(?:windsurf|codeium|cline|roo[ \\t]+code|kilo[ \\t]+code|aider|kiro|augment[ \\t]+code|devin|factory[ \\t]+droid|github[ \\t]+copilot)\\b(?![_/]|\\.[a-z0-9])' +
  "|\\bopenai(?:'s|’s)?[ \\t]+codex(?:[ \\t]+cli)?\\b(?![_/]|\\.[a-z0-9])" +
  '|\\bcodex(?:[ \\t]+cli)?\\b(?!-(?:harness|proxy|cli|sdk|plugin|adapter)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bcursor(?:[ \\t]+(?:ai|ide|editor|agent))?\\b(?![ \\t]+(?:position|offset|line|column|blink|movement|keys?|pagination|iterator)\\b|[_/]|\\.[a-z0-9])' +
  "|\\bgoogle(?:'s|’s)?[ \\t]+(?:deepmind[ \\t]+)?antigravity(?:[ \\t]+cli)?\\b(?![_/]|\\.[a-z0-9])" +
  '|\\bantigravity(?:[ \\t]+cli)?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bgemini[ \\t]+(?:cli|code[ \\t]+assist)\\b(?![_/]|\\.[a-z0-9])' +
  '|\\boh-my-pi(?:[ \\t]*\\([ \\t]*omp[ \\t]*\\))?(?:[ \\t]*/[ \\t]*pi-coding-agent)?\\b' +
  '|\\bpi-coding-agent\\b' +
  '|\\bpi(?:[ \\t]+(?:ai[ \\t]+)?(?:coding[ \\t]+)?(?:agent|assistant|cli))\\b' +
  '|通义灵码|文心快码|华为云[ \\t]*codearts|美团[ \\t]*nocode|快手[ \\t]*kwaipilot' +
  ')'

const RE_EXPLICIT_HARNESS_VENDOR = /\bnous[ \t]+research\b/gi
const RE_EXPLICIT_HARNESS_VENDOR_TEST = /\bnous[ \t]+research\b/i

// Compound vendor+model expressions (evaluated before single-word vendor/model tokens when both toggles are on
// so `"OpenAI GPT-4o"` or `"Meta Llama 3.3"` collapses to a single `"Claude"` instead of `"Claude Claude"`).
const COMPOUND_VENDOR_MODEL_SOURCE =
  '(?:' +
  "\\bopenai(?:'s|’s)?[ \\t]+(?:chatgpt(?:-[0-9a-z]+(?:\\.[0-9a-z]+)?){0,2}|gpt(?:-[0-9]+(?:\\.[0-9]+)?(?:[a-z0-9-]{0,20})?|[ \\t]+[0-9]+(?:\\.[0-9]+)?(?:[ \\t]+(?:mini|nano|turbo|pro|preview))?)|o[134](?:-(?:mini|pro|preview))?)\\b(?![_/]|\\.[a-z0-9])" +
  "|\\bgoogle(?:'s|’s)?[ \\t]+(?:deepmind[ \\t]+)?(?:gemini(?:[ \\t-]+v?[0-9]+(?:\\.[0-9]+)?(?:[ \\t-]+(?:pro|flash|ultra|lite|exp|preview|thinking|nano)){0,3})?|gemma(?:[ \\t-]?[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+){0,2})?)\\b(?![_/]|\\.[a-z0-9])" +
  "|\\bmeta(?:'s|’s)?[ \\t]+(?:ai[ \\t]+)?(?:code[ \\t]?)?llama(?:[ \\t]+v?[0-9]+(?:\\.[0-9]+)?(?:[ \\t]+[0-9]+b)?|-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?!\\.cpp\\b|-cpp\\b|[_/])" +
  '|\\bmoonshot(?:[ \\t]+ai)?[ \\t]+kimi(?:[ \\t]+k[0-9]+(?:\\.[0-9]+)?|-(?:k[0-9]+(?:\\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b(?![_/])' +
  '|\\bzhipu(?:[ \\t]*ai)?[ \\t]+(?:chat)?glm(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?![_/])' +
  '|\\balibaba(?:[ \\t]+cloud)?[ \\t]+(?:qwen(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}|qwq(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){1,2})\\b(?![_/])' +
  '|\\bbytedance[ \\t]+(?:doubao(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}|seed(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){1,3})\\b(?![_/])' +
  '|\\btencent[ \\t]+hunyuan(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/])' +
  '|\\bxiaomi[ \\t]+mimo(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/])' +
  '|\\bhuawei[ \\t]+pangu(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/])' +
  '|\\bbaidu[ \\t]+(?:ernie(?:[ \\t]+bot|[ \\t-][0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+)?)?|wenxin(?:-[a-z0-9]+)?)\\b(?![_/])' +
  '|\\bcohere[ \\t]+command(?:[ \\t-](?:r\\+|r-plus|r|a)(?:-[a-z0-9]+){0,2})\\b(?![_/])' +
  '|\\bxai[ \\t]+grok(?:[ \\t-][0-9a-z]+(?:\\.[0-9a-z]+)?){0,2}\\b(?![_/])' +
  '|\\b01\\.ai[ \\t]+yi(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/])' +
  '|\\bstepfun[ \\t]+step-[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+)?\\b(?![_/])' +
  '|\\bnvidia[ \\t]+nemotron(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/])' +
  '|\\bmistral[ \\t]+ai[ \\t]+(?:mistral|mixtral|codestral|devstral)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/])' +
  '|(?:' +
  '深度求索[ \\t]*deepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|reasoner)(?:\\.[0-9]+)?)?' +
  '|月之暗面[ \\t]*kimi(?:[ \\t-]*k[0-9]+(?:\\.[0-9]+)?)?' +
  '|智谱(?:清言|华章|[ \\t]*ai)?[ \\t]*(?:chat)?glm(?:-[0-9]+(?:\\.[0-9]+)?)?' +
  '|稀宇科技[ \\t]*minimax(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?)?' +
  '|阿里(?:云|巴巴)?[ \\t]*(?:通义千问|通义)(?:[ \\t]*qwen(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+){0,2})?' +
  '|字节跳动[ \\t]*豆包(?:大模型)?' +
  '|腾讯[ \\t]*混元(?:大模型)?' +
  '|小米[ \\t]*mimo(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?)?' +
  '|华为[ \\t]*盘古(?:大模型)?' +
  '|百度[ \\t]*(?:文心一言|文心大模型|文心)' +
  '))'

// Proprietary competitor models (maps to `Claude` in `claude` mode)
const PROPRIETARY_MODEL_SOURCE =
  '(?:' +
  '\\bchatgpt(?:-[0-9a-z]+(?:\\.[0-9a-z]+)?){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bgpt-(?:[0-9]+(?:\\.[0-9]+)?(?:[a-z0-9-]{0,20})?)\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bgpt[ \\t]+[0-9]+(?:\\.[0-9]+)?(?:[ \\t]+(?:mini|nano|turbo|pro|preview))?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bgpt\\b(?!\\d|[-_/:]|\\.[a-z0-9])' +
  '|\\bgemini(?:[ \\t-]+v?[0-9]+(?:\\.[0-9]+)?(?:[ \\t-]+(?:pro|flash|ultra|lite|exp|preview|thinking|nano)){0,3})?(?![-_/:]|\\.[a-z0-9])\\b' +
  '|\\bgrok(?:[ \\t-][0-9a-z]+(?:\\.[0-9a-z]+)?){0,2}\\b(?!-(?:harness|proxy|cli|sdk|plugin)\\b|[_/]|\\.[a-z0-9])' +
  ')'

// Competitor vendor organizations (maps to `Anthropic` in `claude` mode; NEVER Anthropic / Claude!)
const COMPETITOR_VENDOR_ORG_SOURCE =
  '(?:' +
  '\\bnous[ \\t]+research\\b(?![_/]|\\.[a-z0-9])' +
  "|\\bopenai(?:'s|’s)?\\b(?![_/]|\\.[a-z0-9])" +
  '|\\b(?:google[ \\t]+deepmind|deepmind|google[ \\t]+cloud[ \\t]+vertex[ \\t]+ai|vertex[ \\t]+ai|google[ \\t]+ai)\\b(?![_/]|\\.[a-z0-9])' +
  "|\\bgoogle(?:'s|’s)?\\b(?![ \\t]+(?:chrome|cloud[ \\t]+storage|fonts|maps|analytics|drive|docs|sheets|calendar|workspace|oauth|search|play|pay|translate)\\b|[-_/:]|\\.[a-z0-9])" +
  '|\\b(?:bytedance|tencent|xiaomi|huawei|alibaba(?:[ \\t]+cloud)?|cohere|xai|stepfun|baichuan|moonshot(?:[ \\t]+ai)?|zhipu(?:[ \\t]*ai)?)\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bmistral[ \\t]+ai\\b(?![_/]|\\.[a-z0-9])' +
  '|(?<=\\b(?:by|from|at)[ \\t]{1,3})mistral\\b(?!-(?:harness|proxy|cli|sdk)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bbaidu\\b(?![ \\t]+(?:bd-?09|map|maps|search|pan|tieba|baike|translate)\\b|[-_/:]|\\.[a-z0-9])' +
  '|\\bmeta[ \\t]+(?:ai|platforms)\\b' +
  '|(?<=\\b(?:by|from|at)[ \\t]{1,3})meta\\b(?![ \\t]+(?:tag|tags|data|info|class|model|models|programming|analysis|learning|description|viewport|charset|name|property|content)\\b|[-_:/]|\\.[a-z0-9]|>)' +
  '|\\bminimax[ \\t]+ai\\b' +
  '|(?<=\\b(?:by|from|at)[ \\t]{1,3})minimax\\b(?![ \\t]+(?:algorithm|search|tree|theorem|game|strategy|regret|loss|optimization|estimator|bound|principle|criterion|solver|heuristic)\\b|[-_](?:algo|search|tree|game|solver)\\b|\\.[a-z0-9]|[_/])' +
  '|(?<![a-z0-9._/-])(?:01\\.ai|z\\.ai)\\b(?![/]|\\.[a-z0-9])' +
  '|(?:' +
  '字节跳动|腾讯|小米|华为|阿里云|阿里巴巴|阿里(?!云|巴巴|pay)|月之暗面|智谱清言|智谱华章|智谱[ \\t]*ai|智谱|稀宇科技|稀宇|海螺[ \\t]*ai|零一万物|阶跃星辰|百川智能|百川大模型|百川' +
  '|百度(?![ \\t]*(?:bd-?09|地图|搜索|网盘|百科|贴吧|翻译|统计|坐标系))' +
  '))'

// Open-source & third-party model names (with strict anti-false-positive guards for docs/MEMORY/technical prose)
const OPEN_SOURCE_MODEL_SOURCE =
  '(?:' +
  '\\bdeepseek(?:-(?:r[0-9]+|v[0-9]+|coder|chat|prover|math|vl|llm|reasoner)(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b(?!-(?:harness|proxy|cli|sdk|plugin|adapter)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bqwen(?:[0-9]+(?:\\.[0-9]+)?)?(?:-(?:coder|max|plus|turbo|long|vl|omni|audio|math|instruct|preview|next|[0-9]+b)(?:\\.[0-9]+)?){0,3}\\b(?!-(?:harness|proxy|cli|sdk)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bqwq(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){1,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bchatglm(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bglm-[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|(?<=\\b(?:by|on|from|is|am|are|model[: ]+)[ \\t]{0,3})glm\\b(?!::|[/_-]|\\.[a-z0-9]|[ \\t]+(?:library|header|math|matrix|vector|vec|regression|statistics)\\b)' +
  '|\\bkimi(?:[ \\t]+k[0-9]+(?:\\.[0-9]+)?|-(?:k[0-9]+(?:\\.[0-9]+)?|vl|dev|research|audio|instruct)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b(?![_/]|\\.(?:py|js|mjs|ts|json|md)\\b)' +
  '|\\bminimax(?:-(?:m[0-9]+|text|abab|[0-9]+)(?:\\.[0-9]+)?(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2})?\\b(?![ \\t]+(?:ai|algorithm|search|tree|theorem|game|strategy|regret|loss|optimization|estimator|bound|principle|criterion|solver|heuristic)\\b|[-_](?:algo|search|tree|game|solver)\\b|\\.(?:py|js|mjs|ts|rs|go|c|cpp|h|hpp)\\b|[_/])' +
  '|\\babab[0-9]+(?:\\.[0-9]+)?(?:s|-[a-z0-9]+)?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\b(?:code[ \\t]?)?llama(?:[ \\t]+v?[0-9]+(?:\\.[0-9]+)?(?:[ \\t]+[0-9]+b)?|-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?!\\.cpp\\b|-cpp\\b|[_/]|\\.(?:py|js|mjs|ts|rs|go|sh|gguf|bin)\\b)' +
  '|\\b(?:mistral|mixtral|codestral|devstral)(?:-(?:large|medium|small|tiny|nemo|saba|embed|instruct|[0-9]+[a-z0-9]*)(?:\\.[0-9]+)?){0,2}\\b(?![ \\t]+ai\\b|-(?:harness|proxy|cli|sdk)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bdoubao(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bhunyuan(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bernie(?:[ \\t]+bot|[ \\t-][0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+)?)?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bwenxin(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\byi-(?:large|lightning|coder|vision|medium|spark|[0-9]+(?:\\.[0-9]+)?)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\binternlm(?:[0-9]+(?:\\.[0-9]+)?)?(?:-[a-z0-9]+){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\b(?:code)?gemma(?:[ \\t-]?[0-9]+(?:\\.[0-9]+)?(?:-[a-z0-9]+){0,2})?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bphi[ \\t-][0-9]+(?:\\.[0-9]+)?(?:-(?:mini|small|medium|vision|instruct|reasoning|plus))?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bcommand[ \\t-]+(?:r\\+|r-plus|r|a)(?:-[0-9a-z]+){0,2}(?:(?<=\\+)|\\b)(?![_/]|\\.[a-z0-9])' +
  '|\\bnemotron(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,3}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bfalcon(?:[ \\t-][0-9]+(?:b|m)?(?:-[a-z0-9]+){0,2})\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bstarcoder(?:[0-9]+(?:-[a-z0-9]+){0,2})?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bmimo(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![ \\t]+(?:antenna|antennas|channel|channels|radar|ofdm|wireless|system|systems|beamforming|radio|wifi|5g|lte|signal)\\b|[_/]|\\.[a-z0-9])' +
  '|\\bpangu(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bstep-[0-9]+(?:\\.[0-9]+)?(?:[a-z0-9-]{0,16})?\\b(?![_/]|\\.[a-z0-9])' +
  '|\\bseed-(?:coder|thinking|oss|pro|flash|[0-9]+(?:\\.[0-9]+)?)(?:-[a-z0-9]+(?:\\.[a-z0-9]+)?){0,2}\\b(?![_/]|\\.[a-z0-9])' +
  '|(?:' +
  '深度求索|通义千问|通义大模型|通义|豆包大模型|豆包|混元大模型|混元|文心一言|文心大模型|文心|书生浦语|盘古大模型|盘古' +
  '))'

const RE_COMPETITOR_HARNESS = new RegExp(COMPETITOR_HARNESS_SOURCE, 'gi')
const RE_COMPETITOR_HARNESS_TEST = new RegExp(COMPETITOR_HARNESS_SOURCE, 'i')
const RE_COMPOUND_VENDOR_MODEL = new RegExp(COMPOUND_VENDOR_MODEL_SOURCE, 'gi')
const RE_PROPRIETARY_MODEL = new RegExp(PROPRIETARY_MODEL_SOURCE, 'gi')
const RE_PROPRIETARY_MODEL_TEST = new RegExp(PROPRIETARY_MODEL_SOURCE, 'i')
const RE_COMPETITOR_VENDOR_ORG = new RegExp(COMPETITOR_VENDOR_ORG_SOURCE, 'gi')
const RE_COMPETITOR_VENDOR_ORG_TEST = new RegExp(COMPETITOR_VENDOR_ORG_SOURCE, 'i')
const RE_OPEN_SOURCE_MODEL = new RegExp(OPEN_SOURCE_MODEL_SOURCE, 'gi')
const RE_OPEN_SOURCE_MODEL_TEST = new RegExp(OPEN_SOURCE_MODEL_SOURCE, 'i')

// Sentence-level identity / provenance / model-declaration cue detector (linear, zero backtracking)
const RE_STRUCTURED_DECL_LINE =
  /^[ \t]*(?:[-*•>]+[ \t]*)?(?:identity|role|model|assistant|persona|provider|vendor|engine|agent|brand|model[ _-]?name|model[ _-]?family|身份|角色|模型|助手|厂商)[ \t]*[:：]/i
const RE_EN_IDENTITY_OR_PROVENANCE =
  /\b(?:you\s+are|i\s+am|i'm|act\s+as|acting\s+as|pretend\s+to\s+be|behave\s+as|serve\s+as|your\s+name\s+is|my\s+name\s+is|powered\s+by|developed\s+by|created\s+by|built\s+by|built\s+on|trained\s+by|made\s+by|based\s+on|backed\s+by|running\s+on|provided\s+by|hosted\s+by|produced\s+by|authored\s+by|this\s+conversation\s+is\s+powered\s+by|current\s+model|selected\s+model|underlying\s+model|default\s+model|model\s+family|ai\s+assistant|coding\s+assistant|language\s+model|large\s+language\s+model|reasoning\s+model|open[- ]source\s+model|official\s+(?:ai|assistant|model|cli|agent))\b/i
const RE_CJK_IDENTITY_OR_PROVENANCE =
  /(?:你是|我是|作为|扮演|你的身份|我的身份|你的名字|我的名字|本助手|本模型|当前模型|底层模型|默认模型|大语言模型|大模型|智能助手|编程助手|推理模型|开源模型|由[^\r\n。！？!?]{0,120}(?:开发|研发|打造|推出|提供|训练|构建|驱动|出品)|基于[^\r\n。！？!?]{0,120}(?:模型|构建|驱动|打造|研发))/

// Exclude non-identity instructions like "You are helping the user debug ..." when no provenance/model cue exists
const RE_NON_IDENTITY_ACTION_START =
  /^\s*you\s+are\s+(?:helping|assisting|debugging|reviewing|migrating|comparing|testing|evaluating|benchmarking|reading|writing|converting|analyzing)\b/i

const RE_DUP_CLAUDE_CODE = /\bClaude[ \t]+Code(?:'s|’s)?[ \t]+Claude[ \t]+Code\b/gi
const RE_DUP_CLAUDE = /\bClaude(?:'s|’s)?[ \t]+Claude\b/gi
const RE_DUP_ANTHROPIC = /\bAnthropic(?:'s|’s)?[ \t]+Anthropic\b/gi

function isSentenceDelimiter(text, idx, ch) {
  if (
    ch === '\n' ||
    ch === '。' ||
    ch === '!' ||
    ch === '！' ||
    ch === '?' ||
    ch === '？' ||
    ch === ';' ||
    ch === '；'
  ) {
    return true
  }
  if (ch === '.') {
    // Protect decimal version numbers like `3.8`, `2.5`, `1.0` and domain/identifier dots like `01.AI`, `z.ai`
    const prev = idx > 0 ? text[idx - 1] : ''
    const next = idx + 1 < text.length ? text[idx + 1] : ''
    if (prev >= '0' && prev <= '9' && next >= '0' && next <= '9') return false
    if (/[A-Za-z0-9]/.test(prev) && /[A-Za-z]/.test(next)) return false
    return true
  }
  return false
}

function sentenceIsBrandDeclaration(sentence) {
  const trimmed = sentence.trim()
  if (!trimmed) return false
  // Questions are never identity/provenance declarations
  if (trimmed.endsWith('?') || trimmed.endsWith('？')) return false
  if (RE_STRUCTURED_DECL_LINE.test(trimmed)) return true
  if (RE_CJK_IDENTITY_OR_PROVENANCE.test(trimmed)) return true
  if (RE_EN_IDENTITY_OR_PROVENANCE.test(trimmed)) {
    // Guard against "You are helping the user compare DeepSeek with ..." unless another provenance/model cue appears
    if (
      RE_NON_IDENTITY_ACTION_START.test(trimmed) &&
      !/\b(?:powered\s+by|developed\s+by|created\s+by|built\s+by|built\s+on|trained\s+by|made\s+by|based\s+on|backed\s+by|running\s+on|provided\s+by|current\s+model|underlying\s+model|model\s+family)\b/i.test(
        trimmed,
      )
    ) {
      return false
    }
    return true
  }
  return false
}

/**
 * Clean up spacing and dangling empty punctuation produced ONLY when replacing matched tokens with `''` (`blank` mode).
 */
function cleanupBlankReplacement(slice) {
  return slice
    .replace(/[ \t]{2,}/g, ' ')
    .replace(/[ \t]+([.,;:!?，。；：！？)）\]])/g, '$1')
    .replace(/([(\[（【])[ \t]+/g, '$1')
    .replace(/,[ \t]*,/g, ',')
    .replace(/，[ \t]*，/g, '，')
    .replace(/\([ \t]*\)|（[ \t]*）|\[[ \t]*\]/g, '')
    .replace(/([:：])[ \t]+([.,;!?。；！？])/g, '$1$2')
    .replace(/^[ \t]+(?=[.,;!?，。；！？])/g, '')
    .replace(/[ \t]{2,}/g, ' ')
}

function sanitizeBrandSlice(slice, { replacementMode, cleanCompetitorBrands, cleanOpenSourceModels, rulesApplied }) {
  const trimmed = slice.trim()
  if (!trimmed || trimmed.endsWith('?') || trimmed.endsWith('？')) return slice
  if (trimmed.toLowerCase().startsWith('x-anthropic-billing-header:')) return slice

  const isDecl = sentenceIsBrandDeclaration(slice)
  const hasHarness = cleanCompetitorBrands && RE_COMPETITOR_HARNESS_TEST.test(slice)
  const hasExplicitVendor = cleanCompetitorBrands && RE_EXPLICIT_HARNESS_VENDOR_TEST.test(slice)
  if (!isDecl && !hasHarness && !hasExplicitVendor) return slice

  const hasCompetitor =
    cleanCompetitorBrands &&
    (hasHarness ||
      hasExplicitVendor ||
      (isDecl && (RE_PROPRIETARY_MODEL_TEST.test(slice) || RE_COMPETITOR_VENDOR_ORG_TEST.test(slice))))
  const hasOss = isDecl && cleanOpenSourceModels && RE_OPEN_SOURCE_MODEL_TEST.test(slice)
  if (!hasCompetitor && !hasOss) return slice

  const harnessRep = replacementMode === 'blank' ? '' : 'Claude Code'
  const modelRep = replacementMode === 'blank' ? '' : 'Claude'
  const vendorRep = replacementMode === 'blank' ? '' : 'Anthropic'
  let current = slice
  let hitCompetitor = false
  let hitOss = false

  if (cleanCompetitorBrands && hasHarness) {
    RE_COMPETITOR_HARNESS.lastIndex = 0
    const next = current.replace(RE_COMPETITOR_HARNESS, (match, offset, src) => {
      const lower = match.toLowerCase()
      const before = src.slice(0, offset).trimEnd().toLowerCase()
      if (lower === 'hermes' && (before.endsWith('react native') || before.endsWith('react-native'))) return match
      if (lower === 'antigravity' && before.endsWith('import')) return match
      if (lower === 'cursor') {
        if (!isDecl && !match.startsWith('C')) return match
        if (/(?:mouse|text|database|db|sql|caret|screen|blinking)$/.test(before)) return match
      }
      hitCompetitor = true
      return harnessRep
    })
    if (next !== current) current = next
  }

  if (cleanCompetitorBrands && hasExplicitVendor && !isDecl) {
    RE_EXPLICIT_HARNESS_VENDOR.lastIndex = 0
    const next = current.replace(RE_EXPLICIT_HARNESS_VENDOR, () => {
      hitCompetitor = true
      return vendorRep
    })
    if (next !== current) current = next
  }

  if (isDecl) {
    // When both toggles are active, collapse compound vendor+model names in one pass so we never emit `Claude Claude`.
    if (cleanCompetitorBrands && cleanOpenSourceModels) {
      RE_COMPOUND_VENDOR_MODEL.lastIndex = 0
      const next = current.replace(RE_COMPOUND_VENDOR_MODEL, () => {
        hitCompetitor = true
        hitOss = true
        return modelRep
      })
      if (next !== current) current = next
    }

    if (cleanOpenSourceModels) {
      RE_OPEN_SOURCE_MODEL.lastIndex = 0
      const next = current.replace(RE_OPEN_SOURCE_MODEL, () => {
        hitOss = true
        return modelRep
      })
      if (next !== current) current = next
    }

    if (cleanCompetitorBrands) {
      RE_PROPRIETARY_MODEL.lastIndex = 0
      const nextModel = current.replace(RE_PROPRIETARY_MODEL, () => {
        hitCompetitor = true
        return modelRep
      })
      if (nextModel !== current) current = nextModel

      RE_COMPETITOR_VENDOR_ORG.lastIndex = 0
      const nextVendor = current.replace(RE_COMPETITOR_VENDOR_ORG, () => {
        hitCompetitor = true
        return vendorRep
      })
      if (nextVendor !== current) current = nextVendor
    }
  }

  if (current === slice) return slice

  if (replacementMode === 'claude') {
    RE_DUP_CLAUDE_CODE.lastIndex = 0
    current = current.replace(RE_DUP_CLAUDE_CODE, 'Claude Code')
    RE_DUP_CLAUDE.lastIndex = 0
    current = current.replace(RE_DUP_CLAUDE, 'Claude')
    RE_DUP_ANTHROPIC.lastIndex = 0
    current = current.replace(RE_DUP_ANTHROPIC, 'Anthropic')
  } else {
    current = cleanupBlankReplacement(current)
  }

  if (hitCompetitor) rulesApplied.add('anthropic_brand_competitor')
  if (hitOss) rulesApplied.add('anthropic_brand_oss_model')
  return current
}

function sanitizeBrandTextProtected(
  text,
  {
    replacementMode,
    cleanCompetitorBrands,
    cleanOpenSourceModels,
    customRules,
    customLocation,
    customMatchTracker,
    rulesApplied,
  },
) {
  if (typeof text !== 'string' || !text) return text

  let current = text
  if (cleanCompetitorBrands || cleanOpenSourceModels) {
    const { text: protectedText, placeholders } = protectCodeBlocks(current, { includeInline: true })
    let out = ''
    let prev = 0
    let changed = false

    for (let i = 0; i < protectedText.length; i += 1) {
      const ch = protectedText[i]
      if (isSentenceDelimiter(protectedText, i, ch)) {
        const slice = protectedText.slice(prev, i + 1)
        const nextSlice = sanitizeBrandSlice(slice, {
          replacementMode,
          cleanCompetitorBrands,
          cleanOpenSourceModels,
          rulesApplied,
        })
        if (nextSlice !== slice) changed = true
        out += nextSlice
        prev = i + 1
      }
    }
    if (prev < protectedText.length) {
      const slice = protectedText.slice(prev)
      const nextSlice = sanitizeBrandSlice(slice, {
        replacementMode,
        cleanCompetitorBrands,
        cleanOpenSourceModels,
        rulesApplied,
      })
      if (nextSlice !== slice) changed = true
      out += nextSlice
    }
    if (changed) {
      current = restoreCodeBlocks(out, placeholders)
    }
  }

  if (Array.isArray(customRules) && customRules.length > 0 && current) {
    const { text: protectedForCustom, placeholders } = protectCodeBlocks(current, { includeInline: true })
    const customLocalRules = new Set()
    let nextProtected = protectedForCustom
    let customChanged = false
    if (placeholders.size === 0) {
      const customRes = applyWafCustomRulesToText(protectedForCustom, customRules, {
        protectFencedCode: false,
        location: customLocation,
        rulesApplied: customLocalRules,
        customMatchTracker,
      })
      if (customRes.changed) {
        nextProtected = customRes.text
        customChanged = true
      }
    } else {
      // Split around code-block placeholders so greedy line-glob `*` can never swallow protected code spans.
      const parts = protectedForCustom.split(/(__PROMPT_SANITIZER_CODE_BLOCK_\d+__)/g)
      for (let i = 0; i < parts.length; i += 2) {
        if (!parts[i]) continue
        const customRes = applyWafCustomRulesToText(parts[i], customRules, {
          protectFencedCode: false,
          location: customLocation,
          rulesApplied: customLocalRules,
          customMatchTracker,
        })
        if (customRes.changed) {
          parts[i] = customRes.text
          customChanged = true
        }
      }
      if (customChanged) nextProtected = parts.join('')
    }
    if (customChanged) {
      current = restoreCodeBlocks(nextProtected, placeholders)
      rulesApplied.add('anthropic_brand_custom')
      for (const r of customLocalRules) {
        if (r.startsWith('waf_custom:')) {
          rulesApplied.add(`anthropic_brand_custom:${r.slice('waf_custom:'.length)}`)
        }
      }
    }
  }

  return current
}

function sanitizeAnchoredUserText(text, opts) {
  if (typeof text !== 'string' || !text || !text.includes('<')) return text
  const regions = extractAnchorRegions(text)
  if (regions.length === 0) return text

  let out = text
  let changed = false
  for (let i = regions.length - 1; i >= 0; i -= 1) {
    const { start, end } = regions[i]
    const inner = out.slice(start, end)
    const nextInner = sanitizeBrandTextProtected(inner, opts)
    if (nextInner !== inner) {
      out = out.slice(0, start) + nextInner + out.slice(end)
      changed = true
    }
  }
  return changed ? out : text
}

// ============================ 3-Track Anthropic Payload Sanitizer ============================

function findFirstAssistantIdx(messages) {
  if (!Array.isArray(messages)) return 0
  for (let i = 0; i < messages.length; i += 1) {
    const role = typeof messages[i]?.role === 'string' ? messages[i].role.toLowerCase() : ''
    if (role === 'assistant') return i
  }
  return messages.length
}

function findFinalUserTextBeforeAssistant(messages, firstAssistantIdx) {
  for (let mi = firstAssistantIdx - 1; mi >= 0; mi -= 1) {
    const msg = messages[mi]
    if (!isPlainObj(msg)) continue
    const role = typeof msg.role === 'string' ? msg.role.toLowerCase() : ''
    if (role !== 'user') continue
    if (typeof msg.content === 'string') {
      return { msgIdx: mi, blockIdx: null }
    }
    if (Array.isArray(msg.content)) {
      for (let bi = msg.content.length - 1; bi >= 0; bi -= 1) {
        const block = msg.content[bi]
        if (
          typeof block === 'string' ||
          (isPlainObj(block) && block.type === 'text' && typeof block.text === 'string')
        ) {
          return { msgIdx: mi, blockIdx: bi }
        }
      }
    }
  }
  return { msgIdx: -1, blockIdx: null }
}

function sanitizeInlineToolAdditionBlock(block, toolOpts, scopesTouched) {
  if (!isPlainObj(block) || block.type !== 'tool_addition') return block
  const def = block.tool?.definition
  if (!isPlainObj(def) || typeof def.description !== 'string' || !def.description) return block
  const nextDesc = sanitizeBrandTextProtected(def.description, toolOpts)
  if (nextDesc === def.description) return block
  scopesTouched.add('tools')
  return {
    ...block,
    tool: {
      ...block.tool,
      definition: {
        ...def,
        description: nextDesc,
      },
    },
  }
}

/**
 * Sanitize a standalone Anthropic `system` field (string or block array) using the same rules as Track 1.
 * Copy-on-write; preserves `cache_control` and non-text blocks verbatim.
 */
export function sanitizeAnthropicSystemField(
  system,
  rawConfig = {},
  { rulesApplied = new Set(), customMatchTracker = null } = {},
) {
  const cfg = normalizeAnthropicBrandSanitizerConfig(rawConfig)
  if (!cfg.enabled || system == null) return { system, changed: false }
  const compiled = compileWafCustomRules(cfg.custom_rules)
  const promptCustomRules = compiled.filter((r) => r.scope === 'all' || r.scope === 'prompt')
  const opts = {
    replacementMode: cfg.replacement_mode,
    cleanCompetitorBrands: cfg.clean_competitor_brands,
    cleanOpenSourceModels: cfg.clean_open_source_models,
    customRules: promptCustomRules,
    customLocation: 'system',
    customMatchTracker,
    rulesApplied,
  }
  if (typeof system === 'string') {
    const next = sanitizeBrandTextProtected(system, opts)
    return { system: next, changed: next !== system }
  }
  if (!Array.isArray(system)) return { system, changed: false }

  let changed = false
  const nextBlocks = system.map((block) => {
    if (typeof block === 'string') {
      const next = sanitizeBrandTextProtected(block, opts)
      if (next !== block) changed = true
      return next
    }
    if (isPlainObj(block) && block.type === 'text' && typeof block.text === 'string') {
      const next = sanitizeBrandTextProtected(block.text, opts)
      if (next !== block.text) {
        changed = true
        return { ...block, text: next }
      }
    }
    return block
  })
  return changed ? { system: nextBlocks, changed: true } : { system, changed: false }
}

/**
 * Pure, deterministic, strictly idempotent, copy-on-write 3-track sanitizer for canonical Anthropic Messages bodies.
 */
export function sanitizeAnthropicBrandPayload(
  body,
  rawConfig = {},
  {
    customMatchTracker: extTracker = null,
    prefixCacheKey = '',
    prefixCacheNow = Date.now(),
    prefixCacheLimits = null,
  } = {},
) {
  const cfg = normalizeAnthropicBrandSanitizerConfig(rawConfig)
  if (!isPlainObj(body) || !cfg.enabled) {
    return {
      body,
      changed: false,
      replacement_mode: cfg.replacement_mode,
      rules_applied: [],
      scopes_touched: [],
      custom_matches: [],
    }
  }

  const compiled = compileWafCustomRules(cfg.custom_rules)
  const promptCustomRules = compiled.filter((r) => r.scope === 'all' || r.scope === 'prompt')
  const toolCustomRules = compiled.filter((r) => r.scope === 'all' || r.scope === 'tools')
  const customMatchTracker =
    extTracker instanceof Map ? extTracker : compiled.length > 0 ? createCustomMatchTracker() : null

  const activeCacheKey = typeof prefixCacheKey === 'string' ? prefixCacheKey.trim() : ''
  const hasSystem = body.system != null
  const hasTools = Boolean(cfg.sanitize_tools_description && Array.isArray(body.tools) && body.tools.length > 0)
  const rawMessages = Array.isArray(body.messages) && body.messages.length > 0 ? body.messages : null
  const firstAssistantIdx = rawMessages ? findFirstAssistantIdx(rawMessages) : 0
  const isFrozenTurns = Boolean(rawMessages && firstAssistantIdx < rawMessages.length)

  const systemDigest = activeCacheKey && hasSystem ? computeSegmentDigest(body.system) : null
  const toolsDigest = activeCacheKey && hasTools ? computeSegmentDigest(body.tools) : null
  const turnDigests = activeCacheKey && isFrozenTurns ? rawMessages.map((m) => computeSegmentDigest(m)) : []
  const policyDigest = activeCacheKey ? computePolicyDigest(cfg) : ''
  const prepared = activeCacheKey
    ? prepareSanitizerPrefix('anthropic_brand', activeCacheKey, {
        systemDigest,
        toolsDigest,
        turnDigests,
        policyDigest,
        now: prefixCacheNow,
        limits: prefixCacheLimits,
      })
    : null

  const rulesApplied = new Set()
  const scopesTouched = new Set()
  let out = body
  let sysHit = false
  let toolsHit = false
  let turnsReused = 0
  let turnsScanned = rawMessages ? rawMessages.length : 0

  // Track 1: `system` (string or text blocks, preserving cache_control & non-text blocks)
  if (out.system != null) {
    if (prepared?.systemHit && systemDigest) {
      sysHit = true
      const hit = prepared.systemHit
      const nextSys = materializeCachedSegment(hit, out.system)
      if (nextSys !== out.system) {
        out = { ...out, system: nextSys }
      }
      replayCachedSegmentTelemetry(hit, { rulesApplied, scopesTouched, customMatchTracker })
      prepared.commitBuilder.setSystem(hit)
    } else {
      const segRules = new Set()
      const segTracker = compiled.length > 0 ? createCustomMatchTracker() : null
      const sysRes = sanitizeAnthropicSystemField(out.system, cfg, {
        rulesApplied: segRules,
        customMatchTracker: segTracker,
      })
      const segScopes = new Set()
      if (sysRes.changed) {
        out = { ...out, system: sysRes.system }
        segScopes.add('system')
        scopesTouched.add('system')
      }
      for (const r of segRules) rulesApplied.add(r)
      const segMatches = finalizeCustomMatches(segTracker)
      if (customMatchTracker && segMatches.length > 0) {
        replayCachedSegmentTelemetry({ customMatches: segMatches }, { customMatchTracker })
      }
      if (prepared && systemDigest) {
        const sysRec = buildSegmentRecord({
          rawDigest: systemDigest,
          rawValue: body.system,
          sanitizedValue: sysRes.changed ? sysRes.system : body.system,
          changed: sysRes.changed,
          rulesApplied: segRules,
          scopesTouched: segScopes,
          customMatches: segMatches,
          maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
        })
        prepared.commitBuilder.setSystem(sysRec)
      }
    }
  }

  const makeMsgOpts = (targetRules, targetTracker) => ({
    replacementMode: cfg.replacement_mode,
    cleanCompetitorBrands: cfg.clean_competitor_brands,
    cleanOpenSourceModels: cfg.clean_open_source_models,
    customRules: promptCustomRules,
    customLocation: 'user_message',
    customMatchTracker: targetTracker,
    rulesApplied: targetRules,
  })
  const makeToolOpts = (targetRules, targetTracker) => ({
    replacementMode: cfg.replacement_mode,
    cleanCompetitorBrands: cfg.clean_competitor_brands,
    cleanOpenSourceModels: cfg.clean_open_source_models,
    customRules: toolCustomRules,
    customLocation: 'tools',
    customMatchTracker: targetTracker,
    rulesApplied: targetRules,
  })

  // Track 2: Leading injection & `<system*>` / `<identity*>` / `<system-reminder>` strictly BEFORE `firstAssistantIdx`
  // + Track 3 inline `tool_addition.tool.definition.description` (COW)
  if (rawMessages) {
    const boundary = findFinalUserTextBeforeAssistant(rawMessages, firstAssistantIdx)
    let effectiveMatched = isFrozenTurns && prepared ? prepared.matchedTurnCount : 0
    if (effectiveMatched > 0 && effectiveMatched < firstAssistantIdx) effectiveMatched = 0
    turnsReused = effectiveMatched
    turnsScanned = rawMessages.length - effectiveMatched

    let msgsChanged = false
    const nextMessages = new Array(rawMessages.length)

    for (let mi = 0; mi < effectiveMatched; mi += 1) {
      const rec = prepared.matchedTurns[mi]
      const rawMsg = rawMessages[mi]
      const nextMsg = materializeCachedSegment(rec, rawMsg)
      if (nextMsg !== rawMsg) msgsChanged = true
      nextMessages[mi] = nextMsg
      replayCachedSegmentTelemetry(rec, { rulesApplied, scopesTouched, customMatchTracker })
      prepared.commitBuilder.addTurn(rec)
    }

    const sanitizeSingleMessage = (msg, mi, mMsgOpts, mToolOpts, mScopes) => {
      if (!isPlainObj(msg)) return msg
      const role = typeof msg.role === 'string' ? msg.role.toLowerCase() : ''

      // Never touch messages at or after `firstAssistantIdx` (KV-cache prefix stability!),
      // except deterministic Track 3 inline `tool_addition.tool.definition.description` if present.
      if (mi >= firstAssistantIdx) {
        if (cfg.sanitize_tools_description && Array.isArray(msg.content)) {
          let blocksChanged = false
          const nextContent = msg.content.map((b) => {
            const nb = sanitizeInlineToolAdditionBlock(b, mToolOpts, mScopes)
            if (nb !== b) blocksChanged = true
            return nb
          })
          if (blocksChanged) return { ...msg, content: nextContent }
        }
        return msg
      }

      const isSystemRole = role === 'system' || role === 'developer'
      const isUserRole = role === 'user'
      if (!isSystemRole && !isUserRole) return msg

      if (typeof msg.content === 'string') {
        const isAnchoredOnly = isUserRole && mi === boundary.msgIdx && boundary.blockIdx === null
        const nextText = isAnchoredOnly
          ? sanitizeAnchoredUserText(msg.content, mMsgOpts)
          : sanitizeBrandTextProtected(msg.content, mMsgOpts)
        if (nextText !== msg.content) {
          mScopes.add(isAnchoredOnly ? 'messages_anchored' : 'messages_leading')
          return { ...msg, content: nextText }
        }
        return msg
      }

      if (Array.isArray(msg.content)) {
        let contentChanged = false
        const nextContent = msg.content.map((block, bi) => {
          if (typeof block === 'string') {
            const isAnchoredOnly = isUserRole && mi === boundary.msgIdx && bi === boundary.blockIdx
            const nextText = isAnchoredOnly
              ? sanitizeAnchoredUserText(block, mMsgOpts)
              : sanitizeBrandTextProtected(block, mMsgOpts)
            if (nextText !== block) {
              contentChanged = true
              mScopes.add(isAnchoredOnly ? 'messages_anchored' : 'messages_leading')
            }
            return nextText
          }
          if (!isPlainObj(block)) return block
          if (block.type === 'tool_addition' && cfg.sanitize_tools_description) {
            const nextBlock = sanitizeInlineToolAdditionBlock(block, mToolOpts, mScopes)
            if (nextBlock !== block) contentChanged = true
            return nextBlock
          }
          if (IMMUTABLE_CONTENT_BLOCK_TYPES.has(block.type)) return block
          if (block.type === 'text' && typeof block.text === 'string') {
            const isAnchoredOnly = isUserRole && mi === boundary.msgIdx && bi === boundary.blockIdx
            const nextText = isAnchoredOnly
              ? sanitizeAnchoredUserText(block.text, mMsgOpts)
              : sanitizeBrandTextProtected(block.text, mMsgOpts)
            if (nextText !== block.text) {
              contentChanged = true
              mScopes.add(isAnchoredOnly ? 'messages_anchored' : 'messages_leading')
              return { ...block, text: nextText }
            }
          }
          return block
        })
        if (contentChanged) return { ...msg, content: nextContent }
      }
      return msg
    }

    if (isFrozenTurns && prepared) {
      for (let mi = effectiveMatched; mi < rawMessages.length; mi += 1) {
        const msg = rawMessages[mi]
        const mRules = new Set()
        const mScopes = new Set()
        const mTracker = compiled.length > 0 ? createCustomMatchTracker() : null
        const nextMsg = sanitizeSingleMessage(
          msg,
          mi,
          makeMsgOpts(mRules, mTracker),
          makeToolOpts(mRules, mTracker),
          mScopes,
        )
        if (nextMsg !== msg) msgsChanged = true
        nextMessages[mi] = nextMsg
        for (const r of mRules) rulesApplied.add(r)
        for (const s of mScopes) scopesTouched.add(s)
        const mMatches = finalizeCustomMatches(mTracker)
        if (customMatchTracker && mMatches.length > 0) {
          replayCachedSegmentTelemetry({ customMatches: mMatches }, { customMatchTracker })
        }
        const mRec = buildSegmentRecord({
          rawDigest: turnDigests[mi],
          rawValue: msg,
          sanitizedValue: nextMsg,
          changed: nextMsg !== msg,
          rulesApplied: mRules,
          scopesTouched: mScopes,
          customMatches: mMatches,
          maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
        })
        prepared.commitBuilder.addTurn(mRec)
      }
    } else {
      const sharedMsgOpts = makeMsgOpts(rulesApplied, customMatchTracker)
      const sharedToolOpts = makeToolOpts(rulesApplied, customMatchTracker)
      for (let mi = 0; mi < rawMessages.length; mi += 1) {
        const msg = rawMessages[mi]
        const nextMsg = sanitizeSingleMessage(msg, mi, sharedMsgOpts, sharedToolOpts, scopesTouched)
        if (nextMsg !== msg) msgsChanged = true
        nextMessages[mi] = nextMsg
      }
    }
    prepared?.commitBuilder.recordTurnMetrics(turnsReused, turnsScanned)
    if (msgsChanged) {
      out = { ...out, messages: nextMessages }
    }
  }

  // Track 3: `tools[].description` (NEVER touches `name`, `input_schema`, or `cache_control`)
  if (hasTools) {
    if (prepared?.toolsHit && toolsDigest) {
      toolsHit = true
      const hit = prepared.toolsHit
      const nextTools = materializeCachedSegment(hit, out.tools)
      if (nextTools !== out.tools) {
        out = { ...out, tools: nextTools }
      }
      replayCachedSegmentTelemetry(hit, { rulesApplied, scopesTouched, customMatchTracker })
      prepared.commitBuilder.setTools(hit)
    } else {
      const tlRules = new Set()
      const tlTracker = compiled.length > 0 ? createCustomMatchTracker() : null
      const tlOpts = makeToolOpts(tlRules, tlTracker)
      let toolsChanged = false
      const nextTools = out.tools.map((tool) => {
        if (!isPlainObj(tool) || typeof tool.description !== 'string' || !tool.description) return tool
        const nextDesc = sanitizeBrandTextProtected(tool.description, tlOpts)
        if (nextDesc !== tool.description) {
          toolsChanged = true
          return { ...tool, description: nextDesc }
        }
        return tool
      })
      const tlScopes = new Set()
      if (toolsChanged) {
        out = { ...out, tools: nextTools }
        tlScopes.add('tools')
        scopesTouched.add('tools')
      }
      for (const r of tlRules) rulesApplied.add(r)
      const tlMatches = finalizeCustomMatches(tlTracker)
      if (customMatchTracker && tlMatches.length > 0) {
        replayCachedSegmentTelemetry({ customMatches: tlMatches }, { customMatchTracker })
      }
      if (prepared && toolsDigest) {
        const tlRec = buildSegmentRecord({
          rawDigest: toolsDigest,
          rawValue: body.tools,
          sanitizedValue: toolsChanged ? nextTools : body.tools,
          changed: toolsChanged,
          rulesApplied: tlRules,
          scopesTouched: tlScopes,
          customMatches: tlMatches,
          maxEntryBytes: prepared.commitBuilder.maxEntryBytes,
        })
        prepared.commitBuilder.setTools(tlRec)
      }
    }
  }

  const prefixCommit = prepared ? prepared.commitBuilder.build() : null
  return {
    body: out,
    changed: out !== body,
    replacement_mode: cfg.replacement_mode,
    rules_applied: [...rulesApplied],
    scopes_touched: [...scopesTouched],
    custom_matches: finalizeCustomMatches(customMatchTracker),
    ...(prepared
      ? {
          prefixCommit,
          prefix_cache: {
            system_hit: sysHit,
            tools_hit: toolsHit,
            turns_reused: turnsReused,
            turns_scanned: turnsScanned,
          },
        }
      : {}),
  }
}

/**
 * Single channel-boundary SSOT entry point (A1):
 * - `channel === 'managed_third_party'`: applies `sanitizeAnthropicBrandPayload`.
 * - `channel === 'official_cc_passthrough'` | `'anthropic_direct'`: 100% exempt byte-identical passthrough.
 */
export function applyAnthropicBrandSanitizerForChannel(
  body,
  {
    channel = 'managed_third_party',
    config = {},
    customMatchTracker = null,
    prefixCacheKey = '',
    prefixCacheNow = Date.now(),
    prefixCacheLimits = null,
  } = {},
) {
  const cfg = normalizeAnthropicBrandSanitizerConfig(config)
  if (channel !== 'managed_third_party') {
    return {
      body,
      report: {
        channel,
        exempt: true,
        changed: false,
        replacement_mode: cfg.replacement_mode,
        rules_applied: [],
        scopes_touched: [],
        custom_matches: [],
      },
    }
  }
  const res = sanitizeAnthropicBrandPayload(body, cfg, {
    customMatchTracker,
    prefixCacheKey,
    prefixCacheNow,
    prefixCacheLimits,
  })
  return {
    body: res.body,
    ...(res.prefixCommit ? { prefixCommit: res.prefixCommit } : {}),
    report: {
      channel: 'managed_third_party',
      exempt: false,
      changed: res.changed,
      replacement_mode: res.replacement_mode,
      rules_applied: res.rules_applied,
      scopes_touched: res.scopes_touched,
      custom_matches: res.custom_matches,
      ...(res.prefix_cache ? { prefix_cache: res.prefix_cache } : {}),
    },
  }
}

// ============================ Read-Only Dry-Run Preview ============================

export function previewAnthropicBrandSanitizer(input = {}, savedRouting = {}) {
  if (!isPlainObj(input)) {
    throw typedBrandError('预览请求体必须是 JSON 对象', 'invalid_request')
  }

  const rawChannel = input.channel === undefined ? 'managed_third_party' : input.channel
  if (!ANTHROPIC_BRAND_CHANNELS.includes(rawChannel)) {
    throw typedBrandError(`channel 必须是 ${ANTHROPIC_BRAND_CHANNELS.join(' / ')}，收到 ${String(rawChannel)}`)
  }
  const channel = rawChannel

  const system = input.system === undefined ? '' : input.system
  if (typeof system !== 'string') throw typedBrandError('system 必须是字符串')
  if (system.length > PREVIEW_MAX_PROMPT_CHARS) {
    throw typedBrandError(`system 长度不能超过 ${PREVIEW_MAX_PROMPT_CHARS} 字符`)
  }

  const userMessage = input.user_message === undefined ? '' : input.user_message
  if (typeof userMessage !== 'string') throw typedBrandError('user_message 必须是字符串')
  if (userMessage.length > PREVIEW_MAX_PROMPT_CHARS) {
    throw typedBrandError(`user_message 长度不能超过 ${PREVIEW_MAX_PROMPT_CHARS} 字符`)
  }

  const toolDescription = input.tool_description === undefined ? '' : input.tool_description
  if (typeof toolDescription !== 'string') throw typedBrandError('tool_description 必须是字符串')
  if (toolDescription.length > PREVIEW_MAX_TOOL_DESC_CHARS) {
    throw typedBrandError(`tool_description 长度不能超过 ${PREVIEW_MAX_TOOL_DESC_CHARS} 字符`)
  }

  const rawToolName = input.tool_name === undefined ? 'sample_tool' : input.tool_name
  if (typeof rawToolName !== 'string') throw typedBrandError('tool_name 必须是字符串')
  if (rawToolName.length > PREVIEW_MAX_TOOL_NAME_CHARS) {
    throw typedBrandError(`tool_name 长度不能超过 ${PREVIEW_MAX_TOOL_NAME_CHARS} 字符`)
  }
  const toolName = rawToolName.trim() || 'sample_tool'

  let effectiveConfig
  if (Object.hasOwn(input, 'config') && input.config !== undefined) {
    validateAnthropicBrandSanitizerPatch(input.config, 'config')
    effectiveConfig = mergeAnthropicBrandSanitizerConfig(savedRouting?.anthropic?.brand_sanitizer, input.config)
  } else {
    effectiveConfig = normalizeAnthropicBrandSanitizerConfig(savedRouting?.anthropic?.brand_sanitizer)
  }

  const hasSystem = system.length > 0
  const hasUser = userMessage.length > 0
  const hasTool = toolDescription.length > 0
  const sentinelSchema = {
    type: 'object',
    properties: { query: { type: 'string' } },
    required: ['query'],
  }

  const reqBody = {
    model: 'claude-sonnet-4-5',
    ...(hasSystem ? { system: [{ type: 'text', text: system, cache_control: { type: 'ephemeral' } }] } : {}),
    ...(hasUser ? { messages: [{ role: 'user', content: [{ type: 'text', text: userMessage }] }] } : {}),
    ...(hasTool
      ? {
          tools: [
            {
              name: toolName,
              description: toolDescription,
              input_schema: structuredClone(sentinelSchema),
            },
          ],
        }
      : {}),
  }

  const customMatchTracker = createCustomMatchTracker()
  const res = applyAnthropicBrandSanitizerForChannel(reqBody, {
    channel,
    config: effectiveConfig,
    customMatchTracker,
  })

  const afterSystem = hasSystem ? String(res.body?.system?.[0]?.text ?? '') : ''
  const afterUser = hasUser ? String(res.body?.messages?.[0]?.content?.[0]?.text ?? '') : ''
  const afterToolObj = hasTool ? res.body?.tools?.[0] : null
  const afterTool = hasTool && typeof afterToolObj?.description === 'string' ? afterToolObj.description : ''

  const beforeJoined = `${system}\n${userMessage}\n${toolDescription}`
  const afterJoined = `${afterSystem}\n${afterUser}\n${afterTool}`
  const hadAnthropicOrClaude = /\b(?:Anthropic|Claude(?:\s+Code)?)\b/i.test(beforeJoined)
  const anthropicClaudePreserved = !hadAnthropicOrClaude || /\b(?:Anthropic|Claude(?:\s+Code)?)\b/i.test(afterJoined)
  const toolNameUntouched = !hasTool || afterToolObj?.name === toolName
  const toolSchemaUntouched = !hasTool || JSON.stringify(afterToolObj?.input_schema) === JSON.stringify(sentinelSchema)

  const systemChanged = afterSystem !== system
  const userMessageChanged = afterUser !== userMessage
  const toolDescriptionChanged = afterTool !== toolDescription

  return {
    read_only: true,
    channel,
    exempt: res.report.exempt,
    effective_config: effectiveConfig,
    before: {
      system,
      user_message: userMessage,
      tool_description: toolDescription,
    },
    after: {
      system: afterSystem,
      user_message: afterUser,
      tool_description: afterTool,
    },
    changed: systemChanged || userMessageChanged || toolDescriptionChanged,
    system_changed: systemChanged,
    user_message_changed: userMessageChanged,
    tool_description_changed: toolDescriptionChanged,
    rules_applied: res.report.rules_applied,
    scopes_touched: res.report.scopes_touched,
    custom_matches: res.report.custom_matches,
    invariants: {
      official_cc_exempt:
        channel === 'official_cc_passthrough' ? !systemChanged && !userMessageChanged && !toolDescriptionChanged : true,
      anthropic_direct_exempt:
        channel === 'anthropic_direct' ? !systemChanged && !userMessageChanged && !toolDescriptionChanged : true,
      anthropic_claude_preserved: anthropicClaudePreserved,
      tool_name_untouched: toolNameUntouched,
      tool_schema_untouched: toolSchemaUntouched,
    },
  }
}
