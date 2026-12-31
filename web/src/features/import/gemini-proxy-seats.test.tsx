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
  geminiProxyChoices,
  vmProxyOptions,
  randomProxyIds,
  resolveAccountProxy,
} from '@/features/proxies/account-proxy'
import { AccountProxySelect } from '@/features/proxies/account-proxy-select'
import {
  summarizeProxyBatchImpact,
  quickSelectProxyIds,
} from '@/features/proxies/proxy-batch-model'
import { GeminiEnvironments } from './gemini-environments'
import {
  geminiBatchProxyIds,
  geminiProxyHasSeat,
  geminiSeats,
  geminiSeatsOf,
  type GeminiProxy,
} from './gemini-operations'
import { GeminiProxyPanel } from './gemini-proxy-panel'
import { ImportProxyStep } from './import-proxy-step'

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

function row(id: string): GeminiProxy {
  return {
    id,
    label: id,
    enabled: true,
    status: 'ok',
    kind: 'socks5',
    address_family: 4,
  }
}

const env = (id: string, proxy_id: string) => ({ id, name: id, proxy_id })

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
  expect(html).toContain('value="__random__"')
  expect(html).toContain('Gemini 0/2 · 余 2 · a.example.org:1080 · a')
  expect(html).not.toContain('value="b"')
  const rows = [
    { id: 'a', enabled: true, bound_vm_ids: ['claude-a', 'codex-a'] },
    { id: 'b', enabled: true, bound_vm_ids: ['codex-b'] },
    { id: 'px-local', kind: 'local', enabled: true },
  ]
  const options = vmProxyOptions(rows, 2)
  const vmHtml = renderToStaticMarkup(
    <AccountProxySelect
      value={PROXY_RANDOM}
      options={options}
      onChange={() => {}}
    />
  )
  expect(vmHtml).toContain('Claude / Codex 1/2 · 余 1')
  expect(vmHtml).not.toContain('value="a"')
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
  const options = geminiProxyChoices(
    [row('one'), row('two'), row('reserved')],
    seats,
    ['reserved']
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
  expect(renderCreateForm(client([v6], [], 2))).not.toContain('value="v6"')
})

test('seats count the environments on each row; the one already there keeps its row', () => {
  const seats = geminiSeats(1, [env('gemini-a', 'px-full')])
  expect(seats).not.toBeNull()
  expect(geminiProxyHasSeat('px-full', seats)).toBe(false)
  expect(geminiProxyHasSeat('px-full', seats, 'gemini-b')).toBe(false)
  expect(geminiProxyHasSeat('px-full', seats, 'gemini-a')).toBe(true)
  expect(geminiProxyHasSeat('px-free', seats)).toBe(true)
  expect(geminiSeatsOf('px-full', seats!)).toEqual({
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
  // A row that is already full is skipped.
  expect(
    geminiBatchProxyIds(
      'px-1',
      rows,
      2,
      geminiSeats(1, [env('gemini-x', 'px-2')])
    )
  ).toEqual(['px-1', 'px-3'])
  // A row kept for degraded accounts is used only when it was chosen.
  expect(geminiBatchProxyIds('px-1', rows, 2, empty, ['px-1', 'px-2'])).toEqual(
    ['px-1', 'px-3']
  )
  // Unknown seats: every account on the chosen row, as before.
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
  /** null = an older server that does not report the cap */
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
  expect(html).toContain(
    '<option value="px-free">Gemini 0/1 · 余 1 · px-free</option>'
  )
  expect(html).not.toContain('value="px-full"')
  expect(html).not.toContain('Gemini 环境名额都已占用')

  const allTaken = renderCreateForm(
    client([row('px-full')], [env('gemini-a', 'px-full')])
  )
  expect(allTaken).not.toContain('value="px-full"')
  expect(allTaken).toContain(
    '每条代理的 Gemini 环境名额都已占用（每条 1 个）。'
  )

  const shared = renderCreateForm(
    client([row('px-shared')], [env('gemini-a', 'px-shared')], 5)
  )
  expect(shared).toContain('value="px-shared"')

  // An older server without the cap keeps every row and shows no seat note.
  const oldServer = renderCreateForm(
    client([row('px-full'), row('px-free')], [env('gemini-a', 'px-full')], null)
  )
  expect(oldServer).toContain('value="px-full"')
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
  expect(html).toContain(
    '<option value="px-free">Gemini 0/1 · 余 1 · px-free</option>'
  )
  expect(html).not.toContain('value="px-full"')
  // The row it already uses is the bound one, not a candidate.
  expect(html).not.toContain('value="px-mine"')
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
  expect(html).not.toContain('value="px-full"')
  expect(html).toContain('每条代理的 Gemini 环境名额都已占用（每条 1 个）。')
  // Without seats (older server) the other row is offered as before.
  const unknown = renderToStaticMarkup(
    <QueryClientProvider
      client={client([row('px-mine'), row('px-full')], environments, null)}
    >
      <GeminiProxyPanel environment={me} active seats={null} />
    </QueryClientProvider>
  )
  expect(unknown).toContain('value="px-full"')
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
