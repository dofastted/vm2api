import {
  createElement,
  type ElementType,
  type FormEvent,
  type InputHTMLAttributes,
} from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { ApiKeyItem, KeyScopeSummary } from '@/types/panel-keys'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ChoiceTiles } from '@/components/choice-tiles'
import { AMOUNT_ERROR, KeyLimitsDialog, parseAmount } from './key-limits-dialog'
import {
  keyDraftOf,
  keyPayload,
  parseModelList,
  type KeyDraft,
} from './key-payload'
import {
  convertedScope,
  keyScopeOf,
  keyScopeView,
  resourceCountText,
  scopeChangeText,
  scopeSentence,
} from './key-scope'
import { keyVmOptions } from './key-vm-selection'

const formMock = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  cursor: 0,
  chooseScope: undefined as undefined | ((mode: string) => void),
  inputs: [] as Array<InputHTMLAttributes<HTMLInputElement>>,
  forms: [] as Array<{ onSubmit?: (e: FormEvent<HTMLFormElement>) => void }>,
}))

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!formMock.enabled) return actual.useState(initial)
      const index = formMock.cursor++
      if (index >= formMock.values.length) {
        formMock.values[index] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        formMock.values[index],
        (next: unknown) => {
          formMock.values[index] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(formMock.values[index])
              : next
        },
      ]
    },
  }
})

vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  const Pass = ({ children }: { children?: React.ReactNode }) =>
    createElement('div', null, children)
  return {
    ...actual,
    Dialog: Pass,
    DialogContent: Pass,
    DialogHeader: Pass,
    DialogTitle: Pass,
    DialogDescription: Pass,
    DialogFooter: Pass,
  }
})

vi.mock('@/components/ui/collapsible', () => {
  const Pass = ({ children }: { children?: React.ReactNode }) =>
    createElement('div', null, children)
  return {
    Collapsible: Pass,
    CollapsibleTrigger: Pass,
    CollapsibleContent: Pass,
  }
})

function captureFormNodes<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (formMock.enabled) {
      if (type === ChoiceTiles) {
        formMock.chooseScope = (
          props as { onChange: (mode: string) => void }
        ).onChange
      } else if (type === 'input') {
        formMock.inputs.push(props as InputHTMLAttributes<HTMLInputElement>)
      } else if (type === 'form') {
        formMock.forms.push(
          props as { onSubmit?: (e: FormEvent<HTMLFormElement>) => void }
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
    jsx: captureFormNodes(actual.jsx),
    jsxs: captureFormNodes(actual.jsxs),
  }
})

vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react/jsx-dev-runtime')>()
  return {
    ...actual,
    jsxDEV: captureFormNodes(actual.jsxDEV),
  }
})

const admin = { isAdmin: true }
const SCOPE_FIELDS = [
  'access_mode',
  'platforms',
  'allowed_pool_ids',
  'default_pool_id',
  'owner_id',
  'category',
  'group_type',
  'permission_tier',
  'pool_binding_mode',
  'vm_pool_id',
  'allowed_vms',
]

function summary(over: Partial<KeyScopeSummary> = {}): KeyScopeSummary {
  return {
    kind: 'new',
    access_mode: 'scoped',
    platforms: ['anthropic'],
    owner_id: null,
    pool_ids: ['p1'],
    pools: [{ id: 'p1', name: '高优池', is_default: false }],
    account_count: 3,
    channel_count: 1,
    conversion: null,
    ...over,
  }
}

function legacy(equivalent: boolean): ApiKeyItem {
  return {
    id: 'k-old',
    name: 'old',
    max_concurrency: 20,
    group_id: 1,
    scope_summary: summary({
      kind: 'legacy',
      access_mode: null,
      platforms: null,
      conversion: {
        access_mode: 'scoped',
        platforms: [],
        allowed_pool_ids: ['p1'],
        default_pool_id: 'p1',
        requires_selection: false,
        equivalent,
        reason: equivalent ? null : 'multiple_pools',
        accounts_added: 0,
        accounts_removed: 0,
        channels_added: 0,
        channels_removed: 0,
      },
    }),
  }
}

describe('API key payload', () => {
  it('pins a single VM without mixing in platform or pool fields', () => {
    const vms = [
      { id: 'vm-a-01', platform: 'anthropic' },
      { id: 'vm-c-02', platform: 'openai', owner_user_id: 'u1' },
      { id: 'other', owner_user_id: 'u2' },
      { id: 'sign-in', credential_mode: 'siwc' },
      { id: 'google', platform: 'google' },
    ]
    expect(keyVmOptions(vms, true, null).map((v) => v.pin)).toEqual([
      { id: 'vm-a-01', group: 'anthropic' },
    ])
    const options = keyVmOptions(vms, true, 'u1')
    expect(options).toHaveLength(1)
    expect(options[0].label).toContain('GPT · vm-c-02')
    const draft: KeyDraft = {
      ...keyDraftOf(),
      name: 'pin',
      vmPins: [options[0].pin],
      scope: {
        access_mode: 'scoped',
        platforms: ['anthropic'],
        allowed_pool_ids: ['old-pool'],
        default_pool_id: 'old-pool',
        owner_id: 'u1',
      },
    }
    expect(keyPayload(draft, admin)).toEqual({
      name: 'pin',
      expires_in_days: 30,
      category: 'oauth',
      group_type: 'openai',
      allowed_vms: ['vm-c-02'],
      owner_id: 'u1',
    })
    expect(() => keyPayload({ ...draft, vmPins: [] }, admin)).toThrow(
      '至少选择一台 VM'
    )
    expect(() =>
      keyPayload(draft, { ...admin, initial: { id: 'existing' } })
    ).toThrow('仅新建')
    expect(keyPayload({ ...draft, vmPins: undefined }, admin)).toMatchObject(
      draft.scope!
    )
  })

  it('creates an all-accounts key and leaves concurrency to the system default', () => {
    const draft = { ...keyDraftOf(), name: ' ops ' }
    expect(keyPayload(draft, admin)).toEqual({
      name: 'ops',
      expires_in_days: 30,
      access_mode: 'all',
      platforms: [],
      allowed_pool_ids: [],
      default_pool_id: null,
      owner_id: null,
    })
    expect(keyPayload({ ...draft, max_concurrency: 0 }, admin)).toHaveProperty(
      'max_concurrency',
      0
    )
  })

  it('adds pools to platforms or to all accounts, and refuses an empty scope', () => {
    const draft: KeyDraft = {
      ...keyDraftOf(),
      name: 'ops',
      scope: {
        access_mode: 'scoped',
        platforms: ['anthropic', 'google'],
        allowed_pool_ids: ['p1', 'p2'],
        default_pool_id: 'p2',
        owner_id: 'u1',
      },
    }
    expect(keyPayload(draft, admin)).toMatchObject(draft.scope!)
    expect(
      keyPayload(
        { ...draft, scope: { ...draft.scope!, access_mode: 'all' } },
        admin
      )
    ).toMatchObject({
      access_mode: 'all',
      platforms: [],
      allowed_pool_ids: ['p1', 'p2'],
    })
    const empty = {
      ...draft,
      scope: { ...draft.scope!, platforms: [], allowed_pool_ids: [] },
    }
    expect(() => keyPayload(empty, admin)).toThrow('平台或分组池')
  })

  it('keeps multiple slots in the legacy scope and rejects mixed platforms', () => {
    const draft: KeyDraft = {
      ...keyDraftOf(),
      name: 'ops',
      vmPins: [
        { id: 'vm-1', group: 'openai' },
        { id: 'vm-1', group: 'openai' },
        { id: 'vm-2', group: 'openai' },
      ],
    }
    const payload = keyPayload(draft, admin)
    expect(payload).toMatchObject({
      category: 'oauth',
      group_type: 'openai',
      allowed_vms: ['vm-1', 'vm-2'],
    })
    expect(payload).not.toHaveProperty('access_mode')
    expect(payload).not.toHaveProperty('platforms')
    expect(payload).not.toHaveProperty('allowed_pool_ids')
    draft.vmPins!.push({ id: 'vm-3', group: 'anthropic' })
    expect(() => keyPayload(draft, admin)).toThrow('同一平台')
  })

  it('drops legacy VM pins from both preview and save when converting a key', () => {
    const initial = { ...legacy(false), allowed_vms: ['vm-openai-1'] }
    const scope = convertedScope(initial)
    expect(scope).not.toHaveProperty('allowed_vms')
    for (const next of [scope, keyDraftOf().scope]) {
      const payload = keyPayload(
        { ...keyDraftOf(initial), scope: next },
        { ...admin, initial }
      )
      expect(payload.access_mode).toBe(next!.access_mode)
      expect(payload).not.toHaveProperty('allowed_vms')
    }
  })

  it('never sends admin-only fields for a normal user', () => {
    const body = keyPayload(
      {
        ...keyDraftOf(),
        name: 'mine',
        group_id: 2,
        device_id_trust: 'untrusted',
      },
      { isAdmin: false }
    )
    for (const field of [
      'allowed_pool_ids',
      'default_pool_id',
      'owner_id',
      'group_id',
      'device_id_trust',
    ])
      expect(body).not.toHaveProperty(field)
  })

  it('edits only what changed, so a legacy key keeps its scope', () => {
    for (const equivalent of [true, false]) {
      const initial = legacy(equivalent)
      const draft = keyDraftOf(initial)
      expect(keyPayload(draft, { isAdmin: true, initial })).toEqual({})
      const body = keyPayload(
        {
          ...draft,
          name: 'renamed',
          quota_usd: 5,
          rate_limit_5h: 1.5,
          expires_in_days: 0,
          group_id: 2,
        },
        { isAdmin: true, initial }
      )
      expect(body).toEqual({
        name: 'renamed',
        quota_usd: 5,
        rate_limit_5h: 1.5,
        expires_at: null,
        group_id: 2,
      })
      for (const field of SCOPE_FIELDS) expect(body).not.toHaveProperty(field)
    }
    // Converting is an explicit choice, and then the whole scope is sent.
    const initial = legacy(false)
    expect(
      keyPayload(
        { ...keyDraftOf(initial), scope: convertedScope(initial) },
        { isAdmin: true, initial }
      )
    ).toMatchObject({ access_mode: 'scoped', allowed_pool_ids: ['p1'] })
  })

  it('opens a user key covering both platforms as all resources and keeps its scope', () => {
    const own = (over: Partial<KeyScopeSummary> = {}): ApiKeyItem => ({
      id: 'k',
      name: 'mine',
      scope_summary: summary({
        platforms: ['openai', 'anthropic'],
        pool_ids: [],
        pools: [],
        ...over,
      }),
    })
    const initial = own()
    const draft = keyDraftOf(initial, false)
    expect(draft.scope).toMatchObject({ access_mode: 'all', platforms: [] })
    expect(
      keyPayload({ ...draft, name: 'renamed' }, { isAdmin: false, initial })
    ).toEqual({ name: 'renamed' })
    // For an admin, all resources also means Google.
    expect(keyDraftOf(initial).scope?.access_mode).toBe('scoped')
    for (const other of [
      own({ platforms: ['openai'] }),
      own({ platforms: ['anthropic', 'openai', 'google'] }),
      own({ pool_ids: ['p1'] }),
    ])
      expect(keyScopeOf(other, false)?.access_mode).toBe('scoped')
  })

  it('checks numbers and the model list', () => {
    const draft = { ...keyDraftOf(), name: 'ops' }
    expect(() => keyPayload({ ...draft, quota_requests: 1.5 }, admin)).toThrow(
      '总请求次数'
    )
    expect(() => keyPayload({ ...draft, quota_usd: -1 }, admin)).toThrow(
      '总金额上限'
    )
    expect(() => keyPayload({ ...draft, name: ' ' }, admin)).toThrow('名称')
    const tooMany = Array.from({ length: 201 }, (_, i) => `m-${i}`).join(',')
    expect(() =>
      keyPayload({ ...draft, allowed_models: tooMany }, admin)
    ).toThrow('最多 200 个')
    expect(
      parseModelList(
        ' claude-sonnet-5, gpt-6-sol，CLAUDE-SONNET-5\nclaude-haiku-4-5  '
      )
    ).toEqual(['claude-sonnet-5', 'gpt-6-sol', 'claude-haiku-4-5'])
    // Emptying the list on edit clears the limit.
    const initial: ApiKeyItem = { ...legacy(true), allowed_models: ['m'] }
    expect(
      keyPayload(
        { ...keyDraftOf(initial), allowed_models: '' },
        { isAdmin: true, initial }
      )
    ).toEqual({ allowed_models: [] })
  })

  it('keeps image keys apart from the resource scope', () => {
    const image: NonNullable<KeyDraft['image']> = {
      key_mode: 'image_only',
      group_id: 1,
      permission_tier: 'platform',
      owner_id: null,
      allowed_models: ['gpt-image-2.6-flare'],
      pool_binding_mode: 'strict_pool',
      allowed_pool_ids: ['a', 'b'],
      default_pool_id: 'a',
      image_billing: { mode: 'per_image', unit_price_usd: 0.1 },
    }
    const draft: KeyDraft = { ...keyDraftOf(), name: 'poster', image }
    const body = keyPayload(draft, admin)
    expect(body).toMatchObject({
      ...image,
      category: 'oauth',
      group_type: 'all',
    })
    // The image endpoint rejects unknown fields.
    for (const field of ['access_mode', 'platforms', 'device_id_trust'])
      expect(body).not.toHaveProperty(field)
    expect(() => keyPayload(draft, { isAdmin: false })).toThrow('管理员')
    const initial: ApiKeyItem = { id: 'k', key_mode: 'image_only' }
    expect(() => keyPayload(draft, { isAdmin: true, initial })).toThrow('版本')
    for (const wrong of [
      { default_pool_id: null },
      { pool_binding_mode: 'all_resources' as const },
    ])
      expect(() =>
        keyPayload({ ...draft, image: { ...image, ...wrong } }, admin)
      ).toThrow('默认池')
    expect(
      keyPayload(
        {
          ...draft,
          image: {
            ...image,
            pool_binding_mode: 'all_resources',
            allowed_pool_ids: [],
            default_pool_id: null,
          },
        },
        admin
      )
    ).toMatchObject({ pool_binding_mode: 'all_resources' })
  })
})

describe('key scope wording', () => {
  it('shows the bound VM and preserves it when changing a limit', () => {
    const initial: ApiKeyItem = {
      id: 'pinned',
      name: 'pin',
      category: 'oauth',
      group_type: 'openai',
      allowed_vms: ['vm-c-02'],
      scope_summary: summary({ kind: 'legacy', pool_ids: [], pools: [] }),
    }
    expect(keyScopeView(initial)).toMatchObject({
      text: 'OpenAI · 1 台 · vm-c-02',
    })
    expect(
      keyScopeView({
        ...initial,
        group_type: 'anthropic',
        allowed_vms: ['vm-a-01'],
      })
    ).toMatchObject({ text: 'Anthropic · 1 台 · vm-a-01' })
    expect(
      keyPayload({ ...keyDraftOf(initial), rpm: 10 }, { ...admin, initial })
    ).toEqual({ rpm: 10 })
  })

  it('shows proven-identical legacy keys in the new style and marks the rest', () => {
    expect(keyScopeView(legacy(true))).toMatchObject({
      kind: 'scope',
      all: false,
      pools: [{ id: 'p1', name: '高优池' }],
      hasChannels: true,
    })
    expect(keyScopeOf(legacy(true))).toMatchObject({ allowed_pool_ids: ['p1'] })
    expect(keyScopeView(legacy(false))).toMatchObject({
      kind: 'legacy',
      text: '多个分组池，平时只用默认池',
    })
    expect(keyScopeOf(legacy(false))).toBeNull()
    // No snapshot: still legacy, with no invented numbers.
    expect(
      keyScopeView({
        id: 'k',
        scope_summary: summary({ kind: 'legacy', conversion: null }),
      })
    ).toMatchObject({ kind: 'legacy', text: '沿用旧规则' })
    // A missing summary is unknown, never "all".
    expect(keyScopeView({ id: 'k' })).toEqual({ kind: 'unknown' })
  })

  it('keeps accounts and channels apart and never turns unknown into zero', () => {
    expect(resourceCountText(3, 1)).toBe('3 个账号、1 个 API 渠道')
    expect(resourceCountText(3, 0)).toBe('3 个账号，没有 API 渠道')
    expect(resourceCountText(null, null)).toBe('数量暂时不可用')
    expect(
      scopeChangeText({
        accounts_added: 2,
        accounts_removed: 0,
        channels_added: 0,
        channels_removed: 1,
      })
    ).toBe('多 2 个账号，少 1 个 API 渠道')
    const scope = {
      access_mode: 'all' as const,
      platforms: [],
      allowed_pool_ids: ['p1'],
      default_pool_id: null,
      owner_id: null,
    }
    const say = (account_count: number | null, channel_count: number | null) =>
      scopeSentence(scope, {
        isAdmin: true,
        poolName: () => '高优池',
        preview: {
          account_count,
          channel_count,
          platforms: {},
          pools: [],
          change: null,
        },
      })
    expect(say(3, 1).text).toBe(
      '能用全部账号，再加上分组池「高优池」里的资源。以后新增的账号也自动可用。现在共 3 个账号、1 个 API 渠道。'
    )
    expect(say(null, null)).toMatchObject({ tone: 'ok' })
    expect(say(null, null).text).toContain('数量暂时不可用')
    expect(say(0, 0)).toMatchObject({ tone: 'warn' })
  })
})

describe('key editor', () => {
  it('sorts healthy accounts first and surfaces status badges and platform lock hint in 指定账号 mode', () => {
    const options = keyVmOptions(
      [
        {
          id: 'vm-empty',
          platform: 'anthropic',
          has_token: false,
          availability_state: 'unavailable',
        },
        {
          id: 'vm-dead',
          platform: 'anthropic',
          has_token: true,
          availability_state: 'unavailable',
        },
        {
          id: 'vm-ok',
          platform: 'anthropic',
          has_token: true,
          availability_state: 'available',
          schedulable: true,
        },
      ],
      false,
      null
    )
    expect(options.map((o) => o.pin.id)).toEqual([
      'vm-ok',
      'vm-dead',
      'vm-empty',
    ])
    expect(options.map((o) => o.statusText)).toEqual([
      null,
      '不可用',
      '未导入凭证',
    ])
  })

  it('requires a visible slot before submitting a VM key', () => {
    const client = new QueryClient()
    const slots = [
      {
        id: 'vm-a-01',
        platform: 'anthropic',
        owner_user_id: 'u1',
        has_token: true,
        availability_state: 'available' as const,
        schedulable: true,
      },
      {
        id: 'vm-c-01',
        platform: 'openai',
        owner_user_id: 'u1',
        has_token: false,
        availability_state: 'unavailable' as const,
      },
    ]
    const submitted: KeyDraft[] = []
    formMock.enabled = true
    formMock.values = []
    try {
      const render = (vms = slots) => {
        formMock.cursor = 0
        formMock.inputs = []
        formMock.forms = []
        return renderToStaticMarkup(
          createElement(
            QueryClientProvider,
            { client },
            createElement(KeyLimitsDialog, {
              open: true,
              startName: 'pin',
              vms,
              vmsReady: true,
              isAdmin: false,
              pending: false,
              onOpenChange: () => {},
              onSubmit: (draft) => submitted.push(draft),
            })
          )
        )
      }
      const submit = () =>
        formMock.forms[0].onSubmit!({ preventDefault() {} } as never)
      const initial = render()
      expect(initial).toContain('指定账号')
      expect(initial).not.toContain('绑定 VM 槽位')
      formMock.chooseScope!('vm')
      const single = render()
      expect(single).toContain('指定账号（已选 0 / 2）')
      expect(single).toContain('未导入凭证')
      expect(single).not.toContain('绑定 VM 槽位')
      submit()
      expect(submitted).toHaveLength(0)
      formMock.inputs.find((i) => i.value === 'vm-a-01')!.onChange!({} as never)
      const selected = render()
      expect(selected).toContain('指定账号（已选 1 / 2）')
      expect(selected).toContain('已限定 Anthropic 平台')
      expect(selected).toContain('仅可使用 Claude')
      render([])
      submit()
      expect(submitted).toHaveLength(0)
      render()
      submit()
      expect(submitted).toHaveLength(1)
      expect(keyPayload(submitted[0], { isAdmin: false })).toEqual({
        name: 'pin',
        expires_in_days: 30,
        category: 'oauth',
        group_type: 'anthropic',
        allowed_vms: ['vm-a-01'],
      })
    } finally {
      formMock.enabled = false
      formMock.values = []
      formMock.chooseScope = undefined
      client.clear()
    }
  })

  it('rejects bad amounts on submit instead of saving them as unlimited', () => {
    expect(parseAmount('')).toBe(0)
    expect(parseAmount('12.5')).toBe(12.5)
    expect(parseAmount('-5')).toBeNull()
    expect(parseAmount('abc')).toBeNull()

    const pooled = legacy(false)
    const own: ApiKeyItem = {
      ...pooled,
      scope_summary: {
        ...pooled.scope_summary!,
        pool_ids: [],
        pools: [],
        conversion: {
          ...pooled.scope_summary!.conversion!,
          platforms: ['anthropic', 'openai'],
          allowed_pool_ids: [],
          default_pool_id: null,
          reason: 'google_included',
        },
      },
    }
    // A pool-bound key's scope belongs to the admin: read-only for its user.
    const readOnly = renderToStaticMarkup(
      createElement(
        QueryClientProvider,
        { client: new QueryClient() },
        createElement(KeyLimitsDialog, {
          open: true,
          onOpenChange: () => {},
          initial: pooled,
          isAdmin: false,
          pending: false,
          onSubmit: () => {},
        })
      )
    )
    expect(readOnly).toContain('范围由管理员设置')
    expect(readOnly).not.toContain('改用新规则')

    for (const initial of [null, own]) {
      formMock.enabled = true
      formMock.values = []
      const submitted: KeyDraft[] = []
      const client = new QueryClient()
      try {
        const render = () => {
          formMock.cursor = 0
          formMock.inputs = []
          formMock.forms = []
          return renderToStaticMarkup(
            createElement(
              QueryClientProvider,
              { client },
              createElement(KeyLimitsDialog, {
                open: true,
                onOpenChange: () => {},
                initial,
                isAdmin: false,
                pending: false,
                onSubmit: (d) => submitted.push(d),
              })
            )
          )
        }
        const input = (suffix: string) =>
          formMock.inputs.find((i) => i.id?.endsWith(`-${suffix}`))
        const type = (suffix: string, value: string) => {
          input(suffix)?.onChange?.({ target: { value } } as never)
          return render()
        }
        const submit = () => {
          formMock.forms[0]?.onSubmit?.({ preventDefault: () => {} } as never)
          return render()
        }

        const html = render()
        expect(html).toContain(initial ? '改用新规则' : '全部可用')
        expect(html).not.toContain('分组池')
        expect(html).not.toContain('计费分组')
        type('name', '')
        expect(submit()).toContain('请填写名称')
        type('name', 'ops')
        type('quota_usd', '-5')
        expect(submit()).toContain(AMOUNT_ERROR)
        expect(input('quota_usd')?.['aria-invalid']).toBe(true)
        expect(submitted).toHaveLength(0)

        type('quota_usd', '12.5')
        submit()
        expect(submitted).toHaveLength(1)
        expect(submitted[0]).toMatchObject({ name: 'ops', quota_usd: 12.5 })
        expect(submitted[0].scope?.access_mode).toBe(
          initial ? undefined : 'all'
        )
      } finally {
        formMock.enabled = false
        formMock.values = []
        client.clear()
      }
    }
  })
})
