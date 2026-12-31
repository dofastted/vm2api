import { useLayoutEffect, useMemo, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link, useRouterState } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import {
  ChevronLeft,
  Ellipsis,
  KeyRound,
  ListChecks,
  ScrollText,
  Server,
} from 'lucide-react'
import { useAuthStore } from '@/stores/auth-store'
import { cn } from '@/lib/utils'
import { useThemeColor } from '@/hooks/use-theme-color'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { geminiSlot } from '@/features/vm/gemini-slot'
import { useVmSlots } from '@/features/vm/use-vm-slots'
import '@/features/vm/vm-editorial.css'
import { useHeaderSlot } from './header-slot'
import {
  activeTab,
  badgeText,
  MOBILE_TABS,
  mobileTabs,
  shouldReuseDashboardForTodoBadge,
  type MobileTab,
} from './mobile-tabs'
import './mobile.css'
import { todoLists } from './todo-model'
import { useTyping } from './use-typing'

const ICONS: Record<MobileTab['to'], typeof Server> = {
  '/todo': ListChecks,
  '/vm': Server,
  '/logs': ScrollText,
  '/keys': KeyRound,
  '/more': Ellipsis,
}

/** 五个主入口用虚拟机页的配色，其余页面保持各自原来的底色。 */
const useOnTab = () => {
  const pathname = useRouterState({ select: (s) => s.location.pathname })
  const tab = activeTab(pathname)
  return { tab, root: pathname.replace(/\/+$/, '').toLowerCase() === tab }
}

/** 手机顶栏：主入口写页名，其余页面写返回；页面自己的操作经 `HeaderActions` 放进来。 */
export function MobileHeader({ actions }: { actions?: ReactNode }) {
  const { tab, root } = useOnTab()
  const setElement = useHeaderSlot((s) => s.setElement)
  const title = MOBILE_TABS.find((item) => item.to === tab)?.title
  useThemeColor()
  return (
    <header className={cn('header-fixed peer/header m-top', root && 'vm-ed')}>
      {root ? (
        <p aria-hidden className='title'>
          {title}
        </p>
      ) : (
        <Link to={tab} className='back'>
          <ChevronLeft aria-hidden />
          <span className='sr-only'>返回</span>
          {title}
        </Link>
      )}
      <div ref={setElement} className='slot' />
      {actions}
    </header>
  )
}

const EMPTY_VMS: Vm[] = []

function TodoCountMark({ slots }: { slots: readonly Vm[] }) {
  const count = useMemo(() => todoLists(slots).todo.length, [slots])
  const text = badgeText(count)
  return text ? (
    <em>
      {text}
      <span className='sr-only'> 台要处理</span>
    </em>
  ) : null
}

export function DashboardTodoBadge({ isAdmin }: { isAdmin: boolean }) {
  const dash = useQuery(dashboardQueryOptions())
  const gemini = useQuery({
    ...geminiInventoryOptions(),
    enabled: isAdmin,
    refetchInterval: false,
  })
  const vms = dash.data?.vms ?? EMPTY_VMS
  const slots = useMemo(() => {
    if (!isAdmin || !gemini.data?.available) return vms
    const geminiSlots = gemini.data.environments.map((environment) =>
      geminiSlot(environment, gemini.data)
    )
    return [...vms, ...geminiSlots]
  }, [vms, isAdmin, gemini.data])
  return <TodoCountMark slots={slots} />
}

function SlotsTodoBadge() {
  const { slots } = useVmSlots({ live: false })
  return <TodoCountMark slots={slots} />
}

function TodoBadge({
  pathname,
  role,
}: {
  pathname: string
  role?: string | null
}) {
  if (shouldReuseDashboardForTodoBadge(pathname, role)) {
    return <DashboardTodoBadge isAdmin={role === 'admin'} />
  }
  return <SlotsTodoBadge />
}

/** 手机底部导航。高度写进 `--mobile-nav-h`，贴底的浮层和页面留白都跟着它。 */
export function MobileNav() {
  const me = useAuthStore((s) => s.me)
  const pathname = useRouterState({ select: (s) => s.location.pathname })
  const tab = activeTab(pathname)
  const root = pathname.replace(/\/+$/, '').toLowerCase() === tab
  const typing = useTyping()
  useLayoutEffect(() => {
    if (typing) return
    const { dataset } = document.documentElement
    dataset.mobileNav = ''
    return () => {
      delete dataset.mobileNav
    }
  }, [typing])
  return (
    <nav
      aria-label='主导航'
      hidden={typing}
      className={cn('m-nav', root && 'vm-ed')}
    >
      {mobileTabs(me).map(({ to, title }) => {
        const Icon = ICONS[to]
        return (
          <Link key={to} to={to} aria-current={tab === to ? 'page' : undefined}>
            <Icon aria-hidden />
            {title}
            {to === '/todo' ? (
              <TodoBadge pathname={pathname} role={me?.role} />
            ) : null}
          </Link>
        )
      })}
    </nav>
  )
}
