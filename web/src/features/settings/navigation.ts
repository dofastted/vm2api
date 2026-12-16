import {
  Activity,
  Archive,
  BellRing,
  Bot,
  Fingerprint,
  Gauge,
  HardDrive,
  Info,
  Layers,
  Magnet,
  Network,
  PackageCheck,
  Sparkles,
  RadioTower,
  ScrollText,
  ShieldCheck,
  Signature,
  Wrench,
  type LucideIcon,
} from 'lucide-react'

export const SETTINGS_TABS = [
  ['sticky', '粘性'],
  ['pool', '账号池'],
  ['request-size', '请求体上限'],
  ['quota', '配额'],
  ['openai', 'OpenAI'],
  ['gemini-config', 'Gemini'],
  ['logs', '日志保留'],
  ['protocol', '协议'],
  ['thinking-signatures', '思考签名'],
  ['redaction', '脱敏'],
  ['init', '初装'],
  ['health', '探测'],
  ['notify', '通知'],
  ['telemetry', '遥测'],
  ['socks5', 'SOCKS5'],
  ['backup', '备份'],
  ['about', '关于'],
  ['gemini', 'Gemini 维护'],
] as const

export type SettingsTabId = (typeof SETTINGS_TABS)[number][0]

/**
 * 设置页作用域分区。id 必须来自 SETTINGS_TABS（类型层面约束），
 * 分区只改呈现与导航可见范围，不改路由与合法 tab 集合。每个 tab 只出现一次，
 * 四个分区的 items 并集必须等于 SETTINGS_TABS（由 gemini-config-pane.test.tsx 守护）。
 *
 * 分区口径：「共享配置」= 跨平台同时生效的项；其余三个 = 单平台特有项。
 */
export const SETTINGS_NAV_GROUPS: {
  label: string
  items: { id: SettingsTabId; icon: LucideIcon }[]
}[] = [
  {
    label: '共享配置',
    items: [
      { id: 'sticky', icon: Magnet },
      { id: 'pool', icon: Layers },
      { id: 'request-size', icon: HardDrive },
      { id: 'thinking-signatures', icon: Signature },
      { id: 'redaction', icon: ShieldCheck },
      { id: 'health', icon: Activity },
      { id: 'socks5', icon: Network },
      { id: 'notify', icon: BellRing },
      { id: 'logs', icon: ScrollText },
      { id: 'backup', icon: Archive },
      { id: 'about', icon: Info },
    ],
  },
  {
    label: 'Anthropic',
    items: [
      { id: 'protocol', icon: Fingerprint },
      { id: 'quota', icon: Gauge },
      { id: 'init', icon: PackageCheck },
      { id: 'telemetry', icon: RadioTower },
    ],
  },
  {
    label: 'Google',
    items: [
      { id: 'gemini-config', icon: Sparkles },
      { id: 'gemini', icon: Wrench },
    ],
  },
  { label: 'OpenAI', items: [{ id: 'openai', icon: Bot }] },
]

export const SETTINGS_TAB_LABELS = Object.fromEntries(SETTINGS_TABS) as Record<
  SettingsTabId,
  string
>

export function settingsTabId(tab: string | undefined): SettingsTabId {
  return SETTINGS_TABS.some((item) => item[0] === tab)
    ? (tab as SettingsTabId)
    : 'sticky'
}
