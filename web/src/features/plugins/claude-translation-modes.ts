import type { ClaudeTranslationMode } from '@/types/panel-plugins'

export const translationModeLabels = {
  'zh-en': '中文 → 英文',
  'en-zh': '英文 → 简体中文',
  'zh-zh': '中文 → 中文（地区用语）',
  s2t: '简体中文 → 繁體中文（臺灣）',
  t2s: '繁體中文（臺灣） → 简体中文',
} as const satisfies Record<ClaudeTranslationMode, string>
