import {
  environmentManager,
  QueryClient,
  QueryClientProvider,
  QueryObserver,
} from '@tanstack/react-query'
import type { MeResponse } from '@/types/panel-auth'
import type { Dashboard } from '@/types/panel-overview'
import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { toast } from 'sonner'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { switchPhoneView } from '@/lib/phone-view'
import { LS_TOKEN, LS_USER, sessionEpoch } from '@/lib/session'
import { guardPanelRoute } from '@/features/auth/route-guard'
import type {
  GeminiEnvironment,
  GeminiInventory,
} from '@/features/import/gemini-environments'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { QuotaReminder } from '@/features/keys/quota-reconciliation'
import { LogsAppearanceControls } from '@/features/logs/logs-appearance-popover'
import { DEFAULT_LOGS_APPEARANCE } from '@/features/logs/logs-display-prefs'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { BACKGROUND_POLL_MS } from '@/features/vm/use-vm-slots'
import { parseTreePrefs } from '@/features/vm/vm-tree-model'
import indexHtml from '../../../index.html?raw'
import { CardMore } from './card-more'
import { JumpBar } from './jump-bar'
import {
  MOBILE_VM_DEFAULTS,
  parseMobileVmPrefs,
  readMobileVmPrefs,
  writeMobileVmPrefs,
} from './mobile-prefs'
import { DashboardTodoBadge } from './mobile-shell'
import {
  activeTab,
  badgeText,
  dashboardTodoQueries,
  mobileTabs,
  shouldReuseDashboardForTodoBadge,
} from './mobile-tabs'
import { todoLists } from './todo-model'

const viewport = vi.hoisted(() => ({ mobile: false }))
vi.mock('@/hooks/use-mobile', () => ({ useIsMobile: () => viewport.mobile }))
vi.mock('@/stores/auth-store', () => ({
  useAuthStore: (selector: (s: { me: null }) => unknown) =>
    selector({ me: null }),
}))

const tabs = (role: string | null, views: string[] | null) =>
  mobileTabs(role == null ? null : { role, views }).map((tab) => tab.to)

describe('bottom navigation', () => {
  it('shows only what the account can open', () => {
    expect(tabs('admin', null)).toEqual([
      '/todo',
      '/vm',
      '/logs',
      '/keys',
      '/more',
    ])
    expect(tabs('user', ['vm', 'logs', 'keys'])).toEqual([
      '/todo',
      '/vm',
      '/logs',
      '/keys',
      '/more',
    ])
    expect(tabs('super', ['overview', 'logs', 'vm'])).toEqual([
      '/todo',
      '/vm',
      '/logs',
      '/more',
    ])
    expect(tabs('user', ['keys'])).toEqual(['/keys', '/more'])
  })

  it('shows nothing before /me and only 更多 for an unknown role', () => {
    expect(tabs(null, null)).toEqual([])
    expect(tabs('guest', ['vm', 'logs'])).toEqual(['/more'])
  })

  it('marks the tab a page belongs to', () => {
    expect(activeTab('/todo')).toBe('/todo')
    expect(activeTab('/vm/vm-a-01')).toBe('/vm')
    expect(activeTab('/VM/')).toBe('/vm')
    expect(activeTab('/statistics')).toBe('/more')
    expect(activeTab('/vmx')).toBe('/more')
  })

  it('keeps the badge short', () => {
    expect(badgeText(0)).toBeNull()
    expect(badgeText(7)).toBe('7')
    expect(badgeText(312)).toBe('99+')
  })
})

const slot = (id: string, over: Partial<Vm> = {}): Vm =>
  ({
    id,
    has_token: true,
    availability_state: 'available',
    schedule_state: 'schedulable',
    schedulable: true,
    ...over,
  }) as Vm

describe('待办', () => {
  it('only reminds about actionable requests and keeps old holds in key details', () => {
    const render = (pending: number, keyId?: string) => {
      const qc = new QueryClient()
      qc.setQueryData(
        ['panel', 'quota-reconciliation', sessionEpoch(), keyId, 0, false],
        {
          pending,
          uncertain: 123,
          items: [],
          page_size: 30,
          budget: keyId ? { used: 1, limit: 200, held: 123 } : null,
        }
      )
      return renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <QuotaReminder keyId={keyId} />
        </QueryClientProvider>
      )
    }
    expect(render(0)).toBe('')
    const mixed = render(2)
    expect(mixed).toContain('请求次数待核对 2 条')
    expect(mixed).not.toContain('还不能确定')
    expect(render(0, 'key')).toContain('还不能确定 123 次')
  })

  const dead = slot('dead', {
    availability_state: 'unavailable',
    schedule_state: 'unschedulable',
    unschedulable_reason: 'oauth_revoked',
    schedulable: false,
  })
  const off = slot('off', {
    availability_state: 'unavailable',
    schedule_state: 'off',
    schedulable: false,
  })
  const cooling = slot('cooling', {
    restricted: true,
    schedule_state: 'restricted',
    restriction_reason: 'cooldown',
  } as Partial<Vm>)

  it('counts only slots that need a person, not the ones switched off by hand', () => {
    const lists = todoLists([slot('ok'), dead, off, cooling])
    expect(lists.todo.map((vm) => vm.id)).toEqual(['dead'])
    expect(lists.waiting.map((vm) => vm.id)).toEqual(['cooling'])
    expect(lists.manual).toBe(1)
    expect(lists.normal).toBe(1)
  })

  it('is empty when everything runs or was switched off by hand', () => {
    expect(todoLists([slot('ok'), off]).todo).toEqual([])
  })
})

describe('phone view preferences', () => {
  let storage: Map<string, string>
  beforeEach(() => {
    storage = new Map([[LS_USER, 'ops']])
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => storage.set(key, value),
      removeItem: (key: string) => storage.delete(key),
    })
  })
  afterEach(() => vi.unstubAllGlobals())

  it('survives a reload and leaves every desktop preference alone', () => {
    const desktop = {
      'kin.vm.tree:ops': '{"theme":"tree","manual":true,"order":["b","a"]}',
      'kin.vm.list-view-state:ops': '{"filter":"restricted","sort":"today"}',
      'kin.vm.list-platform:ops': 'gpt',
      'kin.vm.detail-mode': '1',
      'kin.vm.pin-attention': '0',
      'kin.vm.show-slot-code': '0',
    }
    for (const [key, value] of Object.entries(desktop)) storage.set(key, value)
    const next = {
      ...MOBILE_VM_DEFAULTS,
      filter: 'focus',
      platform: 'claude',
    } as const
    writeMobileVmPrefs(next)
    expect(readMobileVmPrefs()).toEqual(next)
    for (const [key, value] of Object.entries(desktop))
      expect(storage.get(key)).toBe(value)
    expect(parseTreePrefs(storage.get('kin.vm.tree:ops') ?? null).theme).toBe(
      'tree'
    )
  })

  it('旧偏好随其他字段写入的默认置顶不再生效，主动开启后保留', () => {
    storage.set('kin.vm.mobile:ops', '{"sort":"remain","pin":true}')
    expect(readMobileVmPrefs()).toMatchObject({ sort: 'remain', pin: false })
    writeMobileVmPrefs({ ...readMobileVmPrefs(), pin: true })
    expect(readMobileVmPrefs()).toMatchObject({ sort: 'remain', pin: true })
  })

  it('keeps accounts apart', () => {
    writeMobileVmPrefs({ ...MOBILE_VM_DEFAULTS, sort: 'today' })
    storage.set(LS_USER, 'other')
    expect(readMobileVmPrefs().sort).toBe(MOBILE_VM_DEFAULTS.sort)
  })

  it('falls back field by field on unreadable values', () => {
    expect(parseMobileVmPrefs('nope')).toEqual(MOBILE_VM_DEFAULTS)
    expect(parseMobileVmPrefs('{"filter":"9h","sort":3,"pin":false}')).toEqual({
      ...MOBILE_VM_DEFAULTS,
      pin: false,
    })
  })

  it('opens the list for someone who had saved the removed board view', () => {
    storage.set(
      'kin.vm.mobile:ops',
      '{"view":"board","metric":"cost","filter":"restricted","platform":"gpt","sort":"today","dir":"desc","supplier":"s1","pin":false,"showCode":false}'
    )
    const kept = {
      filter: 'restricted',
      platform: 'gpt',
      sort: 'today',
      dir: 'desc',
      supplier: 's1',
      pin: false,
      showCode: false,
    }
    expect(readMobileVmPrefs()).toEqual(kept)
    writeMobileVmPrefs(readMobileVmPrefs())
    expect(JSON.parse(storage.get('kin.vm.mobile:ops') ?? '')).toEqual(kept)
  })
})

describe('desktop version on a phone', () => {
  const MOBILE = 'width=device-width'
  let storage: Map<string, string>
  let meta: { content: string; dataset: Record<string, string> }
  let html: { dataset: Record<string, string> }
  const open = (phone = true) => {
    meta = { content: MOBILE, dataset: { desktop: 'width=1280' } }
    html = { dataset: {} }
    vi.stubGlobal('window', {
      scrollTo: () => {},
      ...(phone && { orientation: 0 }),
    })
    vi.stubGlobal('document', {
      documentElement: html,
      querySelector: () => meta,
    })
    const script = /<script>([\s\S]*?)<\/script>/.exec(indexHtml)?.[1]
    new Function(script ?? 'throw new Error("no first-paint script")')()
  }
  beforeEach(() => {
    storage = new Map()
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => storage.get(key) ?? null,
      setItem: (key: string, value: string) => storage.set(key, value),
    })
  })
  afterEach(() => vi.unstubAllGlobals())

  it('switches the page width both ways and remembers it before the first paint', () => {
    open()
    expect([html.dataset.phone, meta.content]).toEqual(['mobile', MOBILE])
    switchPhoneView('desktop')
    expect([html.dataset.phone, meta.content]).toEqual([
      'desktop',
      'width=1280',
    ])
    open()
    expect([html.dataset.phone, meta.content]).toEqual([
      'desktop',
      'width=1280',
    ])
    switchPhoneView('mobile')
    expect(meta.content).toBe(MOBILE)
    open()
    expect([html.dataset.phone, meta.content]).toEqual(['mobile', MOBILE])
  })

  it('leaves a computer alone even with the choice stored', () => {
    storage.set('kin.phone-view', 'desktop')
    open(false)
    expect([html.dataset.phone, meta.content]).toEqual([undefined, MOBILE])
  })
})

describe('log appearance on a phone', () => {
  it('leaves out the desktop column widths', () => {
    const render = (onResetWidths?: () => void) =>
      renderToStaticMarkup(
        <LogsAppearanceControls
          appearance={DEFAULT_LOGS_APPEARANCE}
          onAppearanceChange={() => {}}
          hasCustomWidths
          onResetWidths={onResetWidths}
        />
      )
    expect(render()).toContain('字体大小')
    expect(render()).not.toContain('重置列宽')
    expect(render(() => {})).toContain('重置列宽')
  })
})

describe('phone landing page', () => {
  const open = (views: string[], pathname: string) => {
    const me: MeResponse = { user: 'ops', role: 'super', views }
    const queryClient = new QueryClient()
    queryClient.setQueryData(['panel', 'me'], me)
    return guardPanelRoute({
      queryClient,
      location: { pathname, href: pathname },
      preload: false,
    }).then(
      () => 'opened',
      (error: { options?: { to?: string } }) => error.options?.to
    )
  }
  const warn = vi.spyOn(toast, 'error')

  beforeEach(() => {
    warn.mockClear()
    vi.stubGlobal('window', { matchMedia: () => ({ matches: true }) })
    vi.stubGlobal('localStorage', {
      getItem: (key: string) => (key === LS_TOKEN ? 'panel-token' : null),
    })
  })
  afterEach(() => vi.unstubAllGlobals())

  it('sends an account without 总览 to 待办 and keeps /overview for the rest', async () => {
    expect(await open(['vm', 'logs'], '/overview')).toBe('/todo')
    expect(await open(['overview', 'vm'], '/overview')).toBe('opened')
    expect(warn).not.toHaveBeenCalled()
  })

  it('quietly leaves 待办 when the account cannot see 虚拟机', async () => {
    expect(await open(['overview', 'logs'], '/todo')).toBe('/overview')
    expect(warn).not.toHaveBeenCalled()
  })
})

describe('phone-only parts on shared pages', () => {
  const render = () =>
    renderToStaticMarkup(
      <>
        <JumpBar
          items={[
            { id: 'jump-a', label: '前段' },
            { id: 'jump-b', label: '后段' },
          ]}
        />
        <table>
          <tbody>
            <tr>
              <td>值</td>
              <CardMore label='第一行' />
            </tr>
          </tbody>
        </table>
      </>
    )
  afterEach(() => {
    viewport.mobile = false
  })

  it('adds no column and no jump bar on the desktop', () => {
    const html = render()
    expect(html.match(/<td/g)).toHaveLength(1)
    expect(html).not.toContain('<nav')
  })

  it('offers both on a phone, naming the row it opens', () => {
    viewport.mobile = true
    const html = render()
    expect(html.match(/<td/g)).toHaveLength(2)
    expect(html).toContain('aria-expanded="false"')
    expect(html).toContain('第一行')
    expect(html).toContain('后段')
  })
})

describe('mobile todo badge dashboard reuse', () => {
  it('reuses dashboard cache only for admin/super on dashboard-backed routes', () => {
    expect(shouldReuseDashboardForTodoBadge('/overview', 'admin')).toBe(true)
    expect(shouldReuseDashboardForTodoBadge('/proxies/', 'admin')).toBe(true)
    expect(shouldReuseDashboardForTodoBadge('/overview', 'super')).toBe(true)
    expect(shouldReuseDashboardForTodoBadge('/overview', 'user')).toBe(false)
    expect(shouldReuseDashboardForTodoBadge('/vm', 'admin')).toBe(false)
    expect(shouldReuseDashboardForTodoBadge('/todo', 'admin')).toBe(false)
    expect(shouldReuseDashboardForTodoBadge('/logs', 'admin')).toBe(false)
  })

  it('computes todo count from dashboard + gemini caches without querying /api/panel/vms', () => {
    const qc = new QueryClient()
    qc.setQueryData(dashboardQueryOptions().queryKey, {
      vms: [
        {
          id: 'vm-1',
          availability_state: 'unavailable',
          unavailable_reasons: ['auth_dead'],
        } as Vm,
        {
          id: 'vm-2',
          availability_state: 'available',
        } as Vm,
      ],
    })
    qc.setQueryData(geminiInventoryOptions().queryKey, {
      available: true,
      environments: [],
    })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <DashboardTodoBadge isAdmin />
      </QueryClientProvider>
    )
    expect(html).toContain('1')
    expect(html).toContain('台要处理')
    expect(
      qc.getQueryCache().find({ queryKey: ['panel', 'vms'] })
    ).toBeUndefined()
  })

  it('refreshes dashboard and gemini every BACKGROUND_POLL_MS while staying on /overview so new todos appear', async () => {
    expect(shouldReuseDashboardForTodoBadge('/overview', 'admin')).toBe(true)
    const prevIsServer = environmentManager.isServer()
    environmentManager.setIsServer(() => false)
    vi.useFakeTimers()
    const qc = new QueryClient()
    const loadDashboard = vi
      .fn<() => Promise<Dashboard>>()
      .mockResolvedValueOnce({
        vms: [{ id: 'vm-1', availability_state: 'available' } as Vm],
      })
      .mockResolvedValue({
        vms: [
          {
            id: 'vm-1',
            availability_state: 'unavailable',
            unavailable_reasons: ['auth_dead'],
          } as Vm,
        ],
      })
    const loadGemini = vi
      .fn<() => Promise<GeminiInventory>>()
      .mockResolvedValueOnce({
        available: true,
        environments: [],
      })
      .mockResolvedValue({
        available: true,
        environments: [
          {
            id: 'gemini-1',
            name: 'G1',
            proxy_id: null,
            auth_state: 'reauth_required',
            auth_method: 'oauth',
            runtime_ready: false,
            billing_ready: false,
            schedulable: false,
            kernel_version: '0.6.14',
            created_at: null,
            updated_at: null,
            models: [],
            account: null,
          } as GeminiEnvironment,
        ],
      })
    const queries = dashboardTodoQueries(true)
    const dashObs = new QueryObserver(qc, {
      ...queries.dashboard,
      queryFn: loadDashboard,
    })
    const geminiObs = new QueryObserver(qc, {
      ...queries.gemini,
      queryFn: loadGemini,
    })
    const unsubDash = dashObs.subscribe(() => {})
    const unsubGemini = geminiObs.subscribe(() => {})
    try {
      await vi.advanceTimersByTimeAsync(0)
      expect(loadDashboard).toHaveBeenCalledTimes(1)
      expect(loadGemini).toHaveBeenCalledTimes(1)
      const initialHtml = renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <DashboardTodoBadge isAdmin />
        </QueryClientProvider>
      )
      expect(initialHtml).toBe('')

      await vi.advanceTimersByTimeAsync(BACKGROUND_POLL_MS + 1000)
      expect(loadDashboard).toHaveBeenCalledTimes(2)
      expect(loadGemini).toHaveBeenCalledTimes(2)
      expect(
        qc.getQueryCache().find({ queryKey: ['panel', 'vms'] })
      ).toBeUndefined()

      const updatedHtml = renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <DashboardTodoBadge isAdmin />
        </QueryClientProvider>
      )
      expect(updatedHtml).toContain('<em>2')
      expect(updatedHtml).toContain('台要处理')
      expect(dashboardQueryOptions().refetchInterval).toBeUndefined()
    } finally {
      unsubDash()
      unsubGemini()
      qc.clear()
      vi.useRealTimers()
      environmentManager.setIsServer(() => prevIsServer)
    }
  })
})
