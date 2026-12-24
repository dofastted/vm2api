import { canOpenPath, normalizeMeViews, viewForPath } from '@/config/nav'
import { extensions } from '@/extensions/registry'
import type { WebExtension } from '@/extensions/types'
import {
  Boxes,
  Cable,
  CreditCard,
  ChartColumn,
  Cpu,
  Database,
  Download,
  HardDrive,
  History,
  KeyRound,
  Layers,
  LayoutDashboard,
  MessageSquareText,
  Network,
  Puzzle,
  ScrollText,
  Send,
  Server,
  Settings,
  ShieldAlert,
  Sparkles,
} from 'lucide-react'
import { isMobileViewport } from '@/lib/mobile-viewport'
import type { NavGroup, SidebarData } from '../types'

// 监控组对应 claude-code-hub 的 仪表盘 / 使用记录：
// 总览看集群健康，统计看趋势与排行，日志看逐条请求。账号限额在虚拟机列表的用量窗口。
const ALL_GROUPS: NavGroup[] = [
  {
    title: '监控',
    items: [
      { title: '总览', url: '/overview', icon: LayoutDashboard },
      { title: '统计', url: '/statistics', icon: ChartColumn },
      { title: '日志', url: '/logs', icon: ScrollText },
    ],
  },
  {
    title: '资源',
    items: [
      { title: '集群', url: '/cluster', icon: Boxes },
      { title: '机器', url: '/machines', icon: HardDrive },
      { title: '虚拟机', url: '/vm', icon: Server },
      { title: '账号生命周期', url: '/lifecycles', icon: History },
      { title: '导入', url: '/import', icon: Download },
      { title: '分组池', url: '/pools', icon: Network },
      { title: '规格', url: '/specs', icon: Cpu },
      { title: '代理', url: '/proxies', icon: Cable },
      { title: '订阅 CRAG', url: '/crag-subscription', icon: CreditCard },
    ],
  },
  {
    title: '协议',
    items: [
      { title: '模型', url: '/models', icon: Sparkles },
      { title: '风险审计', url: '/risk', icon: ShieldAlert },
      { title: 'system提示词', url: '/system', icon: MessageSquareText },
      { title: 'API', url: '/api', icon: Send },
      { title: '密钥', url: '/keys', icon: KeyRound },
    ],
  },
  {
    title: '系统',
    items: [
      { title: '设置', url: '/settings', icon: Settings },
      { title: '插件', url: '/plugins', icon: Puzzle },
      { title: '内核', url: '/wrap', icon: Layers },
      { title: '数据库', url: '/database', icon: Database },
    ],
  },
]

/** 主干分组加上扩展的侧栏条目：同名分组追加到末尾，没有时新建分组。 */
export function allNavGroups(
  exts: readonly WebExtension[] = extensions
): NavGroup[] {
  // 只认能落到某个视图的扩展条目：视图因冲突被丢弃后，不留一条点不开的链接。
  const extra = exts
    .flatMap((ext) => ext.nav ?? [])
    .filter(
      ({ item }) => viewForPath(String(item.url ?? ''), exts) !== undefined
    )
  if (!extra.length) return ALL_GROUPS
  const groups = ALL_GROUPS.map((group) => ({
    ...group,
    items: [...group.items],
  }))
  for (const { group, item } of extra) {
    const target = groups.find((g) => g.title === group)
    if (target) target.items.push(item)
    else groups.push({ title: group, items: [item] })
  }
  return groups
}

export function navGroupsFor(
  views?: readonly string[] | null,
  exts: readonly WebExtension[] = extensions
): NavGroup[] {
  const groups = allNavGroups(exts)
  if (views == null) return groups
  return groups
    .map((group) => ({
      ...group,
      items: group.items.filter(
        (item) => item.url != null && canOpenPath(views, String(item.url), exts)
      ),
    }))
    .filter((group) => group.items.length > 0)
}

/**
 * 当前账号的侧栏 / 命令菜单。`me` 为空表示 `/api/panel/me` 还没返回：什么都不显示，
 * 而不是先闪出全部分组；角色不明时同样是空表（见 `normalizeMeViews`）。
 */
export function visibleNavGroups(
  me:
    | { role?: string | null; views?: readonly string[] | null }
    | null
    | undefined
): NavGroup[] {
  if (!me) return []
  return navGroupsFor(normalizeMeViews(me.role, me.views))
}

/**
 * Landing page for a role: 总览, else 虚拟机, else its first sidebar page.
 * On a phone 待办 comes first.
 */
export function homePathFor(
  views?: readonly string[] | null,
  mobile = isMobileViewport()
): string {
  const preferred = [...(mobile ? ['/todo'] : []), '/overview', '/vm'].find(
    (path) => canOpenPath(views, path)
  )
  if (preferred) return preferred
  const first = navGroupsFor(views)[0]?.items[0]?.url
  return first ? String(first) : '/welcome'
}

export const sidebarData: SidebarData = {
  user: {
    name: 'admin',
    email: 'admin',
    avatar: '',
  },
  teams: [
    {
      name: 'vm2api',
      logo: LayoutDashboard,
      plan: 'Console API',
    },
  ],
  navGroups: ALL_GROUPS,
}
