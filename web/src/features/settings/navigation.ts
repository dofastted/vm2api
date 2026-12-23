/** 设置页地址。这个文件会进首屏包，不要引入登记表。 */
export const DEFAULT_SETTINGS_TAB = 'anthropic-scheduler'

/** 旧页签跳到新位置；没列出的（通知、日志等）地址不变。 */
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
