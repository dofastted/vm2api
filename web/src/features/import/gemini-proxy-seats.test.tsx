import type {
  ButtonHTMLAttributes,
  ElementType,
  ReactNode,
  TextareaHTMLAttributes,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { expect, test, vi } from 'vitest'
import { api } from '@/lib/api'
import {
  PROXY_RANDOM,
  geminiProxySelection,
  vmProxySelection,
  vmProxyOptions,
  randomProxyIds,
  resolveAccountProxy,
} from '@/features/proxies/account-proxy'
import {
  summarizeProxyBatchImpact,
  quickSelectProxyIds,
} from '@/features/proxies/proxy-batch-model'
import {
  matchingProxies,
  orderedProxies,
} from '@/features/proxies/proxy-choices'
import { ProxySelect } from '@/features/proxies/proxy-select'
import { GeminiEnvironments } from './gemini-environments'
import {
  ensureGeminiOAuthImport,
  geminiBatchProxyIds,
  geminiProxyReason,
  geminiSeats,
  geminiSeatsOf,
  type GeminiProxy,
} from './gemini-operations'
import { GeminiProxyPanel } from './gemini-proxy-panel'
import { ImportProxyStep } from './import-proxy-step'

vi.mock('@/components/ui/popover', async (load) => ({
  ...(await load<typeof import('@/components/ui/popover')>()),
  PopoverContent: ({ children }: { children: ReactNode }) => <>{children}</>,
}))

function option(html: string, name: string, disabled: boolean) {
  const row = html
    .split('role="option"')
    .slice(1)
    .find((part) => part.includes(`>${name}</span>`))
  expect(row, name).toBeDefined()
  expect(row?.split('>')[0]).toContain(`aria-disabled="${disabled}"`)
  return row!
}

const importStepMock = vi.hoisted(() => ({
  capture: false,
  textareaProps: undefined as
    TextareaHTMLAttributes<HTMLTextAreaElement> | undefined,
  buttons: [] as Array<ButtonHTMLAttributes<HTMLButtonElement>>,
  refValue: '',
})) as {
  capture: boolean
  textareaProps: TextareaHTMLAttributes<HTMLTextAreaElement> | undefined
  buttons: Array<ButtonHTMLAttributes<HTMLButtonElement>>
  refValue: string
}

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useRef: (initial: unknown) => {
      if (!importStepMock.capture) return actual.useRef(initial)
      return { current: { value: importStepMock.refValue } }
    },
  }
})

function captureImportStep<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (importStepMock.capture) {
      if (type === 'textarea') {
        importStepMock.textareaProps =
          props as TextareaHTMLAttributes<HTMLTextAreaElement>
      } else if (type === 'button') {
        importStepMock.buttons.push(
          props as ButtonHTMLAttributes<HTMLButtonElement>
        )
      }
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: captureImportStep(actual.jsx),
    jsxs: captureImportStep(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureImportStep(actual.jsxDEV),
  }
})

vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: vi.fn(),
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children: ReactNode }) => <a>{children}</a>,
}))

function row(id: string) {
  return {
    id,
    label: id,
    enabled: true,
    status: 'ok',
    kind: 'socks5',
    address_family: 4 as const,
  } satisfies GeminiProxy
}

const env = (id: string, proxy_id: string) => ({ id, name: id, proxy_id })

function geminiProxyHasSeat(
  id: string,
  seats: ReturnType<typeof geminiSeats>,
  envId?: string
) {
  return !geminiProxyReason(row(id), { seats, envId })
}

const allowed = { selectable: true, reason: null }
const denied = (reason: string) => ({ selectable: false, reason })
const reported = {
  ...row('shared'),
  seats: { claude_codex: { used: 4, limit: 5 }, gemini: { used: 1, limit: 3 } },
  eligibility: {
    claude: allowed,
    codex: denied('代理探测失败'),
    gemini: allowed,
  },
}

test.each([null, { id: 'env', proxyId: 'previous' }])(
  'stops Gemini before updating a draft on a binding mismatch (%j)',
  async (draft) => {
    const onDraft = vi.fn()
    vi.mocked(api).mockResolvedValueOnce({ id: 'env', proxy_id: 'changed' })
    await expect(
      ensureGeminiOAuthImport({
        client: client([reported], []),
        proxy: reported,
        draft,
        onDraft,
      })
    ).rejects.toThrow('代理不一致')
    expect(onDraft).not.toHaveBeenCalled()
  }
)

test('ranks selectable Claude proxies by reachability before remaining seats', () => {
  const choices = vmProxySelection(
    [
      {
        ...reported,
        id: 'failed',
        status: 'fail',
        seats: { ...reported.seats, claude_codex: { used: 0, limit: 5 } },
      },
      { ...reported, id: 'untested', status: 'unknown' },
      { ...reported, id: 'ok' },
      {
        ...reported,
        id: 'more',
        seats: { ...reported.seats, claude_codex: { used: 1, limit: 5 } },
      },
    ],
    5
  ).choices
  expect(orderedProxies(choices).map((p) => p.id)).toEqual([
    'more',
    'ok',
    'untested',
    'failed',
  ])
  expect(orderedProxies(choices, 'failed')[0].id).toBe('failed')
})

test('panel seats override hidden VM ids and eligibility follows the selected platform', () => {
  const proxy = { ...reported, bound_vm_ids: [], status: 'fail' }
  const claude = vmProxySelection([proxy], 9, { platform: 'claude' })
  expect(claude.choices[0]).toMatchObject({ remaining: 1, reason: undefined })
  expect(resolveAccountProxy('shared', claude.options)).toBe('shared')
  expect(randomProxyIds(claude.options, 1)).toEqual([null])
  const codex = vmProxySelection([proxy], 9, { platform: 'codex' })
  expect(codex.choices[0].reason).toBe('代理探测失败')
  expect(codex.options).toEqual([])
  const legacy = vmProxySelection([row('old')], 2, { platform: 'codex' })
  expect(legacy.choices[0].remaining).toBe(2)
  expect(resolveAccountProxy(PROXY_RANDOM, legacy.options)).toBe('old')
  const off = {
    ...proxy,
    enabled: false,
    last_error: 'timeout',
    eligibility: { ...proxy.eligibility, claude: denied('代理已停用') },
  }
  expect(orderedProxies(vmProxySelection([off], 5).choices)[0]).toMatchObject({
    status: '已停用',
    reason: '代理已停用',
  })
})

test('panel seats preserve current, local and reserved choices without enabling random direct', () => {
  const full = {
    ...reported,
    seats: { ...reported.seats, claude_codex: { used: 5, limit: 5 } },
    eligibility: { ...reported.eligibility, claude: denied('代理名额已满') },
    bound_vm_ids: ['mine'],
  }
  const local = {
    ...reported,
    id: 'px-local',
    kind: 'local',
    eligibility: full.eligibility,
  }
  const privateRow = { ...reported, id: 'other', owner_user_id: 'another' }
  const reserved = { ...reported, id: 'reserved' }
  const { options, choices, actions } = vmProxySelection(
    [full, local, privateRow, reserved],
    2,
    {
      platform: 'claude',
      vmId: 'mine',
      nodeId: null,
      dedicated: new Set(['reserved']),
    }
  )
  expect(choices[0]).toMatchObject({ remaining: 0, reason: undefined })
  expect(choices.map((r) => r.id)).toEqual(['shared', 'reserved'])
  expect(actions[1].label).toContain('余 1')
  expect(resolveAccountProxy('px-local', options)).toBe('px-local')
  expect(randomProxyIds(options, 1)).toEqual([null])
  expect(
    vmProxySelection([full], 2, { excludeId: 'shared' }).choices[0].reason
  ).toBe('当前使用')
})

test('panel Gemini seats take precedence in the menu and batch, including without legacy inventory', () => {
  const taken = [env('legacy', 'shared')]
  const html = renderCreateForm(client([reported], taken))
  expect(option(html, 'shared', false)).toContain('还能绑 2 个')
  const selection = geminiProxySelection([reported], geminiSeats(1, taken))
  expect(randomProxyIds(selection.options, 3)).toEqual([
    'shared',
    'shared',
    null,
  ])
  expect(geminiBatchProxyIds('shared', [reported], 3, null)).toEqual([
    'shared',
    'shared',
    null,
  ])
  const held = {
    ...reported,
    seats: { ...reported.seats, gemini: { used: 3, limit: 3 } },
    eligibility: { ...reported.eligibility, gemini: denied('代理名额已满') },
  }
  expect(
    geminiProxySelection([held], geminiSeats(1, taken), { envId: 'legacy' })
      .openExits
  ).toEqual([held])
  expect(
    geminiProxySelection([held], null, { boundId: 'shared' }).choices[0].reason
  ).toBe('当前使用')
})

test('panel unknown Gemini usage keeps the server reason and never borrows legacy capacity', () => {
  const reason = 'Gemini 宿主清单不可用，请稍后重试'
  const unknown = {
    ...reported,
    seats: { ...reported.seats, gemini: { used: null, limit: 5 } },
    eligibility: { ...reported.eligibility, gemini: denied(reason) },
  }
  const blocked = {
    ...reported,
    id: 'subnet',
    label: 'subnet',
    eligibility: {
      ...reported.eligibility,
      gemini: denied('Gemini 同一 /24 网段已有占用'),
    },
  }
  const html = renderCreateForm(client([unknown, blocked], []))
  const disabled = option(html, 'shared', true)
  expect(disabled).toContain('名额未知')
  expect(disabled).toContain(reason)
  expect(disabled).not.toContain('余 0 个')
  expect(quickSelectProxyIds([unknown], 'idle', geminiSeats(5, []))).toEqual([])
  expect(option(html, 'subnet', true)).toContain('Gemini 同一 /24 网段已有占用')
  expect(option(html, '随机代理', true)).toContain('不会直连')
  expect(
    geminiProxySelection([unknown, blocked], geminiSeats(5, [])).options
  ).toEqual([])
  expect(
    geminiBatchProxyIds('shared', [unknown, blocked], 2, geminiSeats(5, []))
  ).toEqual([null, null])
})

test('unavailable inventory is not reported as a full pool alongside another full proxy', () => {
  const full = {
    ...reported,
    seats: { ...reported.seats, gemini: { used: 3, limit: 3 } },
    eligibility: { ...reported.eligibility, gemini: denied('代理名额已满') },
  }
  const unknown = {
    ...row('unknown'),
    seats: { ...reported.seats, gemini: { used: null, limit: 3 } },
    eligibility: { ...reported.eligibility, gemini: denied('清单不可用') },
  }
  const html = renderCreateForm(client([full, unknown], [], 3))
  expect(html).not.toContain('Gemini 环境名额都已占用')
  expect(html).toContain('名额未知')
})

test('unnamed Gemini proxies show the endpoint first and keep the id on the second line', () => {
  const proxy = {
    ...row('px-unnamed'),
    label: '',
    host: '203.0.113.47',
    port: 1080,
    geo: { ip: '203.0.113.50' },
  }
  const html = renderCreateForm(client([proxy], []))
  const item = option(html, '203.0.113.47:1080', false)
  expect(item).toContain('>px-unnamed</span>')
})

test('Gemini shows unavailable reasons without exposing local or foreign exits', () => {
  const dual = {
    ...row('dual'),
    geo: { city: '东京' },
    geo_v6: { ip: 'exit.example.org' },
  }
  const { choices } = geminiProxySelection([dual], null)
  expect(
    matchingProxies(orderedProxies(choices), '东京 exit.example.org')
  ).toMatchObject([{ id: 'dual' }])
  const html = renderCreateForm(
    client(
      [
        row('free'),
        row('taken'),
        { ...row('v6'), address_family: 6 },
        { ...row('foreign'), owner_user_id: 'other' },
        { ...row('px-local'), kind: 'local' },
        { ...row('broken'), status: 'fail' },
        { ...row('off'), enabled: false },
        { ...row('https'), kind: 'https' },
      ],
      [env('one', 'taken')]
    )
  )
  expect(html).toContain('aria-label="搜索代理"')
  expect(option(html, 'free', false)).toContain('还能绑 1 个')
  expect(option(html, 'taken', true)).toContain('名额已满')
  expect(option(html, 'v6', true)).toContain('不支持 IPv6')
  expect(option(html, 'https', true)).toContain('协议不支持')
  expect(option(html, 'broken', true)).toContain('不通')
  expect(option(html, 'off', true)).toContain('已停用')
  expect(html).not.toMatch(/>foreign<|>px-local</)
})

test('one selector uses the account platform allowance, retains the current binding and never allocates direct', () => {
  const a = {
    ...row('a'),
    host: 'a.example.org',
    port: 1080,
    bound_vm_ids: ['claude-a', 'codex-a'],
    kind: 'socks5',
  } as const
  const b = {
    ...row('b'),
    host: 'b.example.org',
    port: 1080,
    bound_vm_ids: ['codex-b'],
  }
  const accounts = [
    env('one', 'b'),
    env('two', 'b'),
    { ...env('old', 'a'), auth_state: 'disabled' },
  ]
  const c = client([a, b], accounts, 2)
  const html = renderCreateForm(c)
  expect(option(html, '随机代理', false)).toContain('aria-selected="true"')
  expect(option(html, 'a', false)).toContain('还能绑 2 个')
  expect(option(html, 'a', false)).toContain('a.example.org:1080')
  expect(option(html, 'b', true)).toContain('名额已满')
  const rows = [
    { id: 'a', enabled: true, bound_vm_ids: ['claude-a', 'codex-a'] },
    { id: 'b', enabled: true, bound_vm_ids: ['codex-b'] },
    { id: 'px-local', kind: 'local', enabled: true },
  ]
  const { options, choices, actions } = vmProxySelection(rows, 2)
  const vmHtml = renderToStaticMarkup(
    <ProxySelect
      label='选择代理'
      choices={choices}
      actions={actions}
      value={PROXY_RANDOM}
      onChange={() => {}}
    />
  )
  expect(option(vmHtml, 'b', false)).toContain('还能绑 1 个')
  expect(option(vmHtml, 'a', true)).toContain('名额已满')
  expect(
    vmProxyOptions(rows, 2, { vmId: 'claude-a' }).map((p) => p.id)
  ).toContain('a')
  expect(randomProxyIds(options, 2)).toEqual(['b', null])
  expect(() =>
    resolveAccountProxy(
      PROXY_RANDOM,
      vmProxyOptions(rows, 2, { dedicated: new Set(['b']) })
    )
  ).toThrow('不会自动直连')
  expect(resolveAccountProxy('px-local', options)).toBe('px-local')
})

test('random dispersal respects independent seats, reserved exits, IPv6 policy and inactive references', () => {
  const seats = geminiSeats(2, [
    env('g', 'one'),
    { ...env('kept', 'two'), auth_state: 'disabled' },
  ])!
  const { options } = geminiProxySelection(
    [row('one'), row('two'), row('reserved')],
    seats,
    { dedicated: ['reserved'] }
  )
  expect(randomProxyIds(options, 4, () => 0)).toEqual([
    'two',
    'one',
    'two',
    null,
  ])
  expect(
    quickSelectProxyIds(
      [{ id: 'one' }, { id: 'two' }, { id: 'three' }],
      'idle',
      seats
    )
  ).toEqual(['three'])
  expect(summarizeProxyBatchImpact([{ id: 'two' }], seats).accounts).toEqual([
    'Gemini · kept（已停用，保留绑定）',
  ])
  const v6 = {
    id: 'v6',
    kind: 'socks5',
    address_family: 6 as const,
    enabled: true,
    status: 'ok',
  }
  expect(vmProxyOptions([v6], 2)).toHaveLength(1)
  expect(
    vmProxyOptions([{ ...v6, blocked_reason: 'ipv6_disabled' }], 2)
  ).toEqual([])
  expect(option(renderCreateForm(client([v6], [], 2)), 'v6', true)).toContain(
    '不支持 IPv6'
  )
})

test('seats count the environments on each row; the one already there keeps its row', () => {
  const seats = geminiSeats(1, [env('gemini-a', 'px-full')])
  expect(seats).not.toBeNull()
  expect(geminiProxyHasSeat('px-full', seats)).toBe(false)
  expect(geminiProxyHasSeat('px-full', seats, 'gemini-b')).toBe(false)
  expect(geminiProxyHasSeat('px-full', seats, 'gemini-a')).toBe(true)
  expect(geminiProxyHasSeat('px-free', seats)).toBe(true)
  expect(geminiSeatsOf(row('px-full'), seats)).toEqual({
    ids: ['gemini-a'],
    used: 1,
    limit: 1,
    free: 0,
  })
  expect(
    geminiProxyHasSeat('px-full', geminiSeats(2, [env('gemini-a', 'px-full')]))
  ).toBe(true)
})

test('without a reported cap (older server) or inventory, nothing is filtered', () => {
  expect(geminiSeats(undefined, [env('gemini-a', 'px-full')])).toBeNull()
  expect(geminiSeats(null, [])).toBeNull()
  expect(geminiSeats(1, undefined)).toBeNull()
  expect(geminiSeats(0, [])).toBeNull()
  expect(geminiProxyHasSeat('px-full', null)).toBe(true)
})

test('batch import gives each account its own seat, chosen row first, and marks the rest null', () => {
  const rows = [row('px-1'), row('px-2'), row('px-3')]
  const empty = geminiSeats(1, [])
  expect(geminiBatchProxyIds('px-2', rows, 3, empty)).toEqual([
    'px-2',
    'px-1',
    'px-3',
  ])
  expect(geminiBatchProxyIds('px-1', rows, 5, empty)).toEqual([
    'px-1',
    'px-2',
    'px-3',
    null,
    null,
  ])
  expect(geminiBatchProxyIds('px-1', rows, 3, geminiSeats(2, []))).toEqual([
    'px-1',
    'px-1',
    'px-2',
  ])
  expect(
    geminiBatchProxyIds(
      'px-1',
      rows,
      2,
      geminiSeats(1, [env('gemini-x', 'px-2')])
    )
  ).toEqual(['px-1', 'px-3'])
  expect(geminiBatchProxyIds('px-1', rows, 2, empty, ['px-1', 'px-2'])).toEqual(
    ['px-1', 'px-3']
  )
  expect(geminiBatchProxyIds('px-1', rows, 3, null)).toEqual([
    'px-1',
    'px-1',
    'px-1',
  ])
})

function client(
  proxies: GeminiProxy[],
  environments: {
    id: string
    name: string
    proxy_id: string
    auth_state?: string
  }[],
  bindLimit: number | null = 1
) {
  const c = new QueryClient()
  c.setQueryData(['panel', 'me'], { role: 'admin' })
  c.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    payload_state: 'installed',
    environments: environments.map((e) => ({
      ...e,
      auth_method: 'oauth',
      auth_state: e.auth_state ?? 'authorized',
      models: [],
    })),
  })
  c.setQueryData(['panel', 'proxies'], {
    proxies,
    ...(bindLimit != null
      ? { config: { bind_limit: bindLimit, bind_limit_gemini: 1 } }
      : {}),
  })
  return c
}

function renderCreateForm(c: QueryClient) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <GeminiEnvironments />
    </QueryClientProvider>
  )
}

test('the create form only offers rows with a free Gemini seat', () => {
  const html = renderCreateForm(
    client([row('px-full'), row('px-free')], [env('gemini-a', 'px-full')])
  )
  expect(option(html, 'px-free', false)).toContain('还能绑 1 个')
  expect(option(html, 'px-full', true)).toContain('名额已满')
  expect(html).not.toContain('Gemini 环境名额都已占用')

  const allTaken = renderCreateForm(
    client([row('px-full')], [env('gemini-a', 'px-full')])
  )
  expect(option(allTaken, 'px-full', true)).toContain('名额已满')
  expect(allTaken).toContain(
    '每条代理的 Gemini 环境名额都已占用（每条 1 个）。'
  )

  const shared = renderCreateForm(
    client([row('px-shared')], [env('gemini-a', 'px-shared')], 5)
  )
  expect(option(shared, 'px-shared', false)).toContain('还能绑 4 个')

  const oldServer = renderCreateForm(
    client([row('px-full'), row('px-free')], [env('gemini-a', 'px-full')], null)
  )
  expect(option(oldServer, 'px-full', false)).toContain('名额未知')
  expect(oldServer).not.toContain('Gemini 环境名额都已占用')
})

const me = {
  id: 'gemini-me',
  name: 'Gemini Me',
  proxy_id: 'px-mine',
  proxy_ready: true,
  auth_method: 'oauth' as const,
  auth_state: 'authorized' as const,
  runtime_ready: true,
  billing_ready: true,
  kernel_version: '0.0.0-test',
  created_at: null,
  updated_at: null,
  schedulable: true,
  models_discovered: false,
  models: [],
  account: null,
}

test('the change-proxy picker only offers other rows with a free Gemini seat', () => {
  const environments = [
    env('gemini-me', 'px-mine'),
    env('gemini-other', 'px-full'),
  ]
  const html = renderToStaticMarkup(
    <QueryClientProvider
      client={client(
        [row('px-mine'), row('px-full'), row('px-free')],
        environments
      )}
    >
      <GeminiProxyPanel
        environment={me}
        active
        seats={geminiSeats(1, environments)}
      />
    </QueryClientProvider>
  )
  expect(option(html, 'px-free', false)).toContain('还能绑 1 个')
  expect(option(html, 'px-full', true)).toContain('名额已满')
  expect(option(html, 'px-mine', true)).toContain('当前使用')
})

test('the change-proxy picker says so when every other row is taken', () => {
  const environments = [
    env('gemini-me', 'px-mine'),
    env('gemini-other', 'px-full'),
  ]
  const html = renderToStaticMarkup(
    <QueryClientProvider
      client={client([row('px-mine'), row('px-full')], environments)}
    >
      <GeminiProxyPanel
        environment={me}
        active
        seats={geminiSeats(1, environments)}
      />
    </QueryClientProvider>
  )
  expect(option(html, 'px-full', true)).toContain('名额已满')
  expect(html).toContain('每条代理的 Gemini 环境名额都已占用（每条 1 个）。')
  const unknown = renderToStaticMarkup(
    <QueryClientProvider
      client={client([row('px-mine'), row('px-full')], environments, null)}
    >
      <GeminiProxyPanel environment={me} active seats={null} />
    </QueryClientProvider>
  )
  expect(option(unknown, 'px-full', false)).toContain('名额未知')
})

test('ImportProxyStep saves only on explicit primary button click, not on textarea blur', async () => {
  const qc = new QueryClient()
  qc.setQueryData(['panel', 'proxies'], { proxies: [] })
  vi.mocked(api).mockReset()
  vi.mocked(api).mockResolvedValue({
    bound: { id: 'px-1', bound_vm_id: 'vm-1' },
  })
  importStepMock.capture = true
  importStepMock.textareaProps = undefined
  importStepMock.buttons = []
  importStepMock.refValue = '1.2.3.4:1080:user:pass'

  try {
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <ImportProxyStep vmId='vm-1' />
      </QueryClientProvider>
    )
    const capturedTextarea = (
      importStepMock as {
        textareaProps?: TextareaHTMLAttributes<HTMLTextAreaElement>
      }
    ).textareaProps
    expect(capturedTextarea).toBeDefined()
    expect(capturedTextarea?.onBlur).toBeUndefined()
    expect(html).toContain('保存代理配置')
    expect(html).not.toContain('>导入并绑定<')

    const saveBtn = importStepMock.buttons.find((b) =>
      String(b.className || '').includes('bg-primary')
    )
    expect(saveBtn).toBeDefined()
    expect(saveBtn?.type).toBe('button')
    expect(renderToStaticMarkup(<>{saveBtn?.children}</>)).toContain(
      '保存代理配置'
    )
    expect(api).not.toHaveBeenCalled()

    saveBtn?.onClick?.({} as never)
    await Promise.resolve()
    await Promise.resolve()
    expect(api).toHaveBeenCalledWith(
      '/api/panel/proxies/import',
      expect.objectContaining({
        method: 'POST',
        body: JSON.stringify({
          text: '1.2.3.4:1080:user:pass',
          bind_vm_id: 'vm-1',
        }),
      })
    )
  } finally {
    importStepMock.capture = false
    importStepMock.refValue = ''
  }
})
