import { useEffect, useState } from 'react'
import { Link } from '@tanstack/react-router'
import { hasPanelView } from '@/config/nav'
import {
  ChevronRight,
  Info,
  LogOut,
  Monitor,
  Search,
  ShieldCheck,
  Users,
} from 'lucide-react'
import { useAuthStore } from '@/stores/auth-store'
import { switchPhoneView, usePhoneView } from '@/lib/phone-view'
import { useTheme } from '@/context/theme-provider'
import { Button } from '@/components/ui/button'
import { ConfigDrawer } from '@/components/config-drawer'
import { visibleNavGroups } from '@/components/layout/data/sidebar-data'
import { Main } from '@/components/layout/main'
import type { NavGroup } from '@/components/layout/types'
import { SignOutDialog } from '@/components/sign-out-dialog'

const THEMES = [
  ['light', '浅色'],
  ['dark', '深色'],
  ['system', '跟随系统'],
] as const

type Me = ReturnType<typeof useAuthStore.getState>['me']

/** 侧栏清单，加上电脑版放在账号菜单里的几页。 */
function pageGroups(me: Me): NavGroup[] {
  if (!me) return []
  return [
    ...visibleNavGroups(me),
    {
      title: '账号',
      items: [
        { title: '账号安全', url: '/account', icon: ShieldCheck },
        ...(hasPanelView(me.views, 'users')
          ? [{ title: '用户', url: '/users', icon: Users }]
          : []),
        ...(hasPanelView(me.views, 'settings')
          ? [{ title: '关于 / 更新', url: '/settings/about', icon: Info }]
          : []),
      ],
    },
  ]
}

/** 当前账号能打开的全部页面，以及账号和外观。 */
export function MorePage() {
  const me = useAuthStore((s) => s.me)
  const user = useAuthStore((s) => s.user) || me?.user || ''
  const { theme, setTheme } = useTheme()
  const onPhone = usePhoneView((s) => s.view != null)
  const [q, setQ] = useState('')
  const [leaving, setLeaving] = useState(false)
  useEffect(() => {
    document.title = '更多 · vm2api'
  }, [])
  const needle = q.trim().toLowerCase()
  const groups = pageGroups(me)
    .map((group) => ({
      ...group,
      items: group.items.filter(
        (item) => item.url && item.title.toLowerCase().includes(needle)
      ),
    }))
    .filter((group) => group.items.length)
  return (
    <Main fluid className='vm-ed ve-page m-page m-more grow'>
      <h1 className='sr-only'>更多</h1>
      <label className='m-find'>
        <Search aria-hidden />
        <input
          type='search'
          value={q}
          placeholder='搜索页面'
          aria-label='搜索页面'
          autoComplete='off'
          onChange={(e) => setQ(e.target.value)}
        />
      </label>
      {groups.map((group) => (
        <section key={group.title}>
          <h2>{group.title}</h2>
          <ul>
            {group.items.map((item) => (
              <li key={String(item.url)}>
                <Link to={item.url}>
                  {item.icon ? <item.icon aria-hidden /> : null}
                  <span>{item.title}</span>
                  <ChevronRight aria-hidden className='go' />
                </Link>
              </li>
            ))}
          </ul>
        </section>
      ))}
      {groups.length ? null : (
        <p className='m-none' role='status'>
          没有叫「{q.trim()}」的页面。
        </p>
      )}
      {needle ? null : (
        <section>
          <h2>外观</h2>
          <div role='group' aria-label='主题' className='m-seg'>
            {THEMES.map(([key, label]) => (
              <button
                key={key}
                type='button'
                aria-pressed={theme === key}
                onClick={() => setTheme(key)}
              >
                {label}
              </button>
            ))}
          </div>
          {onPhone ? (
            <div className='m-line'>
              <span>版面</span>
              <Button
                type='button'
                variant='outline'
                onClick={() => switchPhoneView('desktop')}
              >
                <Monitor aria-hidden />
                切换为电脑版
              </Button>
            </div>
          ) : null}
          <div className='m-line'>
            <span>更多外观设置</span>
            <ConfigDrawer />
          </div>
          <div className='m-line'>
            <span className='ve-ell'>
              {user}
              {me?.role ? `（${me.role}）` : ''}
            </span>
            <Button
              type='button'
              variant='outline'
              onClick={() => setLeaving(true)}
            >
              <LogOut aria-hidden />
              退出登录
            </Button>
          </div>
        </section>
      )}
      <SignOutDialog open={leaving} onOpenChange={setLeaving} />
    </Main>
  )
}
