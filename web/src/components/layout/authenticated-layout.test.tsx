import type {
  ButtonHTMLAttributes,
  CSSProperties,
  ElementType,
  ReactNode,
} from 'react'
import type * as ReactModule from 'react'
import { QueryClient } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { LS_TOKEN } from '@/lib/session'
import { ThemeSwitch } from '@/components/theme-switch'
import { AuthenticatedLayout } from './authenticated-layout'

const mocks = vi.hoisted(() => ({
  guideUsed: false as boolean | undefined,
  backendMode: 'standalone' as 'standalone' | 'afo',
  effects: [] as (() => void)[],
  navigate: vi.fn(),
  invalidate: vi.fn(async () => {}),
  removeQueries: vi.fn(),
  captureButtons: false,
  buttons: [] as Array<ButtonHTMLAttributes<HTMLButtonElement>>,
  isMobile: false,
  theme: 'system' as 'dark' | 'light' | 'system',
  resolvedTheme: 'dark' as 'dark' | 'light',
  sidebarInsetClassName: undefined as string | undefined,
}))

vi.mock('react', async (importOriginal) => ({
  ...(await importOriginal<typeof ReactModule>()),
  useEffect: (effect: () => void) => mocks.effects.push(effect),
}))

function captureAuthButtons<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (mocks.captureButtons && type === 'button') {
      mocks.buttons.push(props as ButtonHTMLAttributes<HTMLButtonElement>)
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: captureAuthButtons(actual.jsx),
    jsxs: captureAuthButtons(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureAuthButtons(actual.jsxDEV),
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => ({ removeQueries: mocks.removeQueries }),
  useQuery: () => ({
    data: {
      guide_used: mocks.guideUsed,
      backend_mode: mocks.backendMode,
      afo_mode:
        mocks.backendMode === 'afo'
          ? { enabled: true, default_anthropic_kernel: 'crag-debian13' }
          : { enabled: false },
    },
  }),
}))
vi.mock('@tanstack/react-router', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-router')>()),
  createFileRoute: () => (options: unknown) => ({ options }),
  redirect: (options: unknown) => ({ isRedirect: true, options }),
  Outlet: () => <main>requested page</main>,
  useNavigate: () => mocks.navigate,
  useRouter: () => ({
    invalidate: mocks.invalidate,
    history: { go: vi.fn() },
  }),
  useRouterState: () => '/crag-subscription',
}))
vi.mock('@/lib/cookies', () => ({ getCookie: () => undefined }))
vi.mock('@/hooks/use-mobile', () => ({
  useIsMobile: () => mocks.isMobile,
}))
vi.mock('@/context/theme-provider', () => ({
  useTheme: () => ({
    defaultTheme: 'system',
    theme: mocks.theme,
    resolvedTheme: mocks.resolvedTheme,
    setTheme: vi.fn(),
    resetTheme: vi.fn(),
  }),
}))
vi.mock('@/components/ui/sheet', () => ({
  Sheet: ({ children, open }: { children: ReactNode; open?: boolean }) => (
    <div data-mock-sheet='true' data-open={String(Boolean(open))}>
      {children}
    </div>
  ),
  SheetContent: ({
    children,
    className,
    style,
    ...props
  }: {
    children: ReactNode
    className?: string
    style?: CSSProperties
    'data-mobile'?: string
  }) => (
    <div
      data-mock-sheet-content='true'
      data-mobile={props['data-mobile']}
      className={className}
      style={style}
    >
      {children}
    </div>
  ),
  SheetHeader: ({
    children,
    className,
  }: {
    children: ReactNode
    className?: string
  }) => <div className={className}>{children}</div>,
  SheetTitle: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
  SheetDescription: ({ children }: { children: ReactNode }) => (
    <p>{children}</p>
  ),
}))
vi.mock('@radix-ui/react-dialog', () => ({
  Root: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  Trigger: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  Portal: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  Overlay: ({ className }: { className?: string }) => (
    <div className={className} />
  ),
  Content: ({
    children,
    className,
  }: {
    children: ReactNode
    className?: string
  }) => (
    <div data-slot='dialog-content' className={className}>
      {children}
    </div>
  ),
  Close: ({
    children,
    className,
  }: {
    children: ReactNode
    className?: string
  }) => <button className={className}>{children}</button>,
  Title: ({ children }: { children: ReactNode }) => <h2>{children}</h2>,
  Description: ({ children }: { children: ReactNode }) => <p>{children}</p>,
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
}))
vi.mock('@/features/welcome/queries', () => ({
  onboardingQueryOptions: () => ({ queryKey: ['onboarding'] }),
}))
vi.mock('@/context/layout-provider', () => ({
  LayoutProvider: ({ children }: { children: ReactNode }) => <>{children}</>,
}))
vi.mock('@/context/search-provider', () => ({
  SearchProvider: ({ children }: { children: ReactNode }) => <>{children}</>,
}))
vi.mock('@/components/ui/sidebar', () => ({
  SidebarProvider: ({ children }: { children: ReactNode }) => <>{children}</>,
  SidebarInset: ({
    children,
    className,
  }: {
    children: ReactNode
    className?: string
  }) => {
    mocks.sidebarInsetClassName = className
    return <>{children}</>
  },
}))
vi.mock('@/components/layout/app-header', () => ({ AppHeader: () => null }))
vi.mock('@/components/layout/app-sidebar', () => ({ AppSidebar: () => null }))
vi.mock('@/components/layout/star-hint', () => ({ StarHint: () => null }))
vi.mock('@/components/skip-to-main', () => ({ SkipToMain: () => null }))

beforeEach(() => {
  mocks.backendMode = 'standalone'
  mocks.effects.length = 0
  mocks.navigate.mockReset()
  mocks.isMobile = false
  mocks.theme = 'system'
  mocks.resolvedTheme = 'dark'
  mocks.sidebarInsetClassName = undefined
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('authenticated console navigation', () => {
  it.each([false, true, undefined])(
    'keeps the requested page when guide_used is %s',
    (guideUsed) => {
      mocks.guideUsed = guideUsed
      const html = renderToStaticMarkup(<AuthenticatedLayout />)
      for (const effect of mocks.effects) effect()
      expect(html).toContain('requested page')
      expect(html).not.toContain('AFO 协同后端模式')
      expect(mocks.navigate).not.toHaveBeenCalled()
    }
  )

  it('renders the AFO backend mode banner only in afo mode', () => {
    mocks.backendMode = 'afo'
    const html = renderToStaticMarkup(<AuthenticatedLayout />)
    expect(html).toContain('AFO 协同后端模式')
    expect(html).toContain('crag-debian13')
    expect(html).toContain('max-md:hidden')
  })

  it('configures SidebarInset with min-w-0, pt-safe, and dvh viewport sizing', () => {
    renderToStaticMarkup(<AuthenticatedLayout />)
    expect(mocks.sidebarInsetClassName).toContain('min-w-0')
    expect(mocks.sidebarInsetClassName).toContain('pt-safe')
    expect(mocks.sidebarInsetClassName).toContain(
      'has-data-[layout=fixed]:h-dvh'
    )
    expect(mocks.sidebarInsetClassName).not.toContain('svh')
  })
})

describe('mobile shell primitives', () => {
  it('renders mobile Sheet drawer even when collapsible="none", while keeping static sidebar on desktop', async () => {
    const actualSidebar = await vi.importActual<
      typeof import('@/components/ui/sidebar')
    >('@/components/ui/sidebar')
    const { Sidebar, SidebarInset, SidebarProvider, SidebarTrigger } =
      actualSidebar

    mocks.isMobile = true
    const mobileHtml = renderToStaticMarkup(
      <SidebarProvider>
        <Sidebar collapsible='none'>nav</Sidebar>
        <SidebarInset>
          <SidebarTrigger />
        </SidebarInset>
      </SidebarProvider>
    )
    expect(mobileHtml).toContain('data-mock-sheet="true"')
    expect(mobileHtml).toContain('data-mobile="true"')
    expect(mobileHtml).toContain('min(18rem, calc(100vw - 1.5rem))')
    expect(mobileHtml).toContain('pt-safe')
    expect(mobileHtml).toContain('pb-safe')
    expect(mobileHtml).toContain('pl-safe')
    expect(mobileHtml).toContain('data-slot="sidebar-inset"')
    expect(mobileHtml).toContain('min-w-0')
    expect(mobileHtml).toContain('pointer-coarse:after:min-h-11')
    expect(mobileHtml).toContain('pointer-coarse:after:min-w-11')

    mocks.isMobile = false
    const desktopHtml = renderToStaticMarkup(
      <SidebarProvider>
        <Sidebar collapsible='none'>nav</Sidebar>
      </SidebarProvider>
    )
    expect(desktopHtml).not.toContain('data-mock-sheet="true"')
    expect(desktopHtml).toContain('data-slot="sidebar"')
  })

  it('syncs meta[name="theme-color"] from resolvedTheme when theme is system', () => {
    const setAttribute = vi.fn()
    vi.stubGlobal('document', {
      querySelector: () => ({ setAttribute }),
    })

    mocks.theme = 'system'
    mocks.resolvedTheme = 'dark'
    renderToStaticMarkup(<ThemeSwitch />)
    for (const effect of mocks.effects) effect()
    expect(setAttribute).toHaveBeenLastCalledWith('content', '#0b0c0f')

    mocks.effects.length = 0
    mocks.resolvedTheme = 'light'
    renderToStaticMarkup(<ThemeSwitch />)
    for (const effect of mocks.effects) effect()
    expect(setAttribute).toHaveBeenLastCalledWith('content', '#fdfdfe')
  })

  it('applies responsive scrolling and padding to DialogContent while letting p-0/overflow-hidden override cleanly', async () => {
    const { DialogContent } = await import('@/components/ui/dialog')
    const defaultHtml = renderToStaticMarkup(
      <DialogContent>body</DialogContent>
    )
    const defaultClasses =
      defaultHtml
        .match(/data-slot="dialog-content" class="([^"]+)"/)?.[1]
        ?.split(/\s+/) ?? []
    expect(defaultClasses).toEqual(
      expect.arrayContaining([
        'max-h-[90dvh]',
        'flex-col',
        'overflow-hidden',
        'p-4',
        'sm:p-6',
      ])
    )
    expect(defaultClasses).not.toContain('overflow-y-auto')

    const bodyClasses =
      defaultHtml
        .match(/data-slot="dialog-body" class="([^"]+)"/)?.[1]
        ?.split(/\s+/) ?? []
    expect(bodyClasses).toEqual(
      expect.arrayContaining([
        'min-h-0',
        'flex-1',
        'overflow-y-auto',
        'overscroll-contain',
      ])
    )

    const overrideHtml = renderToStaticMarkup(
      <DialogContent className='overflow-hidden p-0'>cmd</DialogContent>
    )
    const overrideClasses =
      overrideHtml
        .match(/data-slot="dialog-content" class="([^"]+)"/)?.[1]
        ?.split(/\s+/) ?? []
    expect(overrideClasses).toEqual(
      expect.arrayContaining(['overflow-hidden', 'p-0'])
    )
    expect(overrideClasses).not.toContain('overflow-y-auto')
    expect(overrideClasses).not.toContain('sm:p-6')
    expect(overrideClasses).not.toContain('p-4')
  })

  it('shows cold-start skeleton and retryable error on _authenticated route guard while preserving 401/role redirects', async () => {
    const { AuthenticatedError } =
      await import('@/features/auth/authenticated-route-shell')
    const { Route } = await import('@/routes/_authenticated/route')

    const opts = Route.options as {
      pendingMs?: number
      pendingMinMs?: number
      pendingComponent?: () => ReactNode
      errorComponent?: typeof AuthenticatedError
      beforeLoad?: (ctx: {
        context: { queryClient: QueryClient }
        location: { pathname: string; href: string }
        preload: boolean
      }) => Promise<unknown>
    }
    expect(opts.pendingComponent).toBeDefined()
    expect(opts.errorComponent).toBeDefined()
    expect(opts.pendingMs).toBe(150)

    const Pending = opts.pendingComponent!
    const pendingHtml = renderToStaticMarkup(<Pending />)
    expect(pendingHtml).toContain('<main')
    expect(pendingHtml).toContain('aria-busy="true"')

    const storage = new Map([[LS_TOKEN, 'panel-token']])
    vi.stubGlobal('location', { hostname: 'console.example' })
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
      removeItem: (k: string) => storage.delete(k),
    })

    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ error: { message: 'upstream 503' } }), {
          status: 503,
          headers: { 'Content-Type': 'application/json' },
        })
      )
      .mockResolvedValueOnce(
        new Response(JSON.stringify({ error: { message: 'upstream 503' } }), {
          status: 503,
          headers: { 'Content-Type': 'application/json' },
        })
      )
      .mockResolvedValueOnce(
        new Response(
          JSON.stringify({
            user: 'alice',
            role: 'admin',
            views: ['overview', 'crag-subscription'],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } }
        )
      )
    vi.stubGlobal('fetch', fetchMock)

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: 0 } },
    })

    // 1. 冷启动 /me 返回 503：beforeLoad 抛出错误交给 AuthenticatedError，而非跳走或白屏
    const firstErr = await opts
      .beforeLoad?.({
        context: { queryClient },
        location: {
          pathname: '/crag-subscription',
          href: '/crag-subscription',
        },
        preload: false,
      })
      .then(
        () => null,
        (e: unknown) => e
      )
    expect(firstErr).toBeInstanceOf(Error)
    expect((firstErr as Error).message).toContain('upstream 503')

    const reset = vi.fn()
    mocks.captureButtons = true
    mocks.buttons = []
    mocks.removeQueries.mockReset()
    mocks.invalidate.mockClear()
    const errorHtml = renderToStaticMarkup(
      <AuthenticatedError error={firstErr} reset={reset} />
    )
    mocks.captureButtons = false
    expect(errorHtml).toContain('加载失败')
    expect(errorHtml).toContain('upstream 503')
    expect(errorHtml).toContain('重试')

    // 2. 点击重试 -> 清理失败缓存、重置边界、重新执行路由守卫
    const retryBtn = mocks.buttons.find((b) =>
      renderToStaticMarkup(<>{b.children}</>).includes('重试')
    )
    expect(retryBtn).toBeDefined()
    retryBtn?.onClick?.({} as never)
    await Promise.resolve()
    expect(mocks.removeQueries).toHaveBeenCalledWith({
      queryKey: ['panel', 'me'],
    })
    expect(reset).toHaveBeenCalledOnce()
    expect(mocks.invalidate).toHaveBeenCalledWith({ forcePending: true })

    // 3. 分包资源加载失败（asset 错误）时给出中文刷新提示并调用 window.location.reload()
    const reload = vi.fn()
    vi.stubGlobal('window', { location: { reload } })
    mocks.captureButtons = true
    mocks.buttons = []
    const assetHtml = renderToStaticMarkup(
      <AuthenticatedError
        error={
          new Error('Failed to fetch dynamically imported module: chunk.js')
        }
        reset={reset}
      />
    )
    mocks.captureButtons = false
    expect(assetHtml).toContain('页面资源加载失败')
    expect(assetHtml).toContain('刷新页面')
    const reloadBtn = mocks.buttons.find((b) =>
      renderToStaticMarkup(<>{b.children}</>).includes('刷新页面')
    )
    expect(reloadBtn).toBeDefined()
    reloadBtn?.onClick?.({} as never)
    expect(reload).toHaveBeenCalledOnce()
  })
})
