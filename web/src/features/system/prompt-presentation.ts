import type { PersonaPreset } from '@/types/panel-routing'

export const PREVIEW_MODEL_OPTIONS: readonly {
  id: string
  shape: 'lean' | 'full'
  tag: string
}[] = [
  { id: 'claude-sonnet-5-6', shape: 'lean', tag: '5.6 Lean' },
  { id: 'claude-opus-5-6', shape: 'lean', tag: '5.6 Lean' },
  { id: 'claude-sonnet-5-5', shape: 'lean', tag: '5.5 Lean' },
  { id: 'claude-opus-5-5', shape: 'lean', tag: '5.5 Lean' },
  { id: 'claude-haiku-5-5', shape: 'lean', tag: '5.5 Lean' },
  { id: 'claude-fable-5-2', shape: 'lean', tag: '5.2 Lean' },
  { id: 'claude-opus-5', shape: 'lean', tag: '5.0 Lean' },
  { id: 'claude-mythos-5', shape: 'lean', tag: '5.0 Lean' },
  { id: 'claude-opus-4-6', shape: 'full', tag: '4.x Full' },
  { id: 'claude-sonnet-4-6', shape: 'full', tag: '4.x Full' },
  { id: 'claude-haiku-4-5', shape: 'full', tag: '4.x Full' },
]

const ANTHROPIC_MODE_META: Record<
  PersonaPreset,
  { label: string; summary: string }
> = {
  official: {
    label: '官方提示词',
    summary: '身份句，核心提示词、行为指引与环境默认关闭',
  },
  official_full: {
    label: '完整官方提示词',
    summary: '身份 + 核心提示词 + 行为指引 + 运行环境（按模型匹配 5.5 / 4.x）',
  },
  zero: {
    label: '0注入',
    summary: '不注入系统块，业务 system 原样透传',
  },
  custom: {
    label: '自定义',
    summary: '只发送调用方自己的 system，不带官方提示词',
  },
}

export const ANTHROPIC_MODE_OPTIONS: readonly {
  value: PersonaPreset
  label: string
  summary: string
}[] = [
  { value: 'official', ...ANTHROPIC_MODE_META.official },
  { value: 'official_full', ...ANTHROPIC_MODE_META.official_full },
  { value: 'zero', ...ANTHROPIC_MODE_META.zero },
  { value: 'custom', ...ANTHROPIC_MODE_META.custom },
]

export function anthropicPresetLabel(preset: PersonaPreset): string {
  return (
    ANTHROPIC_MODE_META[preset]?.label || ANTHROPIC_MODE_META.official.label
  )
}

const LABELS: Record<string, [string, string]> = {
  billing: ['计费归因', '保留请求所需的计费标识'],
  identity: [
    '身份',
    "You are Claude Code, Anthropic's official CLI for Claude.",
  ],
  harness: ['核心提示词', '工作方式、工具使用与执行规则'],
  guidance: ['行为指引', '交互规范与记忆指引'],
  caller_system: ['调用方提示词', '追加请求中的 system 内容'],
  env: ['运行环境', '工作目录、平台与终端信息'],
  env_extra: ['模型附加句', '当前模型的补充说明'],
  env_instructions: ['长环境说明', '工具、Agent、MCP 与 Skills 环境指引'],
  env_timezone: ['槽位时区', '附加槽位时区行（Timezone）'],
  env_locale: ['槽位语言', '附加槽位语言行（Language）'],
}

export function promptBlockLabel(id: string): [string, string] {
  return LABELS[id] || ['自定义提示词', '自定义注入内容']
}

export type PromptLayerCategory =
  | 'billing'
  | 'identity'
  | 'core'
  | 'guidance'
  | 'environment'
  | 'caller'
  | 'custom'

export function promptBlockCategory(id: string): PromptLayerCategory {
  if (id === 'billing') return 'billing'
  if (id === 'identity') return 'identity'
  if (id === 'harness') return 'core'
  if (id === 'guidance') return 'guidance'
  if (/^env(_|$)/.test(id)) return 'environment'
  if (id === 'caller_system') return 'caller'
  return 'custom'
}

export type SplitPreviewBlock =
  | { kind: 'short'; head: string }
  | { kind: 'lines'; head: string; tail: string }
  | { kind: 'inline'; excerpt: string; full: string }

const LONG_BLOCK_CHAR_LIMIT = 240
const LONG_BLOCK_LINE_LIMIT = 4

export function splitLongPreviewBlock(text: string): SplitPreviewBlock {
  const lines = text.split('\n')
  if (
    text.length <= LONG_BLOCK_CHAR_LIMIT &&
    lines.length <= LONG_BLOCK_LINE_LIMIT
  ) {
    return { kind: 'short', head: text }
  }
  if (lines.length > LONG_BLOCK_LINE_LIMIT) {
    const head = lines.slice(0, LONG_BLOCK_LINE_LIMIT).join('\n')
    const tail = lines.slice(LONG_BLOCK_LINE_LIMIT).join('\n')
    if (tail.length === 0 && head.length <= LONG_BLOCK_CHAR_LIMIT) {
      return { kind: 'short', head: text }
    }
    if (head.length <= LONG_BLOCK_CHAR_LIMIT + 80 && tail.length > 0) {
      return { kind: 'lines', head, tail }
    }
  }
  const slice = text.slice(0, LONG_BLOCK_CHAR_LIMIT)
  const lastSpace = slice.search(/\s+\S*$/)
  const cut =
    lastSpace > Math.floor(LONG_BLOCK_CHAR_LIMIT * 0.6)
      ? lastSpace
      : LONG_BLOCK_CHAR_LIMIT
  return {
    kind: 'inline',
    excerpt: `${text.slice(0, cut).trimEnd()}…`,
    full: text,
  }
}

export function nextTabIndexForKey(
  key: string,
  currentIndex: number,
  count: number
): number | null {
  if (count <= 0) return null
  if (key === 'ArrowRight' || key === 'ArrowDown')
    return (currentIndex + 1) % count
  if (key === 'ArrowLeft' || key === 'ArrowUp')
    return (currentIndex - 1 + count) % count
  if (key === 'Home') return 0
  if (key === 'End') return count - 1
  return null
}

export function handleSlidingTabKeyDown<T extends string>(
  event: { key: string; preventDefault: () => void },
  index: number,
  items: readonly { value: T }[],
  onChange: (value: T) => void,
  focusItem: (value: T) => void
): boolean {
  const nextIdx = nextTabIndexForKey(event.key, index, items.length)
  if (nextIdx === null) return false
  event.preventDefault()
  const next = items[nextIdx]
  onChange(next.value)
  focusItem(next.value)
  return true
}

export function handleRovingKeyDown<T>(
  event: {
    key: string
    preventDefault: () => void
    currentTarget: HTMLElement
  },
  index: number,
  values: readonly T[],
  onSelect: (value: T) => void,
  selector: '[role="radio"]' | '[role="tab"]' = '[role="radio"]'
): boolean {
  const nextIdx = nextTabIndexForKey(event.key, index, values.length)
  if (nextIdx === null) return false
  event.preventDefault()
  onSelect(values[nextIdx])
  const siblings =
    event.currentTarget.parentElement?.querySelectorAll<HTMLElement>(selector)
  siblings?.[nextIdx]?.focus()
  return true
}
