import { canOpenPath, normalizeMeViews } from '@/config/nav'
import {
  Boxes,
  Cable,
  CreditCard,
  ChartColumn,
  Cpu,
  Database,
  Download,
  History,
  ShieldHalf,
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
  ShieldCheck,
  Sparkles,
} from 'lucide-react'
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
      { title: '只读客户', url: '/gemini-audit', icon: ShieldCheck },
    ],
  },
  {
    title: '资源',
    items: [
      { title: '集群', url: '/cluster', icon: Boxes },
      { title: '虚拟机', url: '/vm', icon: Server },
      { title: '账号生命周期', url: '/lifecycles', icon: History },
      { title: '槽位生命周期', url: '/slot-lifecycle', icon: ShieldHalf },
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

export function navGroupsFor(views?: readonly string[] | null): NavGroup[] {
  if (views == null) return ALL_GROUPS
  return ALL_GROUPS.map((group) => ({
    ...group,
    items: group.items.filter(
      (item) => item.url != null && canOpenPath(views, String(item.url))
    ),
  })).filter((group) => group.items.length > 0)
}

/**
 * Sidebar / command menu for the signed-in account. `me === null` means
 * `/api/panel/me` is still pending: show nothing rather than every group, so a
 * read-only viewer never sees admin links flash before its role arrives.
 */
export function visibleNavGroups(
  me:
    | { role?: string | null; views?: readonly string[] | null }
    | null
    | undefined
): NavGroup[] {
  if (!me) return []
  // 角色缺失或不认识又没有 views 时归一成空表，不退回「全部分组」。
  return navGroupsFor(normalizeMeViews(me.role, me.views))
}

/** Landing page for a role: 总览, else 虚拟机, else its first sidebar page. */
export function homePathFor(views?: readonly string[] | null): string {
  const preferred = ['/overview', '/vm'].find((path) =>
    canOpenPath(views, path)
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
