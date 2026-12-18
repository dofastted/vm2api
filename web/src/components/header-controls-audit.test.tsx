import type { ReactNode } from 'react'
import type { MeResponse } from '@/types/panel-auth'
import { readdirSync, readFileSync } from 'node:fs'
import path from 'node:path'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { NO_AUTOFILL_TOKEN } from '@/lib/autofill'
import { copyText } from '@/lib/clipboard'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { CopyButton, CopyChip } from '@/components/copy-chip'
import { Main } from '@/components/layout/main'
import { NavGroup } from '@/components/layout/nav-group'
import { PageHeader } from '@/components/page-header'
import { PasswordInput } from '@/components/password-input'
import { SettingRow } from '@/components/setting-row'
import { SkipToMain } from '@/components/skip-to-main'
import { ThemeSwitch } from '@/components/theme-switch'
import { CommandMenu } from './command-menu'
import { ConfigDrawer } from './config-drawer'
import { ProfileDropdown } from './profile-dropdown'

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
  }: {
    children: ReactNode
    onEscapeKeyDown?: (event: { preventDefault: () => void }) => void
  }) => {
    mockAlertDialogState.onEscapeKeyDown = onEscapeKeyDown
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

vi.mock('@/context/layout-provider', () => ({
  useLayout: () => ({
    defaultVariant: 'inset',
    variant: 'inset',
    setVariant: vi.fn(),
    defaultCollapsible: 'icon',
    collapsible: 'icon',
    setCollapsible: vi.fn(),
    resetLayout: vi.fn(),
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
  mockAuthState.user = 'admin'
  mockAuthState.me = null
  mockRouterState.href = '/overview'
  mockAlertDialogState.onOpenChange = undefined
  mockAlertDialogState.onEscapeKeyDown = undefined
  vi.unstubAllGlobals()
})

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
})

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

  it('localizes ConfirmDialog defaults to Chinese and locks dismissal while isLoading', () => {
    const onOpenChange = vi.fn()
    const idleHtml = renderToStaticMarkup(
      <ConfirmDialog
        open
        onOpenChange={onOpenChange}
        title='删除密钥'
        desc='删除后立即失效。'
        handleConfirm={() => undefined}
      />
    )
    expect(idleHtml).toContain('>取消</button>')
    expect(idleHtml).toContain('<span class="contents">确认</span></button>')
    expect(idleHtml).not.toContain('Cancel')
    expect(idleHtml).not.toContain('Continue')

    const idleEsc = { preventDefault: vi.fn() }
    mockAlertDialogState.onEscapeKeyDown?.(idleEsc)
    expect(idleEsc.preventDefault).not.toHaveBeenCalled()
    mockAlertDialogState.onOpenChange?.(false)
    expect(onOpenChange).toHaveBeenCalledWith(false)

    onOpenChange.mockClear()
    const loadingHtml = renderToStaticMarkup(
      <ConfirmDialog
        open
        isLoading
        destructive
        onOpenChange={onOpenChange}
        title='删除密钥'
        desc='删除后立即失效。'
        handleConfirm={() => undefined}
      />
    )
    expect(loadingHtml).toContain('aria-busy="true"')
    expect(loadingHtml).toContain('disabled="">取消</button>')
    expect(loadingHtml).toContain('animate-spin')
    const loadingEsc = { preventDefault: vi.fn() }
    mockAlertDialogState.onEscapeKeyDown?.(loadingEsc)
    expect(loadingEsc.preventDefault).toHaveBeenCalledTimes(1)
    mockAlertDialogState.onOpenChange?.(false)
    expect(onOpenChange).not.toHaveBeenCalled()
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

  it('links SettingRow Label htmlFor to control id automatically and preserves explicit ids', () => {
    const autoHtml = renderToStaticMarkup(
      <SettingRow label='自动关联'>
        <Input />
      </SettingRow>
    )
    const labelFor = autoHtml.match(/<label[^>]*for="([^"]+)"/)?.[1]
    const inputId = autoHtml.match(/<input[^>]*id="([^"]+)"/)?.[1]
    expect(labelFor).toBeTruthy()
    expect(inputId).toBe(labelFor)

    const existingHtml = renderToStaticMarkup(
      <SettingRow label='保留已有 ID'>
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
  })

  it('localizes ThemeSwitch sr-only label and menu options to Chinese', () => {
    const html = renderToStaticMarkup(<ThemeSwitch />)
    expect(html).toContain('切换主题')
    expect(html).toContain('浅色')
    expect(html).toContain('深色')
    expect(html).toContain('跟随系统')
    expect(html).not.toContain('Toggle theme')
    expect(html).not.toContain('Light')
    expect(html).not.toContain('Dark')
    expect(html).not.toContain('System')
  })

  it('renders CopyChip/CopyButton and returns false from copyText when clipboard fails', async () => {
    const chipHtml = renderToStaticMarkup(<CopyChip text='sk-test' />)
    const btnHtml = renderToStaticMarkup(
      <CopyButton text='echo hi' label='复制命令' />
    )
    expect(chipHtml).toContain('sk-test')
    expect(btnHtml).toContain('aria-label="复制命令"')

    vi.stubGlobal('window', { isSecureContext: true })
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
    await expect(copyText('secret')).resolves.toBe(false)
  })
})
