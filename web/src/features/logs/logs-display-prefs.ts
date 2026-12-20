import type { CSSProperties } from 'react'

export type LogsColumnId =
  | 'time'
  | 'user'
  | 'key'
  | 'sessionId'
  | 'ip'
  | 'provider'
  | 'model'
  | 'endpoint'
  | 'reasoningEffort'
  | 'tokens'
  | 'cache'
  | 'cost'
  | 'performance'
  | 'status'

export type LogsColumnWidths = Partial<Record<LogsColumnId, number>>

export type LogsColumnSpec = {
  id: LogsColumnId
  label: string
  minWidth: number
  defaultWidth: number
  maxWidth: number
  defaultFlex: number
}

export const LOGS_COLUMN_ORDER: readonly LogsColumnId[] = [
  'time',
  'user',
  'key',
  'sessionId',
  'ip',
  'provider',
  'model',
  'endpoint',
  'reasoningEffort',
  'tokens',
  'cache',
  'cost',
  'performance',
  'status',
] as const

/** 与 `virtualized-logs-table.tsx` 原有列比例（min-w / flex）一致的单一规格表。 */
export const LOGS_COLUMN_SPECS: Record<LogsColumnId, LogsColumnSpec> = {
  time: {
    id: 'time',
    label: '时间',
    minWidth: 68,
    defaultWidth: 88,
    maxWidth: 240,
    defaultFlex: 0.65,
  },
  user: {
    id: 'user',
    label: '用户',
    minWidth: 50,
    defaultWidth: 96,
    maxWidth: 280,
    defaultFlex: 0.8,
  },
  key: {
    id: 'key',
    label: '密钥',
    minWidth: 50,
    defaultWidth: 84,
    maxWidth: 280,
    defaultFlex: 0.6,
  },
  sessionId: {
    id: 'sessionId',
    label: '出站 Session',
    minWidth: 80,
    defaultWidth: 120,
    maxWidth: 420,
    defaultFlex: 0.8,
  },
  ip: {
    id: 'ip',
    label: 'IP',
    minWidth: 90,
    defaultWidth: 124,
    maxWidth: 280,
    defaultFlex: 0.8,
  },
  provider: {
    id: 'provider',
    label: '虚拟机',
    minWidth: 100,
    defaultWidth: 176,
    maxWidth: 520,
    defaultFlex: 1.5,
  },
  model: {
    id: 'model',
    label: '计费模型',
    minWidth: 100,
    defaultWidth: 168,
    maxWidth: 560,
    defaultFlex: 1.3,
  },
  endpoint: {
    id: 'endpoint',
    label: '端点',
    minWidth: 260,
    defaultWidth: 300,
    maxWidth: 640,
    defaultFlex: 1,
  },
  reasoningEffort: {
    id: 'reasoningEffort',
    label: '思考强度',
    minWidth: 84,
    defaultWidth: 100,
    maxWidth: 220,
    defaultFlex: 0.6,
  },
  tokens: {
    id: 'tokens',
    label: 'Tokens',
    minWidth: 74,
    defaultWidth: 96,
    maxWidth: 260,
    defaultFlex: 0.7,
  },
  cache: {
    id: 'cache',
    label: '缓存',
    minWidth: 92,
    defaultWidth: 108,
    maxWidth: 280,
    defaultFlex: 0.8,
  },
  cost: {
    id: 'cost',
    label: '成本',
    minWidth: 104,
    defaultWidth: 112,
    maxWidth: 260,
    defaultFlex: 0.6,
  },
  performance: {
    id: 'performance',
    label: '性能',
    minWidth: 156,
    defaultWidth: 164,
    maxWidth: 320,
    defaultFlex: 0.85,
  },
  status: {
    id: 'status',
    label: '状态',
    minWidth: 96,
    defaultWidth: 136,
    maxWidth: 380,
    defaultFlex: 0.95,
  },
}

const TABLE_MIN_WIDTH_FLOOR = 900
const TABLE_PADDING_ALLOWANCE = 16

function isValidColumnId(key: string): key is LogsColumnId {
  return Object.prototype.hasOwnProperty.call(LOGS_COLUMN_SPECS, key)
}

export function clampColumnWidth(col: LogsColumnId, width: number): number {
  const spec = LOGS_COLUMN_SPECS[col]
  if (typeof width !== 'number' || !Number.isFinite(width)) {
    return spec.defaultWidth
  }
  const rounded = Math.round(width)
  return Math.min(spec.maxWidth, Math.max(spec.minWidth, rounded))
}

export function getColumnLayoutStyle(
  col: LogsColumnId,
  customWidths?: LogsColumnWidths
): CSSProperties {
  const spec = LOGS_COLUMN_SPECS[col]
  const custom = customWidths?.[col]
  if (typeof custom === 'number' && Number.isFinite(custom)) {
    const px = clampColumnWidth(col, custom)
    return {
      width: px,
      minWidth: px,
      flex: `0 0 ${px}px`,
    }
  }
  return {
    minWidth: spec.minWidth,
    flex: `${spec.defaultFlex} 1 0%`,
  }
}

export function computeTableMinWidth(
  visibleCols: readonly LogsColumnId[],
  customWidths?: LogsColumnWidths
): number {
  let total = 0
  for (const col of visibleCols) {
    const spec = LOGS_COLUMN_SPECS[col]
    const custom = customWidths?.[col]
    if (typeof custom === 'number' && Number.isFinite(custom)) {
      total += clampColumnWidth(col, custom)
    } else {
      total += spec.minWidth
    }
  }
  return Math.max(
    TABLE_MIN_WIDTH_FLOOR,
    Math.round(total + TABLE_PADDING_ALLOWANCE)
  )
}

function columnWidthsStorageKey(userId: string): string {
  return `vm2api-column-widths:usage-logs:${userId}`
}

export function loadColumnWidths(userId: string): LogsColumnWidths {
  try {
    if (typeof localStorage === 'undefined') return {}
    const raw = localStorage.getItem(columnWidthsStorageKey(userId))
    if (raw == null) return {}
    const parsed: unknown = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return {}
    }
    const result: LogsColumnWidths = {}
    for (const [key, value] of Object.entries(
      parsed as Record<string, unknown>
    )) {
      if (
        isValidColumnId(key) &&
        typeof value === 'number' &&
        Number.isFinite(value)
      ) {
        result[key] = clampColumnWidth(key, value)
      }
    }
    return result
  } catch {
    return {}
  }
}

export function saveColumnWidths(
  userId: string,
  widths: LogsColumnWidths
): void {
  try {
    if (typeof localStorage === 'undefined') return
    const key = columnWidthsStorageKey(userId)
    const sanitized: LogsColumnWidths = {}
    for (const [col, value] of Object.entries(widths)) {
      if (
        isValidColumnId(col) &&
        typeof value === 'number' &&
        Number.isFinite(value)
      ) {
        sanitized[col] = clampColumnWidth(col, value)
      }
    }
    if (Object.keys(sanitized).length === 0) {
      localStorage.removeItem(key)
    } else {
      localStorage.setItem(key, JSON.stringify(sanitized))
    }
  } catch {
    // 隐私模式 / 配额满：本次会话内仍按内存状态生效。
  }
}

export type LogsFontSize = 'xs' | 'sm' | 'md' | 'lg'

export interface LogsFontSizeOption {
  id: LogsFontSize
  label: string
  px: number
  rowHeight: number
  mobileRowHeight: number
}

export const LOGS_FONT_SIZE_OPTIONS: readonly LogsFontSizeOption[] = [
  { id: 'xs', label: '紧凑', px: 11, rowHeight: 44, mobileRowHeight: 80 },
  { id: 'sm', label: '默认', px: 12, rowHeight: 52, mobileRowHeight: 88 },
  { id: 'md', label: '舒适', px: 13, rowHeight: 58, mobileRowHeight: 96 },
  { id: 'lg', label: '大号', px: 14, rowHeight: 66, mobileRowHeight: 104 },
] as const

const FONT_SIZE_BY_ID: Record<LogsFontSize, LogsFontSizeOption> =
  Object.fromEntries(
    LOGS_FONT_SIZE_OPTIONS.map((opt) => [opt.id, opt])
  ) as Record<LogsFontSize, LogsFontSizeOption>

function isValidFontSize(value: unknown): value is LogsFontSize {
  return (
    typeof value === 'string' &&
    Object.prototype.hasOwnProperty.call(FONT_SIZE_BY_ID, value)
  )
}

export function getLogsRowHeights(fontSize: LogsFontSize): {
  desktop: number
  mobile: number
} {
  const option = isValidFontSize(fontSize)
    ? FONT_SIZE_BY_ID[fontSize]
    : FONT_SIZE_BY_ID.sm
  return {
    desktop: option.rowHeight,
    mobile: option.mobileRowHeight,
  }
}

export type LogsColorTheme = 'default' | 'ops' | 'claude' | 'openai' | 'gemini'

export interface LogsColorThemeOption {
  id: LogsColorTheme
  label: string
  group: 'project' | 'brand'
  description: string
  swatch: string
  accentSwatch: string
}

export const LOGS_COLOR_THEME_OPTIONS: readonly LogsColorThemeOption[] = [
  {
    id: 'default',
    label: '项目默认',
    group: 'project',
    description: '控制台青绿配色，与主界面视觉一致',
    swatch: 'oklch(0.52 0.115 157)',
    accentSwatch: 'oklch(0.955 0.018 157)',
  },
  {
    id: 'ops',
    label: '运维紫灰',
    group: 'project',
    description: 'VM 运维视图紫灰阶，高密度层次分明',
    swatch: 'oklch(0.48 0.17 295)',
    accentSwatch: 'oklch(0.94 0.007 285)',
  },
  {
    id: 'claude',
    label: 'Claude 陶土',
    group: 'brand',
    description: 'Anthropic 暖调陶土橙表面与表头强调',
    swatch: 'oklch(0.68 0.13 41)',
    accentSwatch: 'oklch(0.952 0.022 44)',
  },
  {
    id: 'openai',
    label: 'OpenAI 翠绿',
    group: 'brand',
    description: 'Codex 清透终端翠绿表头与分隔线',
    swatch: 'oklch(0.62 0.16 155)',
    accentSwatch: 'oklch(0.948 0.024 155)',
  },
  {
    id: 'gemini',
    label: 'Gemini 星蓝',
    group: 'brand',
    description: 'Google Gemini 星海青蓝冷调表面',
    swatch: 'oklch(0.58 0.145 215)',
    accentSwatch: 'oklch(0.948 0.024 216)',
  },
] as const

const COLOR_THEME_SET: Record<string, true> = Object.fromEntries(
  LOGS_COLOR_THEME_OPTIONS.map((opt) => [opt.id, true])
)

function isValidColorTheme(value: unknown): value is LogsColorTheme {
  return typeof value === 'string' && COLOR_THEME_SET[value] === true
}

export interface LogsAppearancePrefs {
  fontSize: LogsFontSize
  colorTheme: LogsColorTheme
}

export const DEFAULT_LOGS_APPEARANCE: LogsAppearancePrefs = {
  fontSize: 'sm',
  colorTheme: 'default',
}

export function getLogsThemeClass(colorTheme: LogsColorTheme): string {
  const safeTheme = isValidColorTheme(colorTheme)
    ? colorTheme
    : DEFAULT_LOGS_APPEARANCE.colorTheme
  return `logs-theme-${safeTheme}`
}

function appearanceStorageKey(userId: string): string {
  return `vm2api-logs-appearance:${userId}`
}

export function loadLogsAppearance(userId: string): LogsAppearancePrefs {
  try {
    if (typeof localStorage === 'undefined') {
      return { ...DEFAULT_LOGS_APPEARANCE }
    }
    const raw = localStorage.getItem(appearanceStorageKey(userId))
    if (raw == null) return { ...DEFAULT_LOGS_APPEARANCE }
    const parsed: unknown = JSON.parse(raw)
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return { ...DEFAULT_LOGS_APPEARANCE }
    }
    const record = parsed as Record<string, unknown>
    return {
      fontSize: isValidFontSize(record.fontSize)
        ? record.fontSize
        : DEFAULT_LOGS_APPEARANCE.fontSize,
      colorTheme: isValidColorTheme(record.colorTheme)
        ? record.colorTheme
        : DEFAULT_LOGS_APPEARANCE.colorTheme,
    }
  } catch {
    return { ...DEFAULT_LOGS_APPEARANCE }
  }
}

export function saveLogsAppearance(
  userId: string,
  prefs: LogsAppearancePrefs
): void {
  try {
    if (typeof localStorage === 'undefined') return
    const safePrefs: LogsAppearancePrefs = {
      fontSize: isValidFontSize(prefs.fontSize)
        ? prefs.fontSize
        : DEFAULT_LOGS_APPEARANCE.fontSize,
      colorTheme: isValidColorTheme(prefs.colorTheme)
        ? prefs.colorTheme
        : DEFAULT_LOGS_APPEARANCE.colorTheme,
    }
    localStorage.setItem(
      appearanceStorageKey(userId),
      JSON.stringify(safePrefs)
    )
  } catch {
    // 隐私模式 / 配额满：本次会话内仍按内存状态生效。
  }
}
