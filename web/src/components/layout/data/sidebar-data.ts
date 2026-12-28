import {
  VIEW_TITLES,
  canOpenPath,
  normalizeMeViews,
  viewForPath,
} from '@/config/nav'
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
      { title: VIEW_TITLES.overview, url: '/overview', icon: LayoutDashboard },
      { title: VIEW_TITLES.statistics, url: '/statistics', icon: ChartColumn },
      { title: VIEW_TITLES.logs, url: '/logs', icon: ScrollText },
    ],
  },
  {
    title: '资源',
    items: [
      { title: VIEW_TITLES.cluster, url: '/cluster', icon: Boxes },
      { title: VIEW_TITLES.machines, url: '/machines', icon: HardDrive },
      { title: VIEW_TITLES.vm, url: '/vm', icon: Server },
      { title: VIEW_TITLES.lifecycles, url: '/lifecycles', icon: History },
      { title: VIEW_TITLES.import, url: '/import', icon: Download },
      { title: VIEW_TITLES.pools, url: '/pools', icon: Network },
      { title: VIEW_TITLES.specs, url: '/specs', icon: Cpu },
      { title: VIEW_TITLES.proxies, url: '/proxies', icon: Cable },
      {
        title: VIEW_TITLES['crag-subscription'],
        url: '/crag-subscription',
        icon: CreditCard,
      },
    ],
  },
  {
    title: '协议',
    items: [
      { title: VIEW_TITLES.models, url: '/models', icon: Sparkles },
      { title: VIEW_TITLES.risk, url: '/risk', icon: ShieldAlert },
      { title: VIEW_TITLES.system, url: '/system', icon: MessageSquareText },
      { title: VIEW_TITLES.api, url: '/api', icon: Send },
      { title: VIEW_TITLES.keys, url: '/keys', icon: KeyRound },
    ],
  },
  {
    title: '系统',
    items: [
      { title: VIEW_TITLES.settings, url: '/settings', icon: Settings },
      { title: VIEW_TITLES.plugins, url: '/plugins', icon: Puzzle },
      { title: VIEW_TITLES.wrap, url: '/wrap', icon: Layers },
      { title: VIEW_TITLES.database, url: '/database', icon: Database },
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
