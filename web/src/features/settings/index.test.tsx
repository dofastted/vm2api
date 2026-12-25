import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { SettingsPage } from './index'
import {
  backupConfigQueryOptions,
  backupsQueryOptions,
  routingQueryOptions,
} from './queries'

type Click = {
  text: string
  label?: string
  disabled?: boolean
  run: () => void
}
type Dialog = {
  open: boolean
  title: ReactNode
  desc: ReactNode
  confirmText?: ReactNode
  handleConfirm: () => void
}

/** 没有浏览器环境：自己保存 useState 的值，重新渲染就是重新画一遍。 */
const ui = vi.hoisted(() => ({
  tab: '',
  values: [] as unknown[],
  cursor: 0,
  clicks: [] as unknown[],
  switches: new Map<string, (on: boolean) => void>(),
  dialogs: [] as unknown[],
  leave: null as null | ((to: string) => boolean),
}))
const api = vi.hoisted(() => vi.fn())

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      const index = ui.cursor++
      if (index >= ui.values.length) {
        ui.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        ui.values[index],
        (next: unknown) => {
          ui.values[index] =
            typeof next === 'function'
              ? (next as (old: unknown) => unknown)(ui.values[index])
              : next
        },
      ]
    },
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  const textOf = (node: unknown): string =>
    Array.isArray(node)
      ? node.map(textOf).join('')
      : typeof node === 'string' || typeof node === 'number'
        ? String(node)
        : node && typeof node === 'object' && 'props' in node
          ? textOf((node.props as { children?: unknown }).children)
          : ''
  return {
    ...actual,
    jsxDEV: (
      type: unknown,
      props: Record<string, unknown>,
      ...rest: never[]
    ) => {
      if (type === 'button') {
        ui.clicks.push({
          text: textOf(props.children),
          label: props['aria-label'],
          disabled: props.disabled,
          run: props.onClick,
        })
      }
      return (actual.jsxDEV as (...args: unknown[]) => unknown)(
        type,
        props,
        ...rest
      )
    },
  }
})

vi.mock('@tanstack/react-router', () => ({
  useParams: () => ({ tab: ui.tab }),
  useBlocker: ({
    shouldBlockFn,
  }: {
    shouldBlockFn: (to: { next: { pathname: string } }) => boolean
  }) => {
    ui.leave = (pathname) => shouldBlockFn({ next: { pathname } })
    return { status: 'idle' }
  },
  Link: ({
    children,
    to,
    params,
    ...rest
  }: {
    children: ReactNode
    to: string
    params?: { tab: string }
  }) => (
    <a {...rest} href={to.replace('$tab', params?.tab ?? '')}>
      {children}
    </a>
  ),
}))

vi.mock('@/components/ui/switch', () => ({
  Switch: (props: {
    'aria-label': string
    checked: boolean
    onCheckedChange: (on: boolean) => void
  }) => {
    ui.switches.set(props['aria-label'], props.onCheckedChange)
    return <i data-switch={props['aria-label']} data-on={props.checked} />
  },
}))

vi.mock('@/components/page-header', () => ({
  PageHeader: ({ children }: { children: ReactNode }) => (
    <main>{children}</main>
  ),
}))

vi.mock('@/components/confirm-dialog', () => ({
  ConfirmDialog: (props: Dialog) => {
    ui.dialogs.push(props)
    return null
  },
}))

vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api,
}))

const plan = (n: number) => ({ max_concurrency: n, max_sessions: n })
const vendor = () => ({
  scheduler: { strategy: 'balanced', queue_max: 50, queue_timeout_ms: 30000 },
  session: { enabled: true, session_ttl_seconds: 86400 },
  redaction: { enabled: false, secrets: true, personal: true, kinds: {} },
})
const SERVER = {
  routing_version: 4,
  applied: true,
  vendors: { anthropic: vendor(), openai: vendor(), google: vendor() },
  gemini: { waf_sanitizer: { enabled: true } },
  capacity_defaults: { openai_plus: plan(3) },
  capacity_presets: {
    openai: {
      standard: { openai_plus: plan(3) },
      high_concurrency: { openai_plus: plan(6) },
    },
  },
}

let client: QueryClient
/** SettingsPage 和保存流程自己的状态数；换页时其余的随页面重新开始。 */
const PAGE_STATES = 6

function render(tab = ui.tab): string {
  if (tab !== ui.tab) ui.values.length = Math.min(ui.values.length, PAGE_STATES)
  ui.tab = tab
  ui.cursor = 0
  ui.clicks.length = 0
  ui.switches.clear()
  ui.dialogs.length = 0
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <SettingsPage />
    </QueryClientProvider>
  )
}
const button = (name: string) => {
  const hit = (ui.clicks as Click[]).find(
    (item) => item.label === name || item.text === name
  )
  if (!hit) throw new Error(`没有「${name}」按钮`)
  return hit
}
const dialog = () => (ui.dialogs as Dialog[]).find((item) => item.open)
async function press(name: string) {
  button(name).run()
  await vi.waitFor(() => expect(ui.values[3]).toBeNull())
  return render()
}
const bodies = () =>
  api.mock.calls
    .filter(([, init]) => init?.method === 'PUT')
    .map(([url, init]) => [url, JSON.parse(init.body)])

/** 按请求改好整份配置再回，和真实接口一样。 */
function reply(extra: Record<string, unknown> = {}) {
  api.mockImplementation(async (_url: string, init?: { body?: string }) => {
    const doc = structuredClone(
      client.getQueryData(routingQueryOptions().queryKey)
    )
    const merge = (
      to: Record<string, unknown>,
      from: Record<string, unknown>
    ) => {
      for (const [key, value] of Object.entries(from)) {
        const old = to[key]
        if (
          value &&
          old &&
          typeof value === 'object' &&
          !Array.isArray(value)
        ) {
          merge(
            old as Record<string, unknown>,
            value as Record<string, unknown>
          )
        } else to[key] = value
      }
    }
    if (init?.body) merge(doc as Record<string, unknown>, JSON.parse(init.body))
    return { ...doc, routing_version: 5, ...extra }
  })
}

beforeEach(() => {
  client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(routingQueryOptions().queryKey, structuredClone(SERVER))
  ui.tab = ''
  ui.values.length = 0
  api.mockReset()
  reply()
})

describe('SettingsPage', () => {
  it('edits, saves and confirms one vendor without touching the others', async () => {
    expect(render('openai-scheduler')).toContain('<h2>OpenAI 调度</h2>')
    button('填充').run()
    const edited = render()
    expect(edited).toContain('OpenAI · 改了 1 项')
    expect(edited.match(/有未保存的改动/g)).toHaveLength(1)

    const saved = await press('保存 OpenAI')
    expect(bodies()).toEqual([
      [
        '/api/panel/routing',
        { vendors: { openai: { scheduler: { strategy: 'fill' } } } },
      ],
    ])
    expect(saved).toContain('OpenAI 已生效')
    expect(saved).toContain('其他厂牌没有变化。')
    expect(saved).toContain('配置版本 5')
    expect(saved).not.toContain('有未保存的改动')
  })

  it('keeps unsaved edits when switching vendors and only guards leaving settings', () => {
    render('openai-scheduler')
    expect(ui.leave?.('/overview')).toBe(false)
    button('填充').run()
    const google = render('google-scheduler')
    expect(google).toContain('另有未保存')
    expect(google).toMatch(
      /href="\/settings\/openai-scheduler"[^>]*>OpenAI.*?1.*?项/
    )
    expect(ui.leave?.('/settings/google-session')).toBe(false)
    expect(ui.leave?.('/overview')).toBe(true)
    expect(render('openai-scheduler')).toContain('OpenAI · 改了 1 项')
  })

  it('does not claim success when the gateway has not picked the change up', async () => {
    reply({ applied: false })
    render('openai-scheduler')
    button('填充').run()
    render()
    const html = await press('保存 OpenAI')
    expect(html).toContain('OpenAI 已保存，但没有生效')
    expect(html).toContain('重新检查')
    expect(html).not.toContain('已生效')
  })

  it('still says so after a reload, but not for a vendor whose own sync failed', async () => {
    const key = routingQueryOptions().queryKey
    client.setQueryData(key, { ...structuredClone(SERVER), applied: false })
    const reloaded = render('openai-scheduler')
    expect(reloaded).toContain('最近保存的设置还没有生效')
    expect(reloaded).toContain('重新检查')

    // Google 宿主没同步是 Google 自己的事，不能写进三家共用的读取结果。
    client.setQueryData(key, structuredClone(SERVER))
    reply({ applied: false, gemini_sync: { ok: false } })
    render('google-scheduler')
    button('填充').run()
    render()
    await press('保存 Google')
    expect(render('openai-scheduler')).not.toContain('还没有生效')
  })

  it('says Google only partly took effect and offers to sync again', async () => {
    reply({
      applied: false,
      gemini_sync: { ok: false, shards_updated: 1, shards_total: 2 },
    })
    render('google-scheduler')
    button('填充').run()
    render()
    const html = await press('保存 Google')
    expect(html).toContain('Google 已保存，但没有完全生效')
    expect(html).toContain('2 个进程中有 1 个已更新。')
    reply({ applied: true, gemini_sync: { ok: true } })
    expect(await press('重新同步')).toContain('Google 已生效')
    // 重新同步交的是同样的内容。
    expect(bodies()[1]).toEqual(bodies()[0])
  })

  it('keeps the edits and shows the reason when saving fails', async () => {
    api.mockRejectedValue(new ApiError('queue_timeout_ms 超出范围', 400))
    render('openai-scheduler')
    button('填充').run()
    render()
    const html = await press('保存 OpenAI')
    expect(html).toContain('OpenAI 没有保存')
    expect(html).toContain('queue_timeout_ms 超出范围。改动还在。')
    expect(button('重试').disabled).toBeFalsy()
  })

  it('asks before turning the Google sanitizer off', () => {
    render('google-redaction')
    ui.switches.get('清理容易被拦截的内容')?.(false)
    expect(render()).not.toContain('改了 1 项')
    expect(dialog()).toMatchObject({ title: '关闭 Google 清洗？' })
    dialog()?.handleConfirm()
    expect(render()).toContain('Google · 改了 1 项')
  })

  it('fills in a capacity preset, saves it alone and then offers to apply it', async () => {
    expect(render('openai-scheduler')).toMatch(
      /aria-checked="true"[^>]*>标准<\/button>/
    )
    button('高并发').run()
    expect(render()).toContain('OpenAI · 改了 2 项')
    reply({
      capacity_defaults: { openai_plus: plan(6) },
      capacity_stats: { updated: 3, skipped: 1, failed: 0 },
    })
    await press('保存 OpenAI')
    expect(bodies()).toEqual([
      [
        '/api/panel/routing',
        {
          capacity_action: 'save',
          capacity_vendor: 'openai',
          capacity_defaults: { openai_plus: plan(6) },
          expected_defaults: { openai_plus: plan(3) },
        },
      ],
    ])
    expect(dialog()).toMatchObject({
      title: '同步到现有 3 个 OpenAI 账号？',
      desc: '跟随默认值的账号已改用新上限，同步只更新账号记录。单独改过的账号保留自己的上限。',
      cancelBtnText: '先不同步',
      confirmText: '立即同步',
    })
  })

  it('reloads the accounts after their limits or scheduling change', async () => {
    const accounts = [
      ['panel', 'vms'],
      ['panel', 'vm', 'vm-01'],
      ['panel', 'gemini-environments'],
      ['panel', 'gemini-stats', 'gem-1'],
    ]
    const stale = () =>
      accounts.map((key) => client.getQueryState(key)?.isInvalidated)
    const load = () => accounts.forEach((key) => client.setQueryData(key, {}))

    load()
    render('openai-scheduler')
    button('填充').run()
    render()
    await press('保存 OpenAI')
    expect(stale()).toEqual([true, true, true, true])

    load()
    expect(stale()).toEqual([false, false, false, false])
    button('高并发').run()
    render()
    await press('保存 OpenAI')
    expect(stale()).toEqual([true, true, true, true])
  })

  it('says a field was not returned instead of showing a default', () => {
    const html = render('openai-access')
    expect(html).toContain('没有读到')
    expect(html).not.toContain('data-switch="开放 OpenAI 模型"')
    // 其他厂牌没有的能力不出现。
    expect(render('google-probe')).not.toContain('没有可用账号时直接报错')
  })

  it('renders and saves both Anthropic thinking signature controls and repair dependency', async () => {
    const server = structuredClone(SERVER) as Record<string, unknown>
    ;(
      server.vendors as { anthropic: { scheduler: Record<string, unknown> } }
    ).anthropic.scheduler.signature_repair = false
    client.setQueryData(routingQueryOptions().queryKey, server)

    const initial = render('anthropic-session')
    expect(initial).toContain('入站请求思考签名')
    expect(initial).toContain('切换槽位思考签名')
    expect(initial).toContain('正常请求保留历史思考签名。')
    expect(initial).toContain(
      '切换槽位或换号时剥离历史思考签名，避免跨账号报错。'
    )
    expect(initial).not.toContain(
      '先将「入站请求思考签名」或「切换槽位思考签名」设为不剥离。'
    )

    // 把入站请求改为「剥离」后，两项均为剥离，签名报错自动修复被锁定。
    const stripButtons = (ui.clicks as Click[]).filter(
      (item) => item.text === '剥离'
    )
    expect(stripButtons).toHaveLength(2)
    stripButtons[0].run()
    const bothStripped = render()
    expect(bothStripped).toContain(
      '先将「入站请求思考签名」或「切换槽位思考签名」设为不剥离。'
    )

    // 再把切换槽位改为「不剥离」，签名报错自动修复重新解锁。
    const keepButtons = (ui.clicks as Click[]).filter(
      (item) => item.text === '不剥离'
    )
    expect(keepButtons).toHaveLength(2)
    keepButtons[1].run()
    const switchKept = render()
    expect(switchKept).not.toContain(
      '先将「入站请求思考签名」或「切换槽位思考签名」设为不剥离。'
    )
    expect(switchKept).toContain('Anthropic · 改了 2 项')

    const saved = await press('保存 Anthropic')
    expect(bodies()).toEqual([
      [
        '/api/panel/routing',
        {
          compatibility: {
            preserve_thinking_signatures: false,
            preserve_thinking_signatures_on_switch: true,
          },
        },
      ],
    ])
    expect(saved).toContain('Anthropic 已生效')
  })

  it('saves settings with their own endpoint there', async () => {
    client.setQueryData(backupConfigQueryOptions().queryKey, {
      config: { enabled: false, interval_hours: 24, retention: 7 },
    })
    client.setQueryData(backupsQueryOptions().queryKey, { items: [] })
    render('backup')
    ui.switches.get('自动备份')?.(true)
    render()
    const html = await press('保存 系统')
    expect(bodies()).toEqual([['/api/panel/backups/config', { enabled: true }]])
    expect(html).toContain('系统 已保存')
    expect(html).not.toContain('已生效')
  })
})
