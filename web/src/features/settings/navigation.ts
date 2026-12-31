// 会进首屏包，不要引入登记表。
export const DEFAULT_SETTINGS_TAB = 'anthropic-scheduler'

const MOVED_TABS: Record<string, string> = {
  sticky: 'anthropic-session',
  pool: 'anthropic-scheduler',
  'thinking-signatures': 'anthropic-session',
  redaction: 'anthropic-redaction',
  health: 'anthropic-probe',
  protocol: 'anthropic-access',
  quota: 'anthropic-scheduler',
  init: 'anthropic-init',
  telemetry: 'anthropic-telemetry',
  openai: 'openai-scheduler',
  'gemini-config': 'google-scheduler',
  gemini: 'google-host',
}

export function movedSettingsTab(tab: string): string | undefined {
  return new Map(Object.entries(MOVED_TABS)).get(tab)
}
