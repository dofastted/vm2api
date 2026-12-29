import type { ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import { SCHEDULER_POOLS_KEY } from '@/features/pools/queries'
import { SettingsPage } from './index'
import {
  backupConfigQueryOptions,
  backupsQueryOptions,
  routingQueryOptions,
} from './queries'
import { SettingsContext, type SettingsStore } from './settings-context'
import { ThinkingSignaturePool } from './thinking-signature-pool'

type Click = {
  text: string
  label?: string
  disabled?: boolean
  run: () => void
}
type Dialog = {
  children?: ReactNode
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
  inputs: [] as {
    tag: string
    type?: unknown
    label?: unknown
    onChange?: (event: unknown) => void
  }[],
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
      if (type === 'input' || type === 'textarea') {
        ui.inputs.push({
          tag: type,
          type: props.type,
          label: props['aria-label'],
          onChange: props.onChange as ((event: unknown) => void) | undefined,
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
    return props.open ? props.children : null
  },
}))

vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api,
}))

const plan = (n: number) => ({
  max_concurrency: n,
  max_sessions: n,
  ws_warm_target: 2,
})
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
  ui.inputs.length = 0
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

  it('saves the workspace privacy switch for OpenAI only and shows it back', async () => {
    const name = '清理工作区元数据'
    client.setQueryData(routingQueryOptions().queryKey, {
      ...structuredClone(SERVER),
      codex: { workspace_privacy: { enabled: false } },
    })
    const before = render('openai-telemetry')
    expect(before).toContain(`data-switch="${name}" data-on="false"`)
    expect(before).toContain(
      '仅清理工作区元数据，不隐藏对话正文与工具参数中的路径。'
    )
    ui.switches.get(name)!(true)
    render()
    const saved = await press('保存 OpenAI')
    expect(bodies()).toEqual([
      [
        '/api/panel/routing',
        { codex: { workspace_privacy: { enabled: true } } },
      ],
    ])
    expect(saved).toContain(`data-switch="${name}" data-on="true"`)
    for (const tab of ['anthropic-telemetry', 'google-telemetry']) {
      expect(render(tab)).not.toContain(name)
    }
  })

  it('toggles and saves compatibility.home_path_unify under Anthropic access settings', async () => {
    const name = '统一家目录路径'
    client.setQueryData(routingQueryOptions().queryKey, {
      ...structuredClone(SERVER),
      compatibility: { home_path_unify: true },
    })
    const before = render('anthropic-access')
    expect(before).toContain(`data-switch="${name}" data-on="true"`)
    expect(before).toContain('付费 API 直连与官方转发不受影响')

    ui.switches.get(name)!(false)
    render()
    const disabled = await press('保存 Anthropic')
    expect(bodies()).toEqual([
      ['/api/panel/routing', { compatibility: { home_path_unify: false } }],
    ])
    expect(disabled).toContain(`data-switch="${name}" data-on="false"`)

    ui.switches.get(name)!(true)
    render()
    const reenabled = await press('保存 Anthropic')
    expect(bodies()).toEqual([
      ['/api/panel/routing', { compatibility: { home_path_unify: false } }],
      ['/api/panel/routing', { compatibility: { home_path_unify: true } }],
    ])
    expect(reenabled).toContain(`data-switch="${name}" data-on="true"`)

    for (const tab of ['openai-access', 'google-access']) {
      expect(render(tab)).not.toContain(name)
    }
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
    expect(render()).toContain('每账号 WS 预热数')
    expect(render()).not.toContain('WebSocket 预热目标')
    button('高并发').run()
    expect(render()).toContain('OpenAI · 改了 2 项')
    reply({
      capacity_defaults: { openai_plus: plan(6) },
      capacity_stats: {
        updated: 3,
        skipped: 1,
        failed: 0,
        ws_warm_status: 'applied',
      },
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
      desc: '跟随默认值的账号已改用新上限，同步更新账号记录和已注册账号的内核上限。单独改过的账号保留自己的上限。',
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

  function seedForeignSessionSettings() {
    const doc = structuredClone(SERVER)
    Object.assign(doc.vendors.anthropic.session, {
      reject_foreign_session: 'off',
      foreign_session_retention_days: 7,
    })
    client.setQueryData(routingQueryOptions().queryKey, doc)
  }

  async function expandForeignSessions() {
    const collapsed = render('anthropic-session')
    expect(collapsed).not.toContain('/settings/anthropic-foreign-session')
    expect(collapsed).not.toContain('分组池策略')
    button('外来会话3 项').run()
    await vi.waitFor(() => expect(render()).toContain('判定说明'), {
      timeout: 3000,
    })
    return render()
  }

  it('edits foreign sessions inside the existing Anthropic session group', async () => {
    seedForeignSessionSettings()
    client.setQueryData(SCHEDULER_POOLS_KEY, [
      {
        id: 'a',
        name: 'Claude pool',
        provider_scope: 'anthropic',
        enabled: true,
      },
      {
        id: 'b',
        name: 'Mixed pool',
        provider_scope: 'mixed',
        enabled: true,
        reject_foreign_session: 'observe',
      },
      { id: 'c', name: 'API pool', provider_scope: 'api', enabled: true },
    ])
    const html = await expandForeignSessions()
    expect(html).toContain('<h2>Anthropic 会话</h2>')
    expect(html).toContain('Claude Code')
    expect(html).toContain('继承全局 · 关闭')
    expect(html).toContain('本池指定 · 观察')
    expect(html).not.toContain('API pool')
    button('拒绝').run()
    button('30 天').run()
    const draft = render()
    expect(draft).toContain('查询失败时返回 503')
    expect(draft).toContain('继承全局 · 关闭')
    const saved = await press('保存 Anthropic')
    expect(saved).toContain('继承全局 · 拒绝')
    expect(bodies()).toEqual([
      [
        '/api/panel/routing',
        {
          vendors: {
            anthropic: {
              session: {
                reject_foreign_session: 'enforce',
                foreign_session_retention_days: 30,
              },
            },
          },
        },
      ],
    ])
    expect(render('openai-session')).not.toContain('外来会话')
  })

  it.each([
    ['继承全局', null],
    ['关闭', 'off'],
    ['观察', 'observe'],
    ['拒绝', 'enforce'],
  ] as const)(
    'applies pool option %s only after confirmation without saving the global draft',
    async (label, mode) => {
      seedForeignSessionSettings()
      client.setQueryData(SCHEDULER_POOLS_KEY, [
        {
          id: 'mixed',
          name: 'Mixed',
          provider_scope: 'mixed',
          enabled: true,
          reject_foreign_session: mode === null ? 'enforce' : null,
        },
      ])
      await expandForeignSessions()
      button('观察').run()
      button('配置 Mixed 的外来会话策略').run()
      render()
      // 全局策略和弹窗共用选项文字，只点击弹窗里的按钮。
      const poolOptions = (ui.clicks as Click[]).slice(
        (ui.clicks as Click[]).findIndex((item) => item.text === '继承全局')
      )
      poolOptions.find((option) => option.text === label)!.run()
      render()
      expect(api).not.toHaveBeenCalled()
      api.mockResolvedValueOnce({
        pool: { id: 'mixed', reject_foreign_session: mode },
      })
      dialog()!.handleConfirm()
      await vi.waitFor(() =>
        expect(api).toHaveBeenCalledWith('/api/panel/pools/mixed', {
          method: 'PATCH',
          body: JSON.stringify({ reject_foreign_session: mode }),
        })
      )
      expect(bodies()).toEqual([])
    }
  )

  it('renders and saves both Anthropic thinking signature controls and repair dependency', async () => {
    const server = structuredClone(SERVER) as Record<string, unknown>
    ;(
      server.vendors as { anthropic: { scheduler: Record<string, unknown> } }
    ).anthropic.scheduler.signature_repair = false
    client.setQueryData(routingQueryOptions().queryKey, server)

    const initial = render('anthropic-session')
    expect(initial).toContain('入站请求思考签名')
    expect(initial).toContain('切换槽位思考签名')
    expect(initial).toContain('正常请求剥离历史思考签名。')
    expect(initial).toContain(
      '切换槽位或换号时剥离历史思考签名，避免跨账号报错。'
    )
    const lockHint =
      '先将「入站请求思考签名」或「切换槽位思考签名」设为不剥离，或打开「随机替换思考签名」。'
    // 缺省两项均为剥离且随机替换关闭，签名报错自动修复初始为锁定。
    expect(initial).toContain(lockHint)

    // 开启「随机替换思考签名」后，即使两项均为剥离，签名报错自动修复也会解锁。
    ui.switches.get('随机替换思考签名')?.(true)
    const poolUnlocked = render()
    expect(poolUnlocked).not.toContain(lockHint)
    ui.switches.get('随机替换思考签名')?.(false)
    const relocked = render()
    expect(relocked).toContain(lockHint)

    // 把入站请求与切换槽位都改为「不剥离」，签名报错自动修复解锁。
    const keepButtons = (ui.clicks as Click[]).filter(
      (item) => item.text === '不剥离'
    )
    expect(keepButtons).toHaveLength(2)
    keepButtons[0].run()
    render()
    const keepButtonsAfter = (ui.clicks as Click[]).filter(
      (item) => item.text === '不剥离'
    )
    keepButtonsAfter[1].run()
    const bothKept = render()
    expect(bothKept).not.toContain(lockHint)
    expect(bothKept).toContain('Anthropic · 改了 2 项')

    const saved = await press('保存 Anthropic')
    expect(bodies()).toEqual([
      [
        '/api/panel/routing',
        {
          compatibility: {
            preserve_thinking_signatures: true,
            preserve_thinking_signatures_on_switch: true,
          },
        },
      ],
    ])
    expect(saved).toContain('Anthropic 已生效')
  })

  it('renders and saves Anthropic thinking signature pool toggle and library summary', async () => {
    const server = structuredClone(SERVER) as Record<string, unknown>
    server.anthropic = {
      ...(server.anthropic as Record<string, unknown>),
      thinking_signature_pool: {
        enabled: false,
        signatures: ['EpMCCos_POOL_1', 'EvUCCos_POOL_2'],
        account_ids: ['cf-pro-1'],
      },
    }
    client.setQueryData(routingQueryOptions().queryKey, server)

    const initial = render('anthropic-session')
    expect(initial).toContain('随机替换思考签名')
    expect(initial).toContain('思考指纹库')
    expect(initial).toContain('2 条')
    expect(initial).toContain('生效账号')
    expect(initial).toContain('1 个')

    ui.switches.get('随机替换思考签名')?.(true)
    const dirty = render()
    expect(dirty).toContain('Anthropic · 改了 1 项')

    const saved = await press('保存 Anthropic')
    expect(bodies()).toEqual([
      [
        '/api/panel/routing',
        {
          anthropic: {
            thinking_signature_pool: {
              enabled: true,
            },
          },
        },
      ],
    ])
    expect(saved).toContain('Anthropic 已生效')
  })

  it('renders ThinkingSignaturePool controls and exercises text-block, JSON import, export, delete, and clear', async () => {
    let currentSignatures: string[] = []
    const changes: [string, unknown][] = []
    const renderPool = (enabled: boolean) => {
      ui.cursor = 0
      ui.clicks.length = 0
      ui.inputs.length = 0
      const fakeStore = {
        value: (path: string) =>
          path === 'anthropic.thinking_signature_pool.enabled'
            ? enabled
            : currentSignatures,
        change: (path: string, value: unknown) => {
          changes.push([path, value])
          if (Array.isArray(value)) currentSignatures = value as string[]
        },
      } as unknown as SettingsStore
      return renderToStaticMarkup(
        <SettingsContext.Provider value={fakeStore}>
          <ThinkingSignaturePool
            path='anthropic.thinking_signature_pool.signatures'
            disabled={false}
          />
        </SettingsContext.Provider>
      )
    }

    const emptyWarn = renderPool(true)
    expect(emptyWarn).toContain('导入 JSON 文件')
    expect(emptyWarn).toContain('识别并添加')
    expect(emptyWarn).toContain('指纹库为空时不会执行替换')

    // 1. Add a single thinking fingerprint block via textarea + click `识别并添加`.
    const textarea = ui.inputs.find((item) => item.tag === 'textarea')
    expect(textarea?.onChange).toBeDefined()
    textarea!.onChange!({
      target: {
        value: JSON.stringify({
          type: 'thinking',
          thinking: 'plan',
          signature: 'EpMCCos_TEXT_1',
        }),
      },
    })
    renderPool(true)
    const addBtn = (ui.clicks as Click[]).find((item) =>
      item.text.includes('识别并添加')
    )
    expect(addBtn?.disabled).toBe(false)
    addBtn!.run()
    const afterTextAdd = renderPool(true)
    expect(currentSignatures).toEqual(['EpMCCos_TEXT_1'])
    expect(afterTextAdd).toContain('已识别并添加 1 条指纹')
    expect(afterTextAdd).not.toContain('指纹库为空时不会执行替换')

    // 2. Import valid JSON file via `<input type="file">`.
    const fileInput = ui.inputs.find(
      (item) => item.tag === 'input' && item.type === 'file'
    )
    expect(fileInput?.onChange).toBeDefined()
    const validFile = {
      size: 128,
      text: vi.fn().mockResolvedValue(
        JSON.stringify({
          signatures: ['EpMCCos_TEXT_1', 'EvUCCos_FILE_2', 'EswECos_FILE_3'],
        })
      ),
    }
    const fileEvent = { target: { files: [validFile], value: 'sigs.json' } }
    fileInput!.onChange!(fileEvent)
    await Promise.resolve()
    await Promise.resolve()
    expect(fileEvent.target.value).toBe('')
    expect(currentSignatures).toEqual([
      'EpMCCos_TEXT_1',
      'EvUCCos_FILE_2',
      'EswECos_FILE_3',
    ])
    const afterFileImport = renderPool(true)
    expect(afterFileImport).toContain('已从 JSON 导入 2 条指纹')
    expect(afterFileImport).toContain('跳过 1 条重复')
    expect(afterFileImport).toContain('当前 3 / 2048 条')

    // 3. Reject invalid JSON file and oversized (>64 MiB) file without mutating pool.
    const badFile = {
      size: 16,
      text: vi.fn().mockResolvedValue('{bad json'),
    }
    const prevChangeCount = changes.length
    const fileInput2 = ui.inputs.find(
      (item) => item.tag === 'input' && item.type === 'file'
    )
    fileInput2!.onChange!({ target: { files: [badFile], value: 'bad.json' } })
    await Promise.resolve()
    await Promise.resolve()
    expect(changes.length).toBe(prevChangeCount)
    expect(renderPool(true)).toContain('JSON 格式无效')

    const hugeFile = {
      size: 65 * 1024 * 1024,
      text: vi.fn(),
    }
    const fileInput3 = ui.inputs.find(
      (item) => item.tag === 'input' && item.type === 'file'
    )
    fileInput3!.onChange!({ target: { files: [hugeFile], value: 'huge.json' } })
    await Promise.resolve()
    expect(hugeFile.text).not.toHaveBeenCalled()
    expect(renderPool(true)).toContain('64 MiB')

    // 4. Delete single item, export JSON (with deferred revokeObjectURL), then clear all.
    const delFirst = (ui.clicks as Click[]).find(
      (item) => item.label === '删除第 1 条指纹'
    )
    expect(delFirst).toBeDefined()
    delFirst!.run()
    expect(currentSignatures).toEqual(['EvUCCos_FILE_2', 'EswECos_FILE_3'])

    renderPool(true)
    const createUrl = vi.fn().mockReturnValue('blob:mock-sigs')
    const revokeUrl = vi.fn()
    const origCreate = URL.createObjectURL
    const origRevoke = URL.revokeObjectURL
    const origDoc = globalThis.document
    const anchorClick = vi.fn()
    const fakeAnchor = { href: '', download: '', click: anchorClick }
    URL.createObjectURL = createUrl
    URL.revokeObjectURL = revokeUrl
    ;(globalThis as unknown as { document: unknown }).document = {
      createElement: () => fakeAnchor,
    }
    vi.useFakeTimers()
    try {
      const exportBtn = (ui.clicks as Click[]).find((item) =>
        item.text.includes('导出 JSON')
      )
      exportBtn!.run()
      expect(createUrl).toHaveBeenCalledTimes(1)
      expect(fakeAnchor.download).toBe('anthropic-thinking-signatures.json')
      expect(anchorClick).toHaveBeenCalledTimes(1)
      expect(revokeUrl).not.toHaveBeenCalled()
      vi.advanceTimersByTime(1000)
      expect(revokeUrl).toHaveBeenCalledWith('blob:mock-sigs')
    } finally {
      vi.useRealTimers()
      URL.createObjectURL = origCreate
      URL.revokeObjectURL = origRevoke
      ;(globalThis as unknown as { document: unknown }).document = origDoc
    }

    const clearBtn = (ui.clicks as Click[]).find(
      (item) => item.text.trim() === '清空'
    )
    clearBtn!.run()
    expect(currentSignatures).toEqual([])
    expect(renderPool(true)).toContain('已清空思考指纹库')

    // 5. Large pool (>100 items) paginates initial DOM rows and expands via `显示更多`.
    currentSignatures = Array.from({ length: 135 }, (_, i) => `EpMCCos_P_${i}`)
    ui.values.length = 0
    const paged = renderPool(true)
    expect(paged).toContain('当前 135 / 2048 条')
    expect(paged).toContain('显示更多（还有 35 条）')
    expect(paged).not.toContain('EpMCCos_P_120')
    const moreBtn = (ui.clicks as Click[]).find((item) =>
      item.text.includes('显示更多')
    )
    expect(moreBtn).toBeDefined()
    moreBtn!.run()
    const expanded = renderPool(true)
    expect(expanded).toContain('EpMCCos_P_120')
    expect(expanded).not.toContain('显示更多')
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
