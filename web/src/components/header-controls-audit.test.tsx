import {
  Children,
  isValidElement,
  type ReactElement,
  type ReactNode,
  createElement,
} from 'react'
import type { MeResponse } from '@/types/panel-auth'
import { readdirSync, readFileSync } from 'node:fs'
import path from 'node:path'
import { renderToStaticMarkup } from 'react-dom/server'
import { toast } from 'sonner'
import ts from 'typescript'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { NO_AUTOFILL_TOKEN } from '@/lib/autofill'
import { AlertDialogOverlay } from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent, DialogTitle } from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Select, SelectTrigger, SelectValue } from '@/components/ui/select'
import { Sheet, SheetContent, SheetTitle } from '@/components/ui/sheet'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { Tabs, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CopyButton, CopyChip } from '@/components/copy-chip'
import { Main } from '@/components/layout/main'
import { NavGroup } from '@/components/layout/nav-group'
import { PageHeader } from '@/components/page-header'
import { PasswordInput } from '@/components/password-input'
import { QueryGate } from '@/components/query-gate'
import { SettingRow } from '@/components/setting-row'
import { SkipToMain } from '@/components/skip-to-main'
import { ThemeSwitch } from '@/components/theme-switch'
import { CommandMenu } from './command-menu'
import { ConfigDrawer } from './config-drawer'
import { ProfileDropdown } from './profile-dropdown'

const hookState = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  effects: [] as Array<() => void | (() => void)>,
  cursor: 0,
  refCursor: 0,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: ((initial: unknown) => {
      if (!hookState.enabled) {
        return actual.useState(initial)
      }
      const index = hookState.cursor++
      if (index >= hookState.values.length) {
        hookState.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        hookState.values[index],
        (next: unknown) => {
          hookState.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(hookState.values[index])
              : next
        },
      ]
    }) as typeof actual.useState,
    useRef: ((initial: unknown) => {
      if (!hookState.enabled) {
        return actual.useRef(initial)
      }
      const index = hookState.refCursor++
      hookState.refs[index] ??= { current: initial }
      return hookState.refs[index]
    }) as typeof actual.useRef,
    useEffect: ((effect: () => void | (() => void), deps?: unknown[]) => {
      if (!hookState.enabled) {
        return actual.useEffect(effect, deps)
      }
      hookState.effects.push(effect)
    }) as typeof actual.useEffect,
  }
})

const mockAuthState: { user: string; me: MeResponse | null } = {
  user: 'admin',
  me: null,
}

const mockRouterState = vi.hoisted(() => ({
  href: '/overview',
}))

const mockAlertDialogState = vi.hoisted(() => ({
  onOpenChange: undefined as ((open: boolean) => void) | undefined,
  onEscapeKeyDown: undefined as
    ((event: { preventDefault: () => void }) => void) | undefined,
  onOpenAutoFocus: undefined as
    ((event: { preventDefault: () => void }) => void) | undefined,
  onCloseAutoFocus: undefined as
    ((event: { preventDefault: () => void }) => void) | undefined,
  onMouseDown: undefined as
    | ((event: { target: unknown; preventDefault: () => void }) => void)
    | undefined,
  onBlur: undefined as
    ((event: { relatedTarget: unknown }) => void) | undefined,
  contentRef: undefined as unknown,
  tabIndex: undefined as number | undefined,
}))

vi.mock('@/stores/auth-store', () => ({
  useAuthStore: <T,>(selector: (state: typeof mockAuthState) => T): T =>
    selector(mockAuthState),
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    to,
    ...rest
  }: {
    children: ReactNode
    to: string
    'aria-current'?: 'page'
  }) => (
    <a href={to} aria-current={rest['aria-current']}>
      {children}
    </a>
  ),
  useLocation: ({ select }: { select: (loc: { href: string }) => string }) =>
    select({ href: mockRouterState.href }),
  useNavigate: () => vi.fn(),
}))

vi.mock('@radix-ui/react-alert-dialog', () => ({
  Root: ({
    children,
    open,
    onOpenChange,
  }: {
    children: ReactNode
    open?: boolean
    onOpenChange?: (open: boolean) => void
  }) => {
    mockAlertDialogState.onOpenChange = onOpenChange
    return open ? <div data-slot='alert-dialog'>{children}</div> : null
  },
  Trigger: ({ children }: { children: ReactNode }) => <>{children}</>,
  Portal: ({ children }: { children: ReactNode }) => <>{children}</>,
  Overlay: () => <div data-slot='alert-dialog-overlay' />,
  Content: ({
    children,
    onEscapeKeyDown,
    onOpenAutoFocus,
    onCloseAutoFocus,
    onMouseDown,
    onBlur,
    tabIndex,
    ref,
  }: {
    children: ReactNode
    onEscapeKeyDown?: (event: { preventDefault: () => void }) => void
    onOpenAutoFocus?: (event: { preventDefault: () => void }) => void
    onCloseAutoFocus?: (event: { preventDefault: () => void }) => void
    onMouseDown?: (event: {
      target: unknown
      preventDefault: () => void
    }) => void
    onBlur?: (event: { relatedTarget: unknown }) => void
    tabIndex?: number
    ref?: unknown
  }) => {
    mockAlertDialogState.onEscapeKeyDown = onEscapeKeyDown
    mockAlertDialogState.onOpenAutoFocus = onOpenAutoFocus
    mockAlertDialogState.onCloseAutoFocus = onCloseAutoFocus
    mockAlertDialogState.onMouseDown = onMouseDown
    mockAlertDialogState.onBlur = onBlur
    mockAlertDialogState.tabIndex = tabIndex
    mockAlertDialogState.contentRef = ref
    return <div data-slot='alert-dialog-content'>{children}</div>
  },
  Title: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
  Description: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  Action: ({
    children,
    ...props
  }: {
    children: ReactNode
    disabled?: boolean
  }) => <button {...props}>{children}</button>,
  Cancel: ({
    children,
    ...props
  }: {
    children: ReactNode
    disabled?: boolean
  }) => <button {...props}>{children}</button>,
}))

vi.mock('@/components/sign-out-dialog', () => ({
  SignOutDialog: () => null,
}))

vi.mock('@/components/ui/dropdown-menu', () => ({
  DropdownMenu: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DropdownMenuTrigger: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DropdownMenuContent: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DropdownMenuItem: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DropdownMenuLabel: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  DropdownMenuSeparator: () => <hr />,
}))

vi.mock('@/components/ui/sheet', () => ({
  Sheet: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  SheetTrigger: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  SheetContent: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  SheetHeader: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  SheetTitle: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
  SheetDescription: ({ children }: { children: ReactNode }) => (
    <p>{children}</p>
  ),
  SheetFooter: ({ children }: { children: ReactNode }) => <div>{children}</div>,
}))

vi.mock('@/components/ui/command', () => ({
  CommandDialog: ({
    children,
    title,
    description,
  }: {
    children: ReactNode
    title?: string
    description?: string
  }) => (
    <div data-title={title} data-description={description}>
      {children}
    </div>
  ),
  CommandInput: ({ placeholder }: { placeholder?: string }) => (
    <input placeholder={placeholder} />
  ),
  CommandList: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  CommandEmpty: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  CommandGroup: ({
    heading,
    children,
  }: {
    heading?: string
    children: ReactNode
  }) => (
    <section data-heading={heading}>
      <h3>{heading}</h3>
      {children}
    </section>
  ),
  CommandItem: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  CommandSeparator: () => <hr />,
}))

vi.mock('@/components/ui/scroll-area', () => ({
  ScrollArea: ({ children }: { children: ReactNode }) => <div>{children}</div>,
}))

vi.mock('@/components/ui/sidebar', () => ({
  useSidebar: () => ({
    open: true,
    setOpen: vi.fn(),
    state: 'expanded',
    isMobile: false,
    setOpenMobile: vi.fn(),
  }),
  SidebarGroup: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  SidebarGroupLabel: ({ children }: { children: ReactNode }) => (
    <div>{children}</div>
  ),
  SidebarMenu: ({ children }: { children: ReactNode }) => <ul>{children}</ul>,
  SidebarMenuItem: ({ children }: { children: ReactNode }) => (
    <li>{children}</li>
  ),
  SidebarMenuButton: ({ children }: { children: ReactNode }) => <>{children}</>,
  SidebarMenuSub: ({ children }: { children: ReactNode }) => (
    <ul>{children}</ul>
  ),
  SidebarMenuSubItem: ({ children }: { children: ReactNode }) => (
    <li>{children}</li>
  ),
  SidebarMenuSubButton: ({ children }: { children: ReactNode }) => (
    <>{children}</>
  ),
}))

vi.mock('@/context/search-provider', () => ({
  useSearch: () => ({ open: true, setOpen: vi.fn() }),
}))

vi.mock('@/context/theme-provider', () => ({
  useTheme: () => ({
    defaultTheme: 'system',
    theme: 'system',
    setTheme: vi.fn(),
    resetTheme: vi.fn(),
  }),
}))

const viewport = vi.hoisted(() => ({ mobile: false, resetLayout: vi.fn() }))
vi.mock('@/context/layout-provider', () => ({
  useLayout: () => ({
    defaultVariant: 'inset',
    variant: 'inset',
    setVariant: vi.fn(),
    defaultCollapsible: 'icon',
    collapsible: 'icon',
    setCollapsible: vi.fn(),
    resetLayout: viewport.resetLayout,
  }),
}))

vi.mock('@/context/direction-provider', () => ({
  useDirection: () => ({
    defaultDir: 'ltr',
    dir: 'ltr',
    setDir: vi.fn(),
    resetDir: vi.fn(),
  }),
}))

afterEach(() => {
  hookState.enabled = false
  hookState.values.length = 0
  hookState.refs.length = 0
  hookState.effects.length = 0
  hookState.cursor = 0
  hookState.refCursor = 0
  mockAuthState.user = 'admin'
  mockAuthState.me = null
  mockRouterState.href = '/overview'
  mockAlertDialogState.onOpenChange = undefined
  mockAlertDialogState.onEscapeKeyDown = undefined
  mockAlertDialogState.onOpenAutoFocus = undefined
  mockAlertDialogState.onCloseAutoFocus = undefined
  mockAlertDialogState.onMouseDown = undefined
  mockAlertDialogState.onBlur = undefined
  mockAlertDialogState.contentRef = undefined
  mockAlertDialogState.tabIndex = undefined
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
  viewport.mobile = false
})

function findElement(
  node: ReactNode,
  predicate: (el: ReactElement<Record<string, unknown>>) => boolean
): ReactElement<Record<string, unknown>> | null {
  if (!isValidElement(node)) {
    if (Array.isArray(node)) {
      for (const item of node) {
        const match = findElement(item, predicate)
        if (match) return match
      }
    }
    return null
  }
  const el = node as ReactElement<Record<string, unknown>>
  if (predicate(el)) return el
  const children = el.props.children as ReactNode
  for (const child of Children.toArray(children)) {
    const match = findElement(child, predicate)
    if (match) return match
  }
  return null
}

describe('P2-02: ProfileDropdown and CommandMenu RBAC filtering', () => {
  it('hides settings, about/update, and users entries in ProfileDropdown for non-admin roles', () => {
    mockAuthState.user = 'alice'
    mockAuthState.me = {
      user: 'alice',
      role: 'user',
      views: ['vm', 'keys', 'logs'],
    }
    const html = renderToStaticMarkup(<ProfileDropdown />)
    expect(html).toContain('aria-label="账号菜单"')
    expect(html).toContain('pointer-coarse:after:min-h-11')
    expect(html).toContain('pointer-coarse:after:min-w-11')
    expect(html).toContain('alice')
    expect(html).toContain('账号安全')
    expect(html).not.toContain('>设置<')
    expect(html).not.toContain('关于 / 更新')
    expect(html).not.toContain('>用户<')
  })

  it('shows settings and users entries in ProfileDropdown when role views grant access', () => {
    mockAuthState.user = 'root'
    mockAuthState.me = {
      user: 'root',
      role: 'admin',
      views: ['overview', 'settings', 'users'],
    }
    const html = renderToStaticMarkup(<ProfileDropdown />)
    expect(html).toContain('root')
    expect(html).toContain('账号安全')
    expect(html).toContain('>设置<')
    expect(html).toContain('关于 / 更新')
    expect(html).toContain('>用户<')
  })

  it('filters CommandMenu navigation items by me.views and localizes UI copy to Chinese', () => {
    mockAuthState.user = 'alice'
    mockAuthState.me = {
      user: 'alice',
      role: 'user',
      views: ['vm', 'keys'],
    }
    const html = renderToStaticMarkup(<CommandMenu />)
    expect(html).toContain('虚拟机')
    expect(html).toContain('密钥')
    expect(html).not.toContain('设置')
    expect(html).not.toContain('数据库')
    expect(html).toContain('输入命令或搜索页面…')
    expect(html).toContain('未找到匹配结果。')
    expect(html).toContain('界面外观')
    expect(html).toContain('浅色')
    expect(html).toContain('深色')
    expect(html).toContain('跟随系统')
    expect(html).not.toContain('Type a command or search')
    expect(html).not.toContain('No results found')
    expect(html).not.toContain('>Theme<')
  })
})

vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => viewport.mobile }))

describe('ConfigDrawer on a phone', () => {
  it('offers nothing that would rewrite the desktop sidebar and layout', () => {
    viewport.mobile = true
    const html = renderToStaticMarkup(<ConfigDrawer />)
    const reset = () =>
      findElement(
        ConfigDrawer(),
        (el) =>
          (el.props as { 'aria-label'?: string })['aria-label'] ===
          '恢复当前浏览器的默认外观偏好'
      ) as { props: { onClick: () => void } } | null
    renderToStaticMarkup(createElement(() => (reset()?.props.onClick(), null)))
    expect(viewport.resetLayout).not.toHaveBeenCalled()
    viewport.mobile = false
    renderToStaticMarkup(createElement(() => (reset()?.props.onClick(), null)))
    expect(viewport.resetLayout).toHaveBeenCalledTimes(1)
    expect(html).toContain('排版方向')
    expect(html).not.toContain('侧栏样式')
    expect(html).not.toContain('布局方式')
  })
})

describe('P3-01: ConfigDrawer Chinese localization and scope clarity', () => {
  it('names ConfigDrawer 界面外观设置 / 恢复默认外观 and avoids English UI strings', () => {
    const html = renderToStaticMarkup(<ConfigDrawer />)
    expect(html).toContain('界面外观设置')
    expect(html).toContain('恢复默认外观')
    expect(html).toContain('不会修改网关系统配置')
    expect(html).toContain('侧栏样式')
    expect(html).toContain('布局方式')
    expect(html).toContain('排版方向')
    expect(html).not.toContain('Theme Settings')
    expect(html).not.toContain('Open theme settings')
    expect(html).not.toContain('Reset all settings')
    expect(html).not.toContain('Left to Right')
  })
})

function collectTsxFiles(dir: string): string[] {
  const out: string[] = []
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      out.push(...collectTsxFiles(full))
    } else if (
      entry.name.endsWith('.tsx') &&
      !entry.name.endsWith('.test.tsx')
    ) {
      out.push(full)
    }
  }
  return out
}

describe('Chrome autofill suppression outside auth', () => {
  it('suppresses Chrome autofill and password manager on Input, PasswordInput, and Textarea by default', () => {
    const html = renderToStaticMarkup(
      <div>
        <Input id='url' placeholder='https://api.example.com' />
        <Input
          id='api-key'
          type='password'
          autoComplete='new-password'
          placeholder='sk-...'
        />
        <PasswordInput id='user-pw' autoComplete='new-password' />
        <Textarea id='prompt' />
      </div>
    )
    expect(html).not.toContain('type="password"')
    expect(html).not.toMatch(/autocomplete="new-password"/i)
    expect(
      html.match(new RegExp(`autocomplete="${NO_AUTOFILL_TOKEN}"`, 'gi'))
    ).toHaveLength(4)
    expect(html.match(/masked-input/g)).toHaveLength(2)
    expect(html.match(/data-masked="true"/g)).toHaveLength(2)
  })

  it('preserves native autofill attributes only when allowAutofill is explicitly set', () => {
    const html = renderToStaticMarkup(
      <div>
        <Input id='login-user' allowAutofill autoComplete='username' />
        <Input
          id='login-pass'
          type='password'
          allowAutofill
          autoComplete='current-password'
        />
        <PasswordInput
          id='login-pw-alt'
          allowAutofill
          autoComplete='current-password'
        />
      </div>
    )
    expect(html).toMatch(/autocomplete="username"/i)
    expect(html.match(/type="password"/g)).toHaveLength(2)
    expect(html.match(/autocomplete="current-password"/gi)).toHaveLength(2)
    expect(html).not.toMatch(
      new RegExp(`autocomplete="${NO_AUTOFILL_TOKEN}"`, 'i')
    )
    expect(html).not.toContain('masked-input')
  })

  it('restricts allowAutofill to features/auth and sets autoComplete=off on all non-auth forms', () => {
    const featuresRoot = path.resolve(import.meta.dirname, '../features')
    const files = collectTsxFiles(featuresRoot)
    const allowAutofillFiles: string[] = []
    const formsWithoutOff: string[] = []

    for (const file of files) {
      const rel = path.relative(featuresRoot, file).replace(/\\/g, '/')
      const source = readFileSync(file, 'utf8')
      if (/\ballowAutofill\b/.test(source)) {
        allowAutofillFiles.push(rel)
      }
      if (rel.startsWith('auth/')) continue
      for (const match of source.matchAll(/<form\b[^>]*>/g)) {
        if (!/autoComplete\s*=\s*['"]off['"]/.test(match[0])) {
          formsWithoutOff.push(`${rel}: ${match[0]}`)
        }
      }
    }

    expect(allowAutofillFiles).toEqual(['auth/login-page.tsx'])
    expect(formsWithoutOff).toEqual([])
  })

  it('forbids autoFocus JSX attributes inside ConfirmDialog children across all features (autoFocus lets Radix skip onOpenAutoFocus, breaking returnFocusRef)', () => {
    // 正反例校验：仅识别 ConfirmDialog 后代 JSX 属性，不误报注释与文本文案
    expect(
      hasAutoFocusAttrInsideConfirmDialog(
        '<ConfirmDialog>{/* avoid autoFocus */}<span>autoFocus</span></ConfirmDialog>',
        'comment-and-text.tsx'
      ).hasConfirmDialogAutoFocus
    ).toBe(false)
    expect(
      hasAutoFocusAttrInsideConfirmDialog(
        '<ConfirmDialog><input autoFocus /></ConfirmDialog>',
        'jsx-attr.tsx'
      ).hasConfirmDialogAutoFocus
    ).toBe(true)

    const featuresRoot = path.resolve(import.meta.dirname, '../features')
    const files = collectTsxFiles(featuresRoot)
    const confirmAutoFocusFiles: string[] = []
    let checkedConfirmDialogs = 0

    for (const file of files) {
      const rel = path.relative(featuresRoot, file).replace(/\\/g, '/')
      const source = readFileSync(file, 'utf8')
      const scan = hasAutoFocusAttrInsideConfirmDialog(source, rel)
      if (scan.hasConfirmDialogElement) checkedConfirmDialogs += 1
      if (scan.hasConfirmDialogAutoFocus) {
        confirmAutoFocusFiles.push(rel)
      }
    }

    expect(checkedConfirmDialogs).toBeGreaterThan(0)
    expect(confirmAutoFocusFiles).toEqual([])
  })
})

function hasAutoFocusAttrInsideConfirmDialog(
  source: string,
  fileName: string
): { hasConfirmDialogElement: boolean; hasConfirmDialogAutoFocus: boolean } {
  const sf = ts.createSourceFile(
    fileName,
    source,
    ts.ScriptTarget.Latest,
    true,
    ts.ScriptKind.TSX
  )
  let hasConfirmDialogElement = false
  let hasConfirmDialogAutoFocus = false

  const scanChildren = (node: ts.Node) => {
    if (
      ts.isJsxAttribute(node) &&
      ts.isIdentifier(node.name) &&
      node.name.text === 'autoFocus'
    ) {
      hasConfirmDialogAutoFocus = true
      return
    }
    ts.forEachChild(node, scanChildren)
  }

  const visit = (node: ts.Node) => {
    if (
      ts.isJsxElement(node) &&
      ts.isIdentifier(node.openingElement.tagName) &&
      node.openingElement.tagName.text === 'ConfirmDialog'
    ) {
      hasConfirmDialogElement = true
      for (const child of node.children) {
        scanChildren(child)
      }
    } else if (
      ts.isJsxSelfClosingElement(node) &&
      ts.isIdentifier(node.tagName) &&
      node.tagName.text === 'ConfirmDialog'
    ) {
      hasConfirmDialogElement = true
    }
    ts.forEachChild(node, visit)
  }

  visit(sf)
  return { hasConfirmDialogElement, hasConfirmDialogAutoFocus }
}

describe('web-ux foundation primitives', () => {
  it('adds destructive-outline button variant with destructive semantic classes and standard focus ring', () => {
    const html = renderToStaticMarkup(
      <Button variant='destructive-outline'>删除密钥</Button>
    )
    expect(html).toContain('border-destructive/45')
    expect(html).toContain('text-destructive')
    expect(html).toContain('hover:bg-destructive/10')
    expect(html).toContain('focus-visible:ring-ring/50')
    expect(html).toContain('删除密钥')
  })

  it('localizes ConfirmDialog defaults to Chinese, keeps accessible name while loading, and manages focus', () => {
    const onOpenChange = vi.fn()
    const triggerFocus = vi.fn()
    const fakeTrigger = {
      isConnected: true,
      focus: triggerFocus,
    } as unknown as HTMLElement
    const doc = {
      body: {},
      activeElement: fakeTrigger as unknown,
    }
    vi.stubGlobal('HTMLElement', Object)
    vi.stubGlobal('document', doc)

    // 1) Enter on external trigger opens idle dialog and captures trigger
    hookState.enabled = true
    hookState.values.length = 0
    hookState.refs.length = 0
    hookState.cursor = 0
    hookState.refCursor = 0
    hookState.effects.length = 0
    const idleEl = ConfirmDialog({
      open: true,
      onOpenChange,
      title: '删除密钥',
      desc: '删除后立即失效。',
      handleConfirm: () => undefined,
    })
    const idleHtml = renderToStaticMarkup(idleEl)
    expect(idleHtml).toContain('>取消</button>')
    expect(idleHtml).toContain('<span class="contents">确认</span></button>')
    expect(idleHtml).not.toContain('Cancel')
    expect(idleHtml).not.toContain('Continue')
    expect(mockAlertDialogState.tabIndex).toBe(-1)

    const openEvent = { preventDefault: vi.fn() }
    mockAlertDialogState.onOpenAutoFocus?.(openEvent)
    expect(openEvent.preventDefault).not.toHaveBeenCalled()

    const idleEsc = { preventDefault: vi.fn() }
    mockAlertDialogState.onEscapeKeyDown?.(idleEsc)
    expect(idleEsc.preventDefault).not.toHaveBeenCalled()
    mockAlertDialogState.onOpenChange?.(false)
    expect(onOpenChange).toHaveBeenCalledWith(false)

    // 2) Tab to confirm button -> Space triggers isLoading while disabled button still holds activeElement
    onOpenChange.mockClear()
    hookState.cursor = 0
    hookState.refCursor = 0
    hookState.effects.length = 0
    const loadingEl = ConfirmDialog({
      open: true,
      isLoading: true,
      destructive: true,
      confirmText: '删除当前密钥',
      onOpenChange,
      title: '删除密钥',
      desc: '删除后立即失效。',
      handleConfirm: () => undefined,
    })
    const loadingHtml = renderToStaticMarkup(loadingEl)
    expect(loadingHtml).toContain('aria-busy="true"')
    expect(loadingHtml).toContain('disabled="">取消</button>')
    expect(loadingHtml).toContain('animate-spin')
    expect(loadingHtml).toContain('opacity-0">删除当前密钥</span>')
    expect(loadingHtml).not.toContain('invisible')

    const contentRefObj = mockAlertDialogState.contentRef as {
      current: unknown
    }
    const disabledConfirmBtn = {
      matches: (selector: string) => selector === ':disabled',
    }
    const enabledInternalInput = {
      matches: () => false,
    }
    const contentFocus = vi.fn(() => {
      doc.activeElement = contentRefObj.current
    })

    // 2a) contains(active) === true AND active.matches(':disabled') === true -> moves focus to dialog container
    doc.activeElement = disabledConfirmBtn
    contentRefObj.current = {
      contains: (node: unknown) =>
        node === disabledConfirmBtn || node === contentRefObj.current,
      focus: contentFocus,
    }
    for (const effect of hookState.effects) effect()
    expect(contentFocus).toHaveBeenCalledTimes(1)
    expect(contentFocus).toHaveBeenCalledWith({ preventScroll: true })
    expect(doc.activeElement).toBe(contentRefObj.current)

    // 2b) contains(active) === true AND active is an enabled internal input -> preserves focus on input
    contentFocus.mockClear()
    doc.activeElement = enabledInternalInput
    contentRefObj.current = {
      contains: (node: unknown) => node === enabledInternalInput,
      focus: contentFocus,
    }
    for (const effect of hookState.effects) effect()
    expect(contentFocus).not.toHaveBeenCalled()
    expect(doc.activeElement).toBe(enabledInternalInput)

    // 2c) !contains(active) (focus already dropped to body) -> moves focus back to dialog container
    contentFocus.mockClear()
    doc.activeElement = doc.body
    contentRefObj.current = {
      contains: (node: unknown) => node === contentRefObj.current,
      focus: contentFocus,
    }
    for (const effect of hookState.effects) effect()
    expect(contentFocus).toHaveBeenCalledTimes(1)
    expect(doc.activeElement).toBe(contentRefObj.current)

    const loadingEsc = { preventDefault: vi.fn() }
    mockAlertDialogState.onEscapeKeyDown?.(loadingEsc)
    expect(loadingEsc.preventDefault).toHaveBeenCalledTimes(1)
    mockAlertDialogState.onOpenChange?.(false)
    expect(onOpenChange).not.toHaveBeenCalled()

    // 3) Closing restores focus to the still-connected external trigger captured on open
    const closeEvent = { preventDefault: vi.fn() }
    mockAlertDialogState.onCloseAutoFocus?.(closeEvent)
    expect(closeEvent.preventDefault).toHaveBeenCalledTimes(1)
    expect(triggerFocus).toHaveBeenCalledWith({ preventScroll: true })
  })

  it('focuses ConfirmDialog initialFocusRef on open while keeping returnFocusRef restoration intact and default focus unchanged when omitted', () => {
    const triggerFocus = vi.fn()
    const fakeTrigger = {
      isConnected: true,
      focus: triggerFocus,
    } as unknown as HTMLElement
    const initialInputFocus = vi.fn()
    const fakeInitialInput = {
      isConnected: true,
      focus: initialInputFocus,
    } as unknown as HTMLElement
    const doc = {
      body: {},
      activeElement: fakeTrigger as unknown,
    }
    vi.stubGlobal('HTMLElement', Object)
    vi.stubGlobal('document', doc)

    // 1) Without initialFocusRef: keeps default AlertDialog open focus behavior
    hookState.enabled = true
    hookState.values.length = 0
    hookState.refs.length = 0
    hookState.cursor = 0
    hookState.refCursor = 0
    hookState.effects.length = 0
    renderToStaticMarkup(
      ConfirmDialog({
        open: true,
        onOpenChange: () => undefined,
        title: '默认焦点',
        desc: '未传 initialFocusRef',
        handleConfirm: () => undefined,
      })
    )
    const defaultOpenEvent = { preventDefault: vi.fn() }
    mockAlertDialogState.onOpenAutoFocus?.(defaultOpenEvent)
    expect(defaultOpenEvent.preventDefault).not.toHaveBeenCalled()

    // 2) With initialFocusRef & !isLoading: focuses initialFocusRef on open and restores trigger on close
    hookState.cursor = 0
    hookState.refCursor = 0
    hookState.effects.length = 0
    renderToStaticMarkup(
      ConfirmDialog({
        open: true,
        onOpenChange: () => undefined,
        title: '关闭两步验证',
        desc: '请输入密码',
        initialFocusRef: { current: fakeInitialInput },
        returnFocusRef: { current: fakeTrigger },
        handleConfirm: () => undefined,
      })
    )
    const customOpenEvent = { preventDefault: vi.fn() }
    mockAlertDialogState.onOpenAutoFocus?.(customOpenEvent)
    expect(customOpenEvent.preventDefault).toHaveBeenCalledTimes(1)
    expect(initialInputFocus).toHaveBeenCalledWith({ preventScroll: true })

    const customCloseEvent = { preventDefault: vi.fn() }
    mockAlertDialogState.onCloseAutoFocus?.(customCloseEvent)
    expect(customCloseEvent.preventDefault).toHaveBeenCalledTimes(1)
    expect(triggerFocus).toHaveBeenCalledWith({ preventScroll: true })

    // 3) While isLoading=true: dialog container focus takes precedence over initialFocusRef
    initialInputFocus.mockClear()
    hookState.cursor = 0
    hookState.refCursor = 0
    hookState.effects.length = 0
    renderToStaticMarkup(
      ConfirmDialog({
        open: true,
        isLoading: true,
        onOpenChange: () => undefined,
        title: '提交中',
        desc: '请稍候',
        initialFocusRef: { current: fakeInitialInput },
        handleConfirm: () => undefined,
      })
    )
    const contentFocus = vi.fn()
    ;(mockAlertDialogState.contentRef as { current: unknown }).current = {
      contains: () => false,
      focus: contentFocus,
    }
    const loadingOpenEvent = { preventDefault: vi.fn() }
    mockAlertDialogState.onOpenAutoFocus?.(loadingOpenEvent)
    expect(loadingOpenEvent.preventDefault).toHaveBeenCalledTimes(1)
    expect(contentFocus).toHaveBeenCalledWith({ preventScroll: true })
    expect(initialInputFocus).not.toHaveBeenCalled()
  })

  it('renders PageHeader with h1 wrapping text, Main with #main-content, SkipToMain in Chinese, and NavGroup aria-current', () => {
    const pageHtml = renderToStaticMarkup(
      <PageHeader title='这是一个非常长且允许自动换行的页面标题'>
        <div>内容</div>
      </PageHeader>
    )
    expect(pageHtml).toContain('<main id="main-content" tabindex="-1"')
    expect(pageHtml).toContain('outline-none')
    expect(pageHtml).toContain('<h1')
    expect(pageHtml).toContain('break-words')
    expect(pageHtml).toContain('text-balance')
    expect(pageHtml).not.toContain('<h2')
    expect(pageHtml).not.toContain('truncate')

    const mainHtml = renderToStaticMarkup(<Main>正文</Main>)
    expect(mainHtml).toContain('<main id="main-content" tabindex="-1"')

    const skipEl = SkipToMain()
    const skipHtml = renderToStaticMarkup(skipEl)
    expect(skipHtml).toContain('跳到正文')
    expect(skipHtml).toContain('href="#main-content"')
    const focus = vi.fn()
    const preventDefault = vi.fn()
    vi.stubGlobal('document', {
      getElementById: (id: string) =>
        id === 'main-content' ? { focus } : null,
    })
    skipEl.props.onClick({ preventDefault } as never)
    expect(preventDefault).toHaveBeenCalledTimes(1)
    expect(focus).toHaveBeenCalledTimes(1)

    mockRouterState.href = '/logs'
    const navHtml = renderToStaticMarkup(
      <NavGroup
        title='监控'
        items={[
          { title: '总览', url: '/overview' },
          { title: '日志', url: '/logs' },
        ]}
      />
    )
    expect(navHtml).toContain('<a href="/logs" aria-current="page">')
    expect(navHtml).toContain('<a href="/overview">')
  })

  it('links SettingRow Label htmlFor to direct controls, SelectTrigger, and explicit id while avoiding dangling for', () => {
    const autoHtml = renderToStaticMarkup(
      <SettingRow label='自动关联'>
        <Input />
      </SettingRow>
    )
    const labelFor = autoHtml.match(/<label[^>]*for="([^"]+)"/)?.[1]
    const inputId = autoHtml.match(/<input[^>]*id="([^"]+)"/)?.[1]
    expect(labelFor).toBeTruthy()
    expect(inputId).toBe(labelFor)

    const customIdHtml = renderToStaticMarkup(
      <SettingRow label='自定义 ID' id='custom'>
        <Input />
      </SettingRow>
    )
    expect(customIdHtml).toContain('for="custom"')
    expect(customIdHtml).toContain('id="custom"')

    const selectHtml = renderToStaticMarkup(
      <SettingRow label='记录模式'>
        <Select value='normal' onValueChange={() => undefined}>
          <SelectTrigger>
            <SelectValue />
          </SelectTrigger>
        </Select>
      </SettingRow>
    )
    const selectFor = selectHtml.match(/<label[^>]*for="([^"]+)"/)?.[1]
    const triggerId = selectHtml.match(
      /<button[^>]*role="combobox"[^>]*id="([^"]+)"|<button[^>]*id="([^"]+)"[^>]*role="combobox"/
    )
    expect(selectFor).toBeTruthy()
    expect(triggerId?.[1] ?? triggerId?.[2]).toBe(selectFor)

    const existingHtml = renderToStaticMarkup(
      <SettingRow label='保留已有 ID' id='ignored'>
        <Input id='keep-me' />
      </SettingRow>
    )
    expect(existingHtml).toContain('for="keep-me"')
    expect(existingHtml).toContain('id="keep-me"')

    const explicitHtml = renderToStaticMarkup(
      <SettingRow label='显式关联' htmlFor='wrapped-input'>
        <div>
          <Input id='wrapped-input' />
        </div>
      </SettingRow>
    )
    expect(explicitHtml).toContain('for="wrapped-input"')
    expect(explicitHtml).not.toMatch(/<div[^>]*id="/)

    const explicitTriggerHtml = renderToStaticMarkup(
      <SettingRow label='保留 Trigger ID'>
        <Select value='normal' onValueChange={() => undefined}>
          <SelectTrigger id='explicit-trigger'>
            <SelectValue />
          </SelectTrigger>
        </Select>
      </SettingRow>
    )
    expect(explicitTriggerHtml).toContain('for="explicit-trigger"')
    expect(explicitTriggerHtml).toContain('id="explicit-trigger"')

    const roleControlHtml = renderToStaticMarkup(
      <SettingRow label='自定义角色开关'>
        <div id='role-switch' role='switch' aria-checked='true' />
      </SettingRow>
    )
    expect(roleControlHtml).toContain('for="role-switch"')

    const nonControlHtml = renderToStaticMarkup(
      <div>
        <SettingRow label='只读展示'>
          <span>未启用</span>
        </SettingRow>
        <SettingRow label='带 ID 的展示'>
          <span id='status-badge'>正常</span>
        </SettingRow>
        <SettingRow label='多控件组'>
          <div>
            <Input aria-label='一' />
            <Input aria-label='二' />
          </div>
        </SettingRow>
      </div>
    )
    expect(nonControlHtml).not.toMatch(/<label[^>]*for="/)
  })

  it('localizes ThemeSwitch aria-label, keyboard tooltip, coarse hit area, and menu options to Chinese', () => {
    const html = renderToStaticMarkup(<ThemeSwitch />)
    expect(html).toContain('aria-label="切换主题"')
    expect(html).toContain('pointer-coarse:after:min-h-11')
    expect(html).toContain('pointer-coarse:after:min-w-11')
    expect(html).not.toContain('scale-95')
    expect(html).toContain('浅色')
    expect(html).toContain('深色')
    expect(html).toContain('跟随系统')
    expect(html).not.toContain('Toggle theme')
    expect(html).not.toContain('Light')
    expect(html).not.toContain('Dark')
    expect(html).not.toContain('System')

    hookState.enabled = true
    const renderSwitch = () => {
      hookState.cursor = 0
      hookState.refCursor = 0
      return ThemeSwitch()
    }
    const initialTree = renderSwitch()
    expect(
      findElement(initialTree, (el) => el.props.role === 'tooltip')
    ).toBeNull()
    const triggerBtn = findElement(
      initialTree,
      (el) => el.props['aria-label'] === '切换主题'
    )
    expect(triggerBtn).not.toBeNull()
    ;(triggerBtn!.props.onFocus as () => void)()
    const focusedTree = renderSwitch()
    const tooltip = findElement(
      focusedTree,
      (el) => el.props.role === 'tooltip'
    )
    expect(tooltip).not.toBeNull()
    expect(tooltip!.props.children).toBe('切换主题')
    ;(
      findElement(focusedTree, (el) => el.props['aria-label'] === '切换主题')!
        .props.onKeyDown as (e: { key: string }) => void
    )({ key: 'Escape' })
    expect(
      findElement(renderSwitch(), (el) => el.props.role === 'tooltip')
    ).toBeNull()
  })

  it('expands CopyChip/CopyButton hit area, shows keyboard tooltip, and toasts error on click failure', async () => {
    const chipHtml = renderToStaticMarkup(<CopyChip text='sk-test' />)
    const btnHtml = renderToStaticMarkup(
      <CopyButton text='echo hi' label='复制命令' />
    )
    expect(chipHtml).toContain('sk-test')
    expect(chipHtml).toContain('pointer-coarse:after:min-h-11')
    expect(btnHtml).toContain('aria-label="复制命令"')
    expect(btnHtml).toContain('pointer-coarse:after:min-h-11')

    const errorSpy = vi.spyOn(toast, 'error').mockImplementation(() => '')
    const successSpy = vi.spyOn(toast, 'success').mockImplementation(() => '')
    vi.stubGlobal('window', {
      isSecureContext: true,
      setTimeout: vi.fn(),
      clearTimeout: vi.fn(),
    })
    vi.stubGlobal('navigator', {
      clipboard: {
        writeText: vi.fn().mockRejectedValue(new Error('denied')),
      },
    })
    vi.stubGlobal('document', {
      activeElement: null,
      body: { appendChild: vi.fn() },
      createElement: () => ({
        value: '',
        style: {},
        setAttribute: vi.fn(),
        focus: vi.fn(),
        select: vi.fn(),
        setSelectionRange: vi.fn(),
        remove: vi.fn(),
      }),
      execCommand: () => false,
    })

    hookState.enabled = true
    hookState.values.length = 0
    hookState.refs.length = 0
    hookState.cursor = 0
    hookState.refCursor = 0
    const chipEl = CopyChip({ text: 'sk-test' })
    const chipBtn = findElement(chipEl, (el) => el.type === 'button')
    ;(chipBtn!.props.onClick as () => void)()
    await vi.waitFor(() => {
      expect(errorSpy).toHaveBeenCalledWith('复制失败，请手动复制')
    })
    expect(successSpy).not.toHaveBeenCalled()

    errorSpy.mockClear()
    hookState.values.length = 0
    hookState.refs.length = 0
    const renderCopyBtn = () => {
      hookState.cursor = 0
      hookState.refCursor = 0
      return CopyButton({ text: 'echo hi', label: '复制命令' })
    }
    const copyTree = renderCopyBtn()
    const copyBtn = findElement(copyTree, (el) => el.type === 'button')
    ;(copyBtn!.props.onFocus as () => void)()
    const tipTree = renderCopyBtn()
    const tip = findElement(tipTree, (el) => el.props.role === 'tooltip')
    expect(tip?.props.children).toBe('复制命令')
    ;(
      findElement(tipTree, (el) => el.type === 'button')!.props
        .onClick as () => void
    )()
    await vi.waitFor(() => {
      expect(errorSpy).toHaveBeenCalledWith('复制失败，请手动复制')
    })
    expect(successSpy).not.toHaveBeenCalled()
  })
})

describe('shared components accessibility (Group K)', () => {
  it('keeps focus inside ConfirmDialog when clicking overlay or content while loading', () => {
    const contentFocus = vi.fn()
    const doc = {
      body: {},
      activeElement: null as unknown,
      hasFocus: () => true,
    }
    vi.stubGlobal('document', doc)

    hookState.enabled = true
    hookState.values.length = 0
    hookState.refs.length = 0
    hookState.cursor = 0
    hookState.refCursor = 0
    hookState.effects.length = 0

    renderToStaticMarkup(
      ConfirmDialog({
        open: true,
        isLoading: true,
        onOpenChange: () => undefined,
        title: '删除中',
        desc: '请等待完成',
        handleConfirm: () => undefined,
      })
    )

    const contentRefObj = mockAlertDialogState.contentRef as {
      current: unknown
    }
    contentRefObj.current = {
      contains: (node: unknown) => node === contentRefObj.current,
      focus: contentFocus,
    }
    doc.activeElement = contentRefObj.current

    const mouseEvent = {
      target: contentRefObj.current,
      preventDefault: vi.fn(),
    }
    mockAlertDialogState.onMouseDown?.(mouseEvent)
    expect(mouseEvent.preventDefault).toHaveBeenCalledTimes(1)

    const overlayEl = AlertDialogOverlay({})
    const overlayEvent = { defaultPrevented: false, preventDefault: vi.fn() }
    ;(overlayEl.props.onMouseDown as (e: typeof overlayEvent) => void)(
      overlayEvent
    )
    expect(overlayEvent.preventDefault).toHaveBeenCalledTimes(1)

    contentFocus.mockClear()
    mockAlertDialogState.onBlur?.({ relatedTarget: null })
    expect(contentFocus).toHaveBeenCalledWith({ preventScroll: true })
  })

  it('upgrades Table, Dialog, Sheet, PasswordInput, QueryGate, and Tabs shared accessibility primitives', () => {
    const tableHtml = renderToStaticMarkup(
      <Table aria-label='测试表格'>
        <TableHeader>
          <TableRow>
            <TableHead>名称</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          <TableRow>
            <TableCell>行1</TableCell>
          </TableRow>
        </TableBody>
      </Table>
    )
    expect(tableHtml).toContain('role="region"')
    expect(tableHtml).toContain('tabindex="0"')
    expect(tableHtml).toContain('aria-label="测试表格"')
    expect(tableHtml).toContain('<th data-slot="table-head" scope="col"')

    const defaultTableHtml = renderToStaticMarkup(
      <Table>
        <TableBody>
          <TableRow>
            <TableCell>1</TableCell>
          </TableRow>
        </TableBody>
      </Table>
    )
    expect(defaultTableHtml).toContain('aria-label="数据表格"')

    const pwHtml = renderToStaticMarkup(<PasswordInput id='pw-audit' />)
    expect(pwHtml).toContain('aria-pressed="false"')
    expect(pwHtml).toContain('>显示密码<')
    expect(pwHtml).not.toContain('Show password')

    const gateWithoutRetry = renderToStaticMarkup(
      <QueryGate loading={false} error={new Error('网络超时')}>
        <div>ok</div>
      </QueryGate>
    )
    expect(gateWithoutRetry).toContain('加载失败')
    expect(gateWithoutRetry).toContain('网络超时')
    expect(gateWithoutRetry).not.toContain('>重试<')

    const onRetry = vi.fn()
    const gateEl = QueryGate({
      loading: false,
      error: new Error('网络超时'),
      onRetry,
      children: <div>ok</div>,
    }) as ReactElement
    const gateWithRetry = renderToStaticMarkup(gateEl)
    expect(gateWithRetry).toContain('>重试<')
    ;(
      findElement(gateEl, (el) => el.type === Button)!.props
        .onClick as () => void
    )()
    expect(onRetry).toHaveBeenCalledTimes(1)

    const tabsHtml = renderToStaticMarkup(
      <Tabs value='a'>
        <TabsList aria-label='测试页签'>
          <TabsTrigger value='a'>页签 A</TabsTrigger>
          <TabsTrigger value='b'>页签 B</TabsTrigger>
        </TabsList>
      </Tabs>
    )
    expect(tabsHtml).toContain('scroll-px-5')
    expect(tabsHtml).toContain('shrink-0')
    expect(tabsHtml).toContain('no-repeat local')
    expect(tabsHtml).toContain(
      'forced-colors:data-[state=active]:border-[Highlight]'
    )

    expect(
      readFileSync(path.resolve(import.meta.dirname, './ui/dialog.tsx'), 'utf8')
    ).toContain('关闭')
    expect(
      readFileSync(path.resolve(import.meta.dirname, './ui/sheet.tsx'), 'utf8')
    ).toContain('关闭')
    expect(typeof Dialog).toBe('function')
    expect(typeof DialogContent).toBe('function')
    expect(typeof DialogTitle).toBe('function')
    expect(typeof Sheet).toBe('function')
    expect(typeof SheetContent).toBe('function')
    expect(typeof SheetTitle).toBe('function')
  })
})
