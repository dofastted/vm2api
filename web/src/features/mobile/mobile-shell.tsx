import { useLayoutEffect, useMemo, type ReactNode } from 'react'
import { Link, useRouterState } from '@tanstack/react-router'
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
import { useVmSlots } from '@/features/vm/use-vm-slots'
import '@/features/vm/vm-editorial.css'
import { useHeaderSlot } from './header-slot'
import {
  activeTab,
  badgeText,
  MOBILE_TABS,
  mobileTabs,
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

function TodoBadge() {
  const { slots } = useVmSlots({ live: false })
  const count = useMemo(() => todoLists(slots).todo.length, [slots])
  const text = badgeText(count)
  return text ? (
    <em>
      {text}
      <span className='sr-only'> 台要处理</span>
    </em>
  ) : null
}

/** 手机底部导航。高度写进 `--mobile-nav-h`，贴底的浮层和页面留白都跟着它。 */
export function MobileNav() {
  const me = useAuthStore((s) => s.me)
  const { tab, root } = useOnTab()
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
            {to === '/todo' ? <TodoBadge /> : null}
          </Link>
        )
      })}
    </nav>
  )
}
