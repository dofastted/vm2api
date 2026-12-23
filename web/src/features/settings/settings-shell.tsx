import { useEffect, useRef } from 'react'
import { Link } from '@tanstack/react-router'
import AnthropicMark from '@lobehub/icons/es/Anthropic/components/Mono'
import GoogleMark from '@lobehub/icons/es/Google/components/Mono'
import OpenAIMark from '@lobehub/icons/es/OpenAI/components/Mono'
import { SlidersHorizontal } from 'lucide-react'
import {
  SCOPES,
  type ScopeId,
  type SettingPage,
  type SettingScope,
} from './registry'

const MARKS = {
  anthropic: AnthropicMark,
  openai: OpenAIMark,
  google: GoogleMark,
  system: SlidersHorizontal,
}

export function ScopeMark({ scope }: { scope: ScopeId }) {
  const Mark = MARKS[scope]
  return <Mark className='set-mark' aria-hidden='true' />
}

/** 系统页的地址没有前缀，沿用旧地址。 */
export function settingsTab(scope: ScopeId, page: string): string {
  return scope === 'system' ? page : `${scope}-${page}`
}

export function findSettingsPage(tab: string): {
  scope: SettingScope
  page: SettingPage
} {
  for (const scope of SCOPES) {
    const page = scope.pages.find(
      (item) => settingsTab(scope.id, item.id) === tab
    )
    if (page) return { scope, page }
  }
  return { scope: SCOPES[0], page: SCOPES[0].pages[0] }
}

/** 换厂牌时停在同名的页；那一家没有就到它的第一页。 */
export function tabInScope(scope: SettingScope, pageId: string): string {
  const page = scope.pages.find((item) => item.id === pageId) ?? scope.pages[0]
  return settingsTab(scope.id, page.id)
}

export function VendorRow({
  current,
  pageId,
  unsaved,
}: {
  current: ScopeId
  pageId: string
  unsaved: (scope: ScopeId) => boolean
}) {
  return (
    <nav className='set-vendors' aria-label='厂牌'>
      {SCOPES.map((scope) => (
        <Link
          key={scope.id}
          to='/settings/$tab'
          params={{ tab: tabInScope(scope, pageId) }}
          data-vendor={scope.id}
          aria-current={scope.id === current ? 'true' : undefined}
        >
          <ScopeMark scope={scope.id} />
          <span>{scope.label}</span>
          {unsaved(scope.id) ? (
            <span className='set-dot'>
              <span className='sr-only'>有未保存的改动</span>
            </span>
          ) : null}
        </Link>
      ))}
    </nav>
  )
}

export function PageNav({
  scope,
  pageId,
}: {
  scope: SettingScope
  pageId: string
}) {
  const nav = useRef<HTMLElement>(null)
  // 手机上是横向滚动的一条，让当前页露出来。
  useEffect(() => {
    const list = nav.current
    const item = list?.querySelector<HTMLElement>('[aria-current]')
    if (list && item) list.scrollLeft = item.offsetLeft - 60
  }, [scope.id, pageId])
  return (
    <nav ref={nav} className='set-side' aria-label={`${scope.label} 设置`}>
      {scope.pages.map((page) => (
        <Link
          key={page.id}
          to='/settings/$tab'
          params={{ tab: settingsTab(scope.id, page.id) }}
          aria-current={page.id === pageId ? 'page' : undefined}
        >
          <page.icon aria-hidden='true' />
          {page.label}
        </Link>
      ))}
    </nav>
  )
}
