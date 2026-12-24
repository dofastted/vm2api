import {
  createElement,
  type ElementType,
  type InputHTMLAttributes,
  type ReactNode,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { apiEndpointsQueryOptions } from '@/features/api-endpoints/queries'
import {
  DEFAULT_URL,
  API_DEFAULTS,
  DIRECT,
  activeKeyCooldowns,
  draftFromStored,
  endpointBodyPolicyRequest,
  endpointDeleteRequest,
  removeEndpointRow,
  endpointModelRequest,
  endpointSaveRequest,
  formatRemainingCooldown,
  parseCooldownUntilMs,
  patchCachedApiEndpoint,
} from './endpoint-save'
import { AnthropicConsolePage } from './index'

const consoleMock = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  cursor: 0,
  effects: [] as Array<() => void | (() => void)>,
  inputs: [] as Array<InputHTMLAttributes<HTMLInputElement>>,
  buttons: [] as Array<Record<string, unknown>>,
  confirmDialogs: [] as Array<Record<string, unknown>>,
  menuItems: [] as Array<Record<string, unknown>>,
  apiHandler: undefined as
    ((path: string, init?: RequestInit) => Promise<unknown>) | undefined,
  storedOverride: undefined as Record<string, unknown> | undefined,
}))

vi.mock('@/lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/lib/api')>()
  return {
    ...actual,
    api: (path: string, init?: RequestInit) => {
      if (consoleMock.apiHandler) return consoleMock.apiHandler(path, init)
      return actual.api(path, init)
    },
  }
})

vi.mock('@tanstack/react-query', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@tanstack/react-query')>()
  return {
    ...actual,
    useQuery: (options: { queryKey: readonly unknown[] }) => {
      if (
        consoleMock.storedOverride &&
        options.queryKey[1] === 'api-endpoints'
      ) {
        return consoleMock.storedOverride
      }
      return actual.useQuery(options as never)
    },
  }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!consoleMock.enabled) return actual.useState(initial)
      const index = consoleMock.cursor++
      if (index >= consoleMock.values.length) {
        consoleMock.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        consoleMock.values[index],
        (next: unknown) => {
          consoleMock.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(consoleMock.values[index])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!consoleMock.enabled) return actual.useRef(initial)
      const index = consoleMock.cursor++
      if (index >= consoleMock.values.length) {
        consoleMock.values[index] = { current: initial }
      }
      return consoleMock.values[index]
    },
    useEffect: (effect: () => void | (() => void)) => {
      if (!consoleMock.enabled) return actual.useEffect(effect)
      consoleMock.effects.push(effect)
    },
  }
})

function nodeText(node: unknown): string {
  if (typeof node === 'string' || typeof node === 'number') return String(node)
  if (Array.isArray(node)) return node.map(nodeText).join('')
  if (node && typeof node === 'object' && 'props' in node) {
    const props = (node as { props?: { children?: unknown } }).props
    return nodeText(props?.children)
  }
  return ''
}

function captureConsoleInputs<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (consoleMock.enabled) {
      if (type === 'input') {
        consoleMock.inputs.push(props as InputHTMLAttributes<HTMLInputElement>)
      } else if (type === 'button') {
        consoleMock.buttons.push(props as Record<string, unknown>)
      }
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-runtime')>()
  return {
    ...actual,
    jsx: captureConsoleInputs(actual.jsx),
    jsxs: captureConsoleInputs(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureConsoleInputs(actual.jsxDEV),
  }
})

vi.mock('@/components/page-header', () => ({
  PageHeader: ({ title, children }: { title: string; children?: ReactNode }) =>
    createElement('main', null, createElement('h1', null, title), children),
}))

vi.mock('@/components/ui/dropdown-menu', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/ui/dropdown-menu')>()
  const Pass = ({ children }: { children?: ReactNode }) =>
    createElement('div', null, children)
  return {
    ...actual,
    DropdownMenu: ({ children }: { children?: ReactNode }) =>
      consoleMock.enabled
        ? createElement('div', null, children)
        : createElement(actual.DropdownMenu, null, children),
    DropdownMenuTrigger: ({ children }: { children?: ReactNode }) =>
      consoleMock.enabled
        ? children
        : createElement(actual.DropdownMenuTrigger, null, children),
    DropdownMenuContent: ({ children }: { children?: ReactNode }) =>
      consoleMock.enabled
        ? createElement('div', { role: 'menu' }, children)
        : createElement(actual.DropdownMenuContent, null, children),
    DropdownMenuItem: (props: Record<string, unknown>) => {
      if (!consoleMock.enabled) {
        return createElement(actual.DropdownMenuItem, props as never)
      }
      consoleMock.menuItems.push(props)
      return createElement(
        'button',
        {
          type: 'button',
          role: 'menuitem',
          'aria-label': props['aria-label'],
          disabled: props.disabled,
        },
        props.children as ReactNode
      )
    },
    DropdownMenuSeparator: () =>
      consoleMock.enabled
        ? createElement('hr')
        : createElement(actual.DropdownMenuSeparator),
    _Pass: Pass,
  }
})

vi.mock('@/components/confirm-dialog', async (importOriginal) => {
  const actual =
    await importOriginal<typeof import('@/components/confirm-dialog')>()
  return {
    ...actual,
    ConfirmDialog: (props: Record<string, unknown>) => {
      if (!consoleMock.enabled) {
        return createElement(actual.ConfirmDialog, props as never)
      }
      consoleMock.confirmDialogs.push(props)
      if (!props.open) return null
      return createElement(
        'div',
        { 'data-testid': 'confirm-dialog', role: 'alertdialog' },
        createElement('h2', null, props.title as ReactNode),
        props.desc as ReactNode,
        createElement(
          'button',
          { type: 'button', disabled: Boolean(props.disabled) },
          props.confirmText as ReactNode
        )
      )
    },
  }
})

const stored = draftFromStored({
  id: 'ep_1',
  base_url: 'https://relay.example.com',
  auth_scheme: 'authorization_bearer',
  api_key_entries: [{ id: 'ek_1', proxy_id: 'px_9' }],
})

describe('anthropic console endpoint save', () => {
  it('loads the stored proxy instead of falling back to direct', () => {
    expect(stored.proxyId).toBe('px_9')
    expect(stored.keyId).toBe('ek_1')
    expect(stored.authScheme).toBe('authorization_bearer')
    expect(stored.riskReviewEnabled).toBe(false)
  })

  it('refreshes the saved channel but previews a changed address or credential', () => {
    expect(endpointModelRequest(stored)).toMatchObject({
      apply: true,
      path: '/api/panel/api-endpoints/ep_1/fetch-models',
      body: { key_id: 'ek_1' },
    })
    const changed = {
      ...stored,
      baseUrl: 'https://new.example',
      apiKey: 'sk-fresh',
    }
    expect(endpointModelRequest(changed)).toMatchObject({
      apply: false,
      path: '/api/panel/api-endpoints/fetch-models',
      body: {
        base_url: changed.baseUrl,
        api_key: changed.apiKey,
        key_id: 'ek_1',
      },
    })
  })

  it('saving an unchanged stored row never sends name, models or proxy', () => {
    const req = endpointSaveRequest({ ...stored, apiKey: ' sk-new ' }, 'm1')
    expect(req.method).toBe('PATCH')
    expect(req.path).toBe('/api/panel/api-endpoints/ep_1')
    expect(req.body).toEqual({ key_id: 'ek_1', api_key: 'sk-new' })
  })

  it('sends only the fields the user changed', () => {
    const req = endpointSaveRequest(
      { ...stored, proxyId: DIRECT, baseUrl: DEFAULT_URL },
      'm1'
    )
    expect(req.body).toEqual({
      key_id: 'ek_1',
      proxy_id: '',
      kind: 'claude',
      base_url: DEFAULT_URL,
    })
    expect(req.body).not.toHaveProperty('models')
    expect(req.body).not.toHaveProperty('name')
  })

  it('creates a new endpoint with its first key and model', () => {
    const req = endpointSaveRequest(
      {
        id: 'tmp',
        baseUrl: DEFAULT_URL,
        authScheme: 'x_api_key',
        apiKey: 'sk-1234',
        proxyId: 'px_1',
      },
      'claude-sonnet-4-5'
    )
    expect(req.method).toBe('POST')
    expect(req.body).toMatchObject({
      kind: 'claude',
      risk_review_enabled: false,
      proxy_id: 'px_1',
      api_key_entries: [{ api_key: 'sk-1234' }],
      models: [{ name: 'claude-sonnet-4-5', alias: 'claude-sonnet-4-5' }],
    })
  })

  it('provides Anthropic and OpenAI defaults with their own authentication', () => {
    expect(API_DEFAULTS.anthropic).toEqual({
      baseUrl: DEFAULT_URL,
      authScheme: 'x_api_key',
    })
    expect(API_DEFAULTS.openai).toEqual({
      baseUrl: 'https://api.openai.com',
      authScheme: 'authorization_bearer',
    })
  })

  it('keeps OpenAI protocol on reload and saves all fetched models for API-key routing', () => {
    const row = draftFromStored({
      id: 'ep_openai',
      protocol: 'openai',
      base_url: 'https://relay.example',
      api_key_entries: [{ id: 'ek' }],
    })
    expect(row.protocol).toBe('openai')
    expect(row.authScheme).toBe('authorization_bearer')
    const request = endpointSaveRequest(
      {
        ...row,
        storedId: undefined,
        apiKey: 'sk-openai',
        fetchedModels: ['gpt-a', 'gpt-b'],
      },
      ''
    )
    expect(request.body).toMatchObject({
      kind: 'custom',
      protocol: 'openai',
      models: [
        { name: 'gpt-a', alias: 'gpt-a' },
        { name: 'gpt-b', alias: 'gpt-b' },
      ],
    })
  })

  it('requests a server-side merge without overwriting aliases or inventing a default model', () => {
    const req = endpointSaveRequest(
      {
        ...stored,
        fetchedModels: ['m1', 'm2'],
      },
      ''
    )
    expect(req.body).not.toHaveProperty('models')
    expect(req.body.fetched_models).toEqual([
      { name: 'm1', alias: 'm1' },
      { name: 'm2', alias: 'm2' },
    ])
    expect(() =>
      endpointSaveRequest({ ...stored, storedId: undefined }, '')
    ).toThrow('模型')
  })

  it('saves risk opt-in on creation and sends only changed stored toggles', () => {
    const row = draftFromStored({ id: 'review', risk_review_enabled: true })
    expect(row.riskReviewEnabled).toBe(true)
    expect(endpointSaveRequest(row, 'm').body).not.toHaveProperty(
      'risk_review_enabled'
    )
    expect(
      endpointSaveRequest({ ...row, riskReviewEnabled: false }, 'm').body
    ).toMatchObject({ risk_review_enabled: false })
    expect(
      endpointSaveRequest({ ...stored, riskReviewEnabled: true }, 'm').body
    ).toMatchObject({ risk_review_enabled: true })
    expect(
      endpointSaveRequest({ ...row, storedId: undefined }, 'm').body
    ).toMatchObject({ risk_review_enabled: true })
  })

  it('saves body policy on creation and sends only changed stored values', () => {
    const row = draftFromStored({ id: 'policy', body_policy: 'persona' })
    expect(row.bodyPolicy).toBe('persona')
    expect(endpointSaveRequest(row, 'm').body).not.toHaveProperty('body_policy')
    expect(
      endpointSaveRequest({ ...row, bodyPolicy: 'caller' }, 'm').body
    ).toMatchObject({ body_policy: 'caller' })
    expect(
      endpointSaveRequest({ ...stored, bodyPolicy: 'persona' }, 'm').body
    ).toMatchObject({ body_policy: 'persona' })
    expect(endpointSaveRequest(stored, 'm').body).not.toHaveProperty(
      'body_policy'
    )
    expect(
      endpointSaveRequest({ ...stored, storedId: undefined }, 'm').body
    ).toMatchObject({ body_policy: 'caller' })
  })

  it('defaults body policy to caller, builds single-field toggle PATCH, and keeps OpenAI endpoints out of it', () => {
    expect(draftFromStored({ id: 'plain' }).bodyPolicy).toBe('caller')
    expect(endpointBodyPolicyRequest('ep_1', 'persona')).toEqual({
      method: 'PATCH',
      path: '/api/panel/api-endpoints/ep_1',
      body: { body_policy: 'persona' },
    })
    expect(endpointBodyPolicyRequest('ep 1', 'caller')).toEqual({
      method: 'PATCH',
      path: '/api/panel/api-endpoints/ep%201',
      body: { body_policy: 'caller' },
    })
    expect(
      patchCachedApiEndpoint(
        {
          items: [
            { id: 'ep_1', body_policy: 'caller' },
            { id: 'ep_2', body_policy: 'persona' },
          ],
          presets: [],
        },
        { id: 'ep_1', body_policy: 'persona' }
      )
    ).toEqual({
      items: [
        { id: 'ep_1', body_policy: 'persona' },
        { id: 'ep_2', body_policy: 'persona' },
      ],
      presets: [],
    })
    expect(
      patchCachedApiEndpoint(
        { items: [{ id: 'ep_1', body_policy: 'caller' }] },
        { id: 'ep_new', body_policy: 'caller' }
      )
    ).toEqual({
      items: [
        { id: 'ep_1', body_policy: 'caller' },
        { id: 'ep_new', body_policy: 'caller' },
      ],
    })
    const oai = draftFromStored({
      id: 'oai',
      protocol: 'openai',
      body_policy: 'caller',
    })
    expect(
      endpointSaveRequest({ ...oai, bodyPolicy: 'persona' }, 'm').body
    ).not.toHaveProperty('body_policy')
    expect(
      endpointSaveRequest({ ...oai, storedId: undefined }, 'm').body
    ).not.toHaveProperty('body_policy')
  })

  it('loads the concurrency cap, always creates with it, and patches only a changed value', () => {
    expect(draftFromStored({ id: 'plain' }).maxConcurrency).toBe('20')
    for (const protocol of ['anthropic', 'openai', 'gemini'] as const) {
      const row = draftFromStored({ id: 'cap', protocol, max_concurrency: 7 })
      expect(row.maxConcurrency).toBe('7')
      expect(endpointSaveRequest(row, 'm').body).not.toHaveProperty(
        'max_concurrency'
      )
      expect(
        endpointSaveRequest({ ...row, maxConcurrency: ' 200 ' }, 'm').body
      ).toMatchObject({ max_concurrency: 200 })
      const { maxConcurrency: _unset, ...unset } = row
      expect(
        endpointSaveRequest({ ...unset, storedId: undefined }, 'm').body
      ).toMatchObject({ max_concurrency: 20 })
      expect(
        endpointSaveRequest({ ...row, storedId: undefined }, 'm').body
      ).toMatchObject({ max_concurrency: 7 })
    }
  })

  it('refuses to save a concurrency cap outside 1 to 1024', () => {
    for (const ok of ['1', '1024']) {
      expect(
        endpointSaveRequest({ ...stored, maxConcurrency: ok }, 'm').body
      ).toMatchObject({ max_concurrency: Number(ok) })
    }
    for (const bad of ['', '0', '-1', '1025', '2.5', '1e2', 'abc']) {
      for (const storedId of ['ep_1', undefined]) {
        expect(() =>
          endpointSaveRequest({ ...stored, storedId, maxConcurrency: bad }, 'm')
        ).toThrow('并发上限')
      }
    }
  })

  it('does not enroll OpenAI endpoints in the Anthropic risk toggle', () => {
    const row = draftFromStored({
      id: 'oai',
      protocol: 'openai',
      risk_review_enabled: true,
    })
    expect(
      endpointSaveRequest({ ...row, riskReviewEnabled: false }, 'm').body
    ).not.toHaveProperty('risk_review_enabled')
    expect(
      endpointSaveRequest({ ...row, storedId: undefined }, 'm').body
    ).not.toHaveProperty('risk_review_enabled')
  })

  it('defaults Gemini protocol to native official URL and x-goog-api-key auth', () => {
    expect(API_DEFAULTS.gemini).toEqual({
      baseUrl: 'https://generativelanguage.googleapis.com',
      authScheme: 'x_goog_api_key',
    })
    const official = draftFromStored({
      id: 'ep_gem',
      protocol: 'gemini',
      base_url: 'https://generativelanguage.googleapis.com',
      api_key_entries: [{ id: 'ek_gem' }],
    })
    expect(official.protocol).toBe('gemini')
    expect(official.authScheme).toBe('x_goog_api_key')
    const createOfficial = endpointSaveRequest(
      {
        ...official,
        storedId: undefined,
        apiKey: 'AIza-test',
        fetchedModels: ['gemini-2.5-pro'],
      },
      ''
    )
    expect(createOfficial.body).toMatchObject({
      kind: 'gemini',
      protocol: 'gemini',
      auth_scheme: 'x_goog_api_key',
      models: [{ name: 'gemini-2.5-pro', alias: 'gemini-2.5-pro' }],
    })
    expect(createOfficial.body).not.toHaveProperty('risk_review_enabled')
    expect(createOfficial.body).not.toHaveProperty('body_policy')

    const customBearer = draftFromStored({
      id: 'ep_gem_custom',
      protocol: 'gemini',
      base_url: 'https://kin.fkcodex.com',
      auth_scheme: 'authorization_bearer',
      api_key_entries: [{ id: 'ek_gem_2' }],
    })
    expect(customBearer.authScheme).toBe('authorization_bearer')
  })

  it('parses and formats read-only key cooldown_until badges while ignoring expired or disabled keys', () => {
    const now = Date.parse('2026-12-01T04:00:00.000Z')
    expect(parseCooldownUntilMs('2026-12-01T04:00:45.000Z')).toBe(now + 45_000)
    expect(parseCooldownUntilMs(now + 90_000)).toBe(now + 90_000)
    expect(parseCooldownUntilMs('')).toBeNull()
    expect(parseCooldownUntilMs(null)).toBeNull()
    expect(formatRemainingCooldown(now + 45_000, now)).toBe('45 秒后恢复')
    expect(formatRemainingCooldown(now + 120_000, now)).toBe('约 2 分钟后恢复')

    const draft = draftFromStored({
      id: 'ep_cool',
      protocol: 'anthropic',
      api_key_entries: [
        {
          id: 'ek_cooling',
          key_suffix: 'a1b2',
          disabled: false,
          cooldown_until: '2026-12-01T04:00:45.000Z',
        },
        {
          id: 'ek_expired',
          key_suffix: 'c3d4',
          disabled: false,
          cooldown_until: '2026-12-01T03:59:59.000Z',
        },
        {
          id: 'ek_disabled',
          key_suffix: 'e5f6',
          disabled: true,
          cooldown_until: now + 60_000,
        },
      ],
    })
    expect(activeKeyCooldowns(draft.keyEntries, now)).toEqual([
      {
        keyId: 'ek_cooling',
        keySuffix: 'a1b2',
        untilMs: now + 45_000,
        label: '…a1b2 冷却中 · 45 秒后恢复',
      },
    ])
  })
})

describe('API channel deletion', () => {
  it('uses the saved id after creating a row with a different client id', () => {
    expect(
      endpointDeleteRequest({
        ...stored,
        id: 'draft',
        storedId: 'ep 1',
        baseUrl: 'https://edited.example',
      })
    ).toEqual({
      method: 'DELETE',
      path: '/api/panel/api-endpoints/ep%201',
      storedId: 'ep 1',
    })
  })

  it('discards a draft locally and keeps other edits', () => {
    const draft = { ...stored, id: 'draft', storedId: undefined }
    const edited = { ...stored, baseUrl: 'https://edited.example' }
    expect(endpointDeleteRequest(draft)).toBeNull()
    const remaining = removeEndpointRow([draft, edited], draft.id, () => draft)
    expect(remaining).toEqual([edited])
    expect(remaining[0]).toBe(edited)
  })

  it('leaves a new empty draft when the last saved row of one protocol is deleted', () => {
    const other = draftFromStored({ id: 'ep_2', protocol: 'openai' })
    const remaining = removeEndpointRow(
      [stored, other],
      stored.id,
      (protocol) => ({
        id: 'fresh',
        protocol,
        ...API_DEFAULTS[protocol],
        proxyId: DIRECT,
        apiKey: '',
      })
    )
    expect(remaining).toHaveLength(2)
    expect(remaining[0]).toBe(other)
    expect(remaining[1]).toMatchObject({
      id: 'fresh',
      protocol: 'anthropic',
      apiKey: '',
    })
    expect(endpointDeleteRequest(remaining[1])).toBeNull()
  })
})

describe('AnthropicConsolePage concurrency cap', () => {
  it('shows the stored cap, flags a bad value, and keeps the saved value after PATCH', async () => {
    const saved = {
      id: 'ep_cap',
      protocol: 'openai' as const,
      base_url: 'https://cap.example',
      auth_scheme: 'authorization_bearer' as const,
      api_key_entries: [{ id: 'ek_cap', api_key: '' }],
    }
    const bodies: unknown[] = []
    consoleMock.apiHandler = (_path, init) => {
      if (init?.method !== 'PATCH') return Promise.resolve({})
      const body = JSON.parse(String(init.body))
      bodies.push(body)
      return Promise.resolve({
        item: { ...saved, max_concurrency: body.max_concurrency },
      })
    }
    consoleMock.enabled = true
    consoleMock.values = []
    try {
      const qc = new QueryClient()
      qc.setQueryData(apiEndpointsQueryOptions().queryKey, {
        items: [{ ...saved, max_concurrency: 7 }],
      })
      const render = () => {
        consoleMock.cursor = 0
        consoleMock.effects = []
        consoleMock.inputs = []
        consoleMock.buttons = []
        return renderToStaticMarkup(
          createElement(
            QueryClientProvider,
            { client: qc },
            createElement(AnthropicConsolePage)
          )
        )
      }
      const cap = () =>
        consoleMock.inputs.find((i) => i['aria-label'] === '并发上限 1')
      const click = (match: (b: Record<string, unknown>) => boolean) =>
        (
          consoleMock.buttons.find(match)?.onClick as (() => void) | undefined
        )?.()
      const save = () => click((b) => b['aria-label'] === '保存渠道 1')

      render()
      expect(cap()?.value).toBe('20')
      click((b) => nodeText(b.children) === 'openai')
      expect(render()).toContain('同时进行的请求和会话数')
      expect(cap()?.value).toBe('7')

      cap()?.onChange?.({ target: { value: '0' } } as never)
      render()
      expect(cap()?.['aria-invalid']).toBe(true)
      cap()?.onChange?.({ target: { value: '64' } } as never)
      render()
      expect(cap()?.['aria-invalid']).toBe(false)

      save()
      await new Promise((r) => setTimeout(r, 10))
      render()
      expect(cap()?.value).toBe('64')
      save()
      await new Promise((r) => setTimeout(r, 10))
      expect(bodies).toEqual([
        { key_id: 'ek_cap', max_concurrency: 64 },
        { key_id: 'ek_cap' },
      ])
    } finally {
      consoleMock.apiHandler = undefined
      consoleMock.enabled = false
      consoleMock.values = []
    }
  })
})

describe('AnthropicConsolePage QueryGate and draft protection', () => {
  it('hides the editable form with skeleton while loading, shows retry on error, and does not overwrite user edits on refetch', () => {
    const qcPending = new QueryClient()
    const loadingHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qcPending },
        createElement(AnthropicConsolePage)
      )
    )
    expect(loadingHtml).toContain('aria-busy="true"')
    expect(loadingHtml).not.toContain('aria-label="地址 1"')

    const qcError = new QueryClient()
    consoleMock.storedOverride = {
      data: undefined,
      isPending: false,
      isLoading: false,
      isError: true,
      error: new Error('upstream fetch failed'),
      refetch: vi.fn(),
    }
    const errorHtml = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: qcError },
        createElement(AnthropicConsolePage)
      )
    )
    consoleMock.storedOverride = undefined
    expect(errorHtml).toContain('加载失败')
    expect(errorHtml).toContain('upstream fetch failed')
    expect(errorHtml).toContain('重试')
    expect(errorHtml).not.toContain('aria-label="地址 1"')

    consoleMock.enabled = true
    consoleMock.values = []
    try {
      const qcReady = new QueryClient()
      qcReady.setQueryData(apiEndpointsQueryOptions().queryKey, {
        items: [
          {
            id: 'ep_1',
            protocol: 'anthropic',
            base_url: 'https://initial.example',
            auth_scheme: 'x_api_key',
            api_key_entries: [{ id: 'ek_1', api_key: '' }],
          },
        ],
      })
      const renderReady = () => {
        consoleMock.cursor = 0
        consoleMock.effects = []
        consoleMock.inputs = []
        return renderToStaticMarkup(
          createElement(
            QueryClientProvider,
            { client: qcReady },
            createElement(AnthropicConsolePage)
          )
        )
      }

      const readyHtml = renderReady()
      expect(readyHtml).toContain('https://initial.example')
      expect(readyHtml).toContain('aria-label="测试渠道 1"')
      expect(readyHtml).toContain('aria-label="保存渠道 1"')
      expect(readyHtml).toContain('aria-label="更多操作 · 渠道 1"')
      expect(readyHtml).toContain('aria-label="渠道 1 代理：直连"')
      expect(readyHtml).toContain('<form')
      const urlInput = consoleMock.inputs.find(
        (input) => input['aria-label'] === '地址 1'
      )
      urlInput?.onChange?.({
        target: { value: 'https://user-edited.example' },
      } as never)
      expect(renderReady()).toContain('https://user-edited.example')

      // 后台重新拉取到新数据并触发 effects 后，不应覆盖用户已改内容
      qcReady.setQueryData(apiEndpointsQueryOptions().queryKey, {
        items: [
          {
            id: 'ep_1',
            protocol: 'anthropic',
            base_url: 'https://server-refetch.example',
            auth_scheme: 'x_api_key',
            api_key_entries: [{ id: 'ek_1', api_key: '' }],
          },
        ],
      })
      const htmlAfterRefetch = renderReady()
      for (const effect of consoleMock.effects) effect()
      expect(renderReady()).toContain('https://user-edited.example')
      expect(htmlAfterRefetch).not.toContain('https://server-refetch.example')
    } finally {
      consoleMock.enabled = false
      consoleMock.values = []
    }
  })

  it('locks concurrent saves independently until out-of-order responses settle, locks bottom fetch target row, exposes table semantics, and confirms unsaved row discard', async () => {
    function deferred<T>() {
      let resolve!: (value: T) => void
      let reject!: (err: unknown) => void
      const promise = new Promise<T>((res, rej) => {
        resolve = res
        reject = rej
      })
      return { promise, resolve, reject }
    }

    const saveA = deferred<{ item: { id: string; base_url: string } }>()
    const saveB = deferred<{ item: { id: string; base_url: string } }>()
    const fetch1 = deferred<{ models: Array<{ id: string }> }>()
    const apiSpy = vi.fn((path: string, init?: RequestInit) => {
      const body = typeof init?.body === 'string' ? init.body : ''
      if (path === '/api/panel/api-endpoints' && init?.method === 'POST') {
        if (body.includes('https://a.example')) return saveA.promise
        if (body.includes('https://b.example')) return saveB.promise
      }
      if (
        path.startsWith('/api/panel/api-endpoints') &&
        path.endsWith('/fetch-models')
      ) {
        return fetch1.promise
      }
      return Promise.resolve({})
    })
    consoleMock.apiHandler = apiSpy

    consoleMock.enabled = true
    consoleMock.values = []
    try {
      const qc = new QueryClient()
      qc.setQueryData(apiEndpointsQueryOptions().queryKey, {
        items: [
          {
            id: 'ep_saved',
            protocol: 'anthropic',
            base_url: 'https://saved.example',
            auth_scheme: 'x_api_key',
            api_key_entries: [{ id: 'ek_saved', api_key: '' }],
          },
        ],
      })

      const render = () => {
        consoleMock.cursor = 0
        consoleMock.effects = []
        consoleMock.inputs = []
        consoleMock.buttons = []
        consoleMock.menuItems = []
        consoleMock.confirmDialogs = []
        return renderToStaticMarkup(
          createElement(
            QueryClientProvider,
            { client: qc },
            createElement(AnthropicConsolePage)
          )
        )
      }

      // Semantics + menu disambiguation on initial render
      const initialHtml = render()
      expect(initialHtml).toContain('role="table"')
      expect(initialHtml).toContain('role="columnheader">操作</span>')
      expect(initialHtml).toContain('aria-label="获取渠道 1 模型"')
      expect(initialHtml).toContain('aria-label="删除渠道 1"')

      // Bottom fetchModels locks only the selected row (ep_saved), leaving other rows unlocked
      const addBtn = consoleMock.buttons.find((b) =>
        nodeText(b.children).includes('添加一个地址')
      )
      ;(addBtn?.onClick as (() => void) | undefined)?.()
      render()
      const bottomFetchBtn = consoleMock.buttons.find((b) =>
        nodeText(b.children).includes('获取模型')
      )
      ;(bottomFetchBtn?.onClick as (() => void) | undefined)?.()
      const duringFetchHtml = render()
      const more1 = consoleMock.buttons.find(
        (b) => b['aria-label'] === '更多操作 · 渠道 1'
      )
      expect(more1?.['aria-busy']).toBe(true)
      const saveBtn1WhileFetching = consoleMock.buttons.find(
        (b) => b['aria-label'] === '保存渠道 1'
      )
      expect(saveBtn1WhileFetching?.disabled).toBe(true)
      const menuFetch1 = consoleMock.menuItems.find(
        (m) => m['aria-label'] === '获取渠道 1 模型'
      )
      expect(menuFetch1?.disabled).toBe(true)
      expect(duringFetchHtml).toContain('正在获取渠道 1 模型')

      // Discarding an unsaved draft row opens ConfirmDialog instead of deleting directly
      const menuRemove2 = consoleMock.menuItems.find(
        (m) => m['aria-label'] === '移除未保存渠道 2'
      )
      ;(menuRemove2?.onSelect as (() => void) | undefined)?.()
      const confirmHtml = render()
      expect(confirmHtml).toContain('移除未保存渠道？')
      expect(confirmHtml).toContain('移除未保存地址')
      expect(render()).toContain('aria-label="保存渠道 2"')
      const openDialog =
        consoleMock.confirmDialogs[consoleMock.confirmDialogs.length - 1]
      expect(openDialog?.returnFocusRef).toBeTruthy()
      ;(openDialog?.onOpenChange as ((open: boolean) => void) | undefined)?.(
        false
      )
      expect(render()).not.toContain('移除未保存渠道？')

      // Saved row delete confirm also binds returnFocusRef cleanly on cancel
      const menuDelete1 = consoleMock.menuItems.find(
        (m) => m['aria-label'] === '删除渠道 1'
      )
      ;(menuDelete1?.onSelect as (() => void) | undefined)?.()
      const deleteHtml = render()
      expect(deleteHtml).toContain('删除 API 渠道？')
      const openDeleteDlg =
        consoleMock.confirmDialogs[consoleMock.confirmDialogs.length - 1]
      expect(openDeleteDlg?.returnFocusRef).toBeTruthy()
      ;(openDeleteDlg?.onOpenChange as ((open: boolean) => void) | undefined)?.(
        false
      )
      expect(render()).not.toContain('删除 API 渠道？')

      // Resolve fetchModels first before testing concurrent out-of-order saves
      fetch1.resolve({
        models: [{ id: 'claude-3' }],
        item: { models: [{ name: 'claude-3', alias: 'claude-3' }] },
      } as never)
      await new Promise((r) => setTimeout(r, 10))
      render()

      // Add a 3rd draft to test two new rows saving concurrently out of order
      ;(addBtn?.onClick as (() => void) | undefined)?.()
      render()
      const url2 = consoleMock.inputs.find((i) => i['aria-label'] === '地址 2')
      const key2 = consoleMock.inputs.find((i) => i['aria-label'] === '密钥 2')
      const url3 = consoleMock.inputs.find((i) => i['aria-label'] === '地址 3')
      const key3 = consoleMock.inputs.find((i) => i['aria-label'] === '密钥 3')
      url2?.onChange?.({ target: { value: 'https://a.example' } } as never)
      key2?.onChange?.({ target: { value: 'sk-a' } } as never)
      url3?.onChange?.({ target: { value: 'https://b.example' } } as never)
      key3?.onChange?.({ target: { value: 'sk-b' } } as never)
      render()

      const getSaveBtn = (label: string) =>
        consoleMock.buttons.find((b) => b['aria-label'] === label)
      expect(getSaveBtn('保存渠道 2')?.disabled).toBe(false)
      expect(getSaveBtn('保存渠道 3')?.disabled).toBe(false)
      ;(getSaveBtn('保存渠道 2')?.onClick as (() => void) | undefined)?.()
      render()
      ;(getSaveBtn('保存渠道 3')?.onClick as (() => void) | undefined)?.()
      render()

      // Re-clicking row 2 while in flight must NOT fire a duplicate POST
      ;(getSaveBtn('保存渠道 2')?.onClick as (() => void) | undefined)?.()
      await new Promise((r) => setTimeout(r, 10))
      expect(apiSpy.mock.calls.map(([p, opts]) => [p, opts?.method])).toEqual([
        ['/api/panel/api-endpoints/ep_saved/fetch-models', 'POST'],
        ['/api/panel/api-endpoints', 'POST'],
        ['/api/panel/api-endpoints', 'POST'],
      ])

      expect(getSaveBtn('保存渠道 2')?.disabled).toBe(true)
      expect(getSaveBtn('保存渠道 2')?.['aria-busy']).toBe(true)
      expect(getSaveBtn('保存渠道 3')?.disabled).toBe(true)

      // Out-of-order: B (row 3) resolves FIRST -> A (row 2) must stay locked and busy!
      saveB.resolve({ item: { id: 'ep_b', base_url: 'https://b.example' } })
      await new Promise((r) => setTimeout(r, 10))
      render()
      expect(getSaveBtn('保存渠道 2')?.disabled).toBe(true)
      expect(getSaveBtn('保存渠道 2')?.['aria-busy']).toBe(true)
      ;(getSaveBtn('保存渠道 2')?.onClick as (() => void) | undefined)?.()
      await new Promise((r) => setTimeout(r, 10))
      expect(
        apiSpy.mock.calls.filter(
          ([p, opts]) =>
            p === '/api/panel/api-endpoints' && opts?.method === 'POST'
        )
      ).toHaveLength(2)

      // Now A resolves -> lock clears
      saveA.resolve({ item: { id: 'ep_a', base_url: 'https://a.example' } })
      await new Promise((r) => setTimeout(r, 10))
      render()
      expect(getSaveBtn('保存渠道 2')?.['aria-busy']).toBeUndefined()
    } finally {
      fetch1.resolve({ models: [] })
      saveA.resolve({ item: { id: 'ep_a', base_url: 'https://a.example' } })
      saveB.resolve({ item: { id: 'ep_b', base_url: 'https://b.example' } })
      await new Promise((r) => setTimeout(r, 15))
      consoleMock.apiHandler = undefined
      consoleMock.enabled = false
      consoleMock.values = []
    }
  })
})
