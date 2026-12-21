import {
  createElement,
  type ElementType,
  type FormEvent,
  type InputHTMLAttributes,
} from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { KeyLimitsDialog, parseQuotaUsdText } from './key-limits-dialog'
import {
  keyLimitsPayload,
  parseModelList,
  type KeyLimitsDraft,
} from './key-payload'

const formMock = vi.hoisted(() => ({
  enabled: false,
  values: [] as unknown[],
  cursor: 0,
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

function captureFormNodes<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (formMock.enabled) {
      if (type === 'input') {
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

const draft: KeyLimitsDraft = {
  name: ' ops ',
  category: 'api',
  max_concurrency: 4,
  quota_requests: 12,
  quota_usd: 3.5,
  rpm: 60,
  expires_in_days: 30,
  group_type: 'anthropic',
  allowed_vms: ['vm-01', 'vm-01', ' '],
  allowed_models: '',
}

describe('API key limit payload', () => {
  it('isolates image drafts from legacy scope and requires a version for edits', () => {
    const image: KeyLimitsDraft = {
      ...draft,
      vm_pool_id: 'legacy',
      api_endpoint_id: 'api',
      allowed_gemini_envs: ['old'],
      allowed_models: 'text',
      image: {
        key_mode: 'image_only',
        group_id: 1,
        permission_tier: 'platform',
        owner_id: null,
        allowed_models: ['gpt-image-2.6-flare', 'gemini-3.1-flash-image'],
        pool_binding_mode: 'strict_pool',
        allowed_pool_ids: ['a', 'b'],
        default_pool_id: 'a',
        image_billing: { mode: 'per_image', unit_price_usd: 0.1 },
      },
    }
    const body = keyLimitsPayload(image, 'create')
    expect(body).toMatchObject({
      ...image.image,
      category: 'oauth',
      group_type: 'all',
      pool_binding_mode: 'strict_pool',
    })
    for (const field of [
      'vm_pool_id',
      'allowed_vms',
      'api_endpoint_id',
      'allowed_gemini_envs',
      'allowed_endpoints',
    ])
      expect(body).not.toHaveProperty(field)
    expect(() => keyLimitsPayload(image, 'edit')).toThrow('版本')
    expect(() => keyLimitsPayload(image, 'create', { isAdmin: false })).toThrow(
      '管理员'
    )
    const actual = keyLimitsPayload(
      {
        ...image,
        imageVersion: 'v',
        image: { ...image.image!, image_billing: { mode: 'actual' } },
      },
      'edit'
    )
    expect(actual.image_billing).toEqual({ mode: 'actual' })
    expect(actual).not.toHaveProperty('imageVersion')
    expect(
      keyLimitsPayload({ ...draft, category: 'oauth' }, 'create')
    ).not.toHaveProperty('image_billing')
  })
  it('binds all available resources without pools and rejects mixed bindings', () => {
    const image: KeyLimitsDraft = {
      ...draft,
      image: {
        key_mode: 'image_only',
        group_id: 1,
        permission_tier: 'platform',
        owner_id: null,
        pool_binding_mode: 'all_resources',
        allowed_pool_ids: [],
        default_pool_id: null,
        allowed_models: ['gpt-image-2.6-flare'],
        image_billing: { mode: 'per_image' },
      },
    }
    expect(keyLimitsPayload(image, 'create')).toMatchObject({
      pool_binding_mode: 'all_resources',
      default_pool_id: null,
      allowed_pool_ids: [],
    })
    for (const pools of [
      { allowed_pool_ids: ['a'], default_pool_id: null },
      { allowed_pool_ids: [], default_pool_id: 'a' },
    ])
      expect(() =>
        keyLimitsPayload(
          { ...image, image: { ...image.image!, ...pools } },
          'create'
        )
      ).toThrow('默认池')
    expect(() =>
      keyLimitsPayload(
        {
          ...image,
          image: { ...image.image!, pool_binding_mode: 'strict_pool' },
        },
        'create'
      )
    ).toThrow('默认池')
  })
  it('saves Gemini as admin-only OAuth without a VM scope', () => {
    const gemini = {
      ...draft,
      category: 'oauth',
      group_type: 'gemini',
      vm_pool_id: '',
    } as const
    for (const mode of ['create', 'edit'] as const) {
      expect(keyLimitsPayload(gemini, mode)).toMatchObject({
        group_type: 'gemini',
        category: 'oauth',
        allowed_vms: [],
        pool_binding_mode: 'legacy_scope',
        default_pool_id: null,
        allowed_pool_ids: [],
        vm_pool_id: null,
      })
    }
    expect(() =>
      keyLimitsPayload(gemini, 'create', { isAdmin: false })
    ).toThrow('只允许管理员')
    expect(() =>
      keyLimitsPayload({ ...gemini, category: 'api' }, 'create')
    ).toThrow('宿主机 OAuth')
  })

  it('keeps request and USD quotas separate and strips VM pins for api-only keys', () => {
    expect(keyLimitsPayload(draft, 'create')).toEqual({
      name: 'ops',
      category: 'api',
      max_concurrency: 4,
      quota_requests: 12,
      quota_usd: 3.5,
      rpm: 60,
      expires_in_days: 30,
      group_type: 'anthropic',
      allowed_vms: [],
      allowed_models: [],
    })
    expect(
      keyLimitsPayload({ ...draft, category: 'oauth' }, 'create')
    ).toMatchObject({
      category: 'oauth',
      group_type: 'anthropic',
      allowed_vms: ['vm-01'],
    })
  })

  it('splits allowed models on commas, spaces and new lines, deduping by case', () => {
    expect(
      parseModelList(
        ' claude-sonnet-5, gpt-6-sol，CLAUDE-SONNET-5\nclaude-haiku-4-5  '
      )
    ).toEqual(['claude-sonnet-5', 'gpt-6-sol', 'claude-haiku-4-5'])
    expect(parseModelList(' ,  ')).toEqual([])
  })

  it('sends allowed models on create and edit; empty clears the limit', () => {
    const limited = { ...draft, allowed_models: 'claude-sonnet-5, gpt-6-sol' }
    for (const mode of ['create', 'edit'] as const) {
      expect(keyLimitsPayload(limited, mode).allowed_models).toEqual([
        'claude-sonnet-5',
        'gpt-6-sol',
      ])
      expect(
        keyLimitsPayload(limited, mode, { isAdmin: false }).allowed_models
      ).toEqual(['claude-sonnet-5', 'gpt-6-sol'])
    }
    expect(keyLimitsPayload(draft, 'edit').allowed_models).toEqual([])
    const tooMany = Array.from({ length: 201 }, (_, i) => `m-${i}`).join(',')
    expect(() =>
      keyLimitsPayload({ ...draft, allowed_models: tooMany }, 'create')
    ).toThrow('最多 200 个')
  })

  it('sends category and permission fields only for admins and strips cross-platform dirty pins', () => {
    const adminPayload = keyLimitsPayload(
      {
        ...draft,
        category: 'all',
        group_type: 'all',
        permission_tier: 'tenant',
        owner_id: 'u_alice',
        allowed_endpoints: ['ep_1', 'ep_1', ' ep_2 '],
        allowed_gemini_envs: ['gem_1', ' '],
      },
      'create',
      { isAdmin: true }
    )
    expect(adminPayload).toMatchObject({
      category: 'all',
      permission_tier: 'tenant',
      owner_id: 'u_alice',
      allowed_endpoints: ['ep_1', 'ep_2'],
      allowed_gemini_envs: ['gem_1'],
    })

    // Cross-platform dirty pins are stripped cleanly:
    // - oauth + openai drops allowed_endpoints & allowed_gemini_envs
    // - api drops allowed_vms & allowed_gemini_envs
    // - resource + all preserves allowed_vms
    expect(
      keyLimitsPayload(
        {
          ...draft,
          category: 'oauth',
          group_type: 'openai',
          allowed_vms: ['vm-codex-1'],
          allowed_endpoints: ['ep_1'],
          allowed_gemini_envs: ['gem_1'],
        },
        'create',
        { isAdmin: true }
      )
    ).toMatchObject({
      category: 'oauth',
      group_type: 'openai',
      allowed_vms: ['vm-codex-1'],
      allowed_endpoints: [],
      allowed_gemini_envs: [],
    })
    expect(
      keyLimitsPayload(
        {
          ...draft,
          category: 'api',
          group_type: 'openai',
          allowed_vms: ['vm-codex-1'],
          allowed_gemini_envs: ['gem_1'],
        },
        'create',
        { isAdmin: true }
      )
    ).toMatchObject({
      category: 'api',
      allowed_vms: [],
      allowed_gemini_envs: [],
    })
    expect(
      keyLimitsPayload(
        {
          ...draft,
          category: 'oauth',
          permission_tier: 'resource',
          group_type: 'all',
          allowed_vms: ['vm-claude-1', 'vm-codex-1'],
        },
        'create',
        { isAdmin: true }
      )
    ).toMatchObject({
      permission_tier: 'resource',
      group_type: 'all',
      allowed_vms: ['vm-claude-1', 'vm-codex-1'],
    })

    const nonAdmin = keyLimitsPayload(
      {
        ...draft,
        permission_tier: 'tenant',
        owner_id: 'u_alice',
        allowed_endpoints: ['ep_1'],
        allowed_gemini_envs: ['gem_1'],
      },
      'create',
      { isAdmin: false }
    )
    expect(nonAdmin).not.toHaveProperty('category')
    expect(nonAdmin).not.toHaveProperty('permission_tier')
    expect(nonAdmin).not.toHaveProperty('owner_id')
    expect(nonAdmin).not.toHaveProperty('allowed_endpoints')
    expect(nonAdmin).not.toHaveProperty('allowed_gemini_envs')
  })

  it('sends device_id_trust (relay key) only for admins', () => {
    expect(
      keyLimitsPayload({ ...draft, device_id_trust: 'untrusted' }, 'edit', {
        isAdmin: true,
      })
    ).toMatchObject({ device_id_trust: 'untrusted' })
    expect(
      keyLimitsPayload({ ...draft, device_id_trust: 'trusted' }, 'create', {
        isAdmin: true,
      })
    ).toMatchObject({ device_id_trust: 'trusted' })
    expect(
      keyLimitsPayload(draft, 'edit', { isAdmin: true })
    ).not.toHaveProperty('device_id_trust')
    expect(
      keyLimitsPayload({ ...draft, device_id_trust: 'untrusted' }, 'edit', {
        isAdmin: false,
      })
    ).not.toHaveProperty('device_id_trust')
  })

  it('omits create-only fields from edits and rejects invalid quotas', () => {
    expect(keyLimitsPayload(draft, 'edit')).not.toHaveProperty('name')
    expect(keyLimitsPayload(draft, 'edit')).not.toHaveProperty(
      'expires_in_days'
    )
    expect(() =>
      keyLimitsPayload({ ...draft, quota_requests: 1.5 }, 'create')
    ).toThrow('请求额度')
    expect(() =>
      keyLimitsPayload({ ...draft, quota_usd: -1 }, 'create')
    ).toThrow('USD 额度')
    expect(
      keyLimitsPayload(
        { ...draft, group_type: 'all', allowed_vms: ['vm-01'] },
        'create'
      )
    ).toMatchObject({
      group_type: 'all',
      allowed_vms: [],
    })
    expect(() =>
      keyLimitsPayload(
        { ...draft, category: 'oauth', allowed_vms: [] },
        'create'
      )
    ).toThrow('至少选择一台 VM')
    expect(
      keyLimitsPayload(
        { ...draft, category: 'api', group_type: 'openai', allowed_vms: [] },
        'create'
      )
    ).toMatchObject({
      category: 'api',
      group_type: 'openai',
      allowed_vms: [],
    })
    expect(
      keyLimitsPayload(
        {
          ...draft,
          category: 'all',
          api_endpoint_id: 'ep_tenant',
          group_type: 'anthropic',
          allowed_vms: [],
        },
        'edit'
      )
    ).toMatchObject({
      category: 'all',
      api_endpoint_id: 'ep_tenant',
      group_type: 'anthropic',
      allowed_vms: [],
    })
    expect(
      keyLimitsPayload(
        {
          ...draft,
          category: 'oauth',
          permission_tier: 'tenant',
          owner_id: 'u_alice',
          group_type: 'anthropic',
          allowed_vms: [],
        },
        'edit'
      )
    ).toMatchObject({
      category: 'oauth',
      permission_tier: 'tenant',
      owner_id: 'u_alice',
      group_type: 'anthropic',
      allowed_vms: [],
    })
  })

  it('handles strict_pool & legacy_scope bindings for admin and strips pool fields for non-admin', () => {
    const strictDraft: KeyLimitsDraft = {
      ...draft,
      category: 'oauth',
      group_type: 'all',
      pool_binding_mode: 'strict_pool',
      default_pool_id: 'pool_12345678',
      allowed_pool_ids: ['pool_87654321'],
    }

    const adminCreate = keyLimitsPayload(strictDraft, 'create', {
      isAdmin: true,
    })
    expect(adminCreate).toMatchObject({
      pool_binding_mode: 'strict_pool',
      default_pool_id: 'pool_12345678',
      allowed_pool_ids: ['pool_12345678', 'pool_87654321'],
      vm_pool_id: 'pool_12345678',
      group_type: 'all',
      allowed_vms: [],
    })

    // Empty strict_pool fails closed
    expect(() =>
      keyLimitsPayload(
        {
          ...strictDraft,
          default_pool_id: '',
          allowed_pool_ids: [],
        },
        'create',
        { isAdmin: true }
      )
    ).toThrow('至少选择一个分组池')

    // Legacy mode with cleared pool resets pool fields to null / []
    const adminLegacy = keyLimitsPayload(
      {
        ...draft,
        group_type: 'all',
        pool_binding_mode: 'legacy_scope',
        default_pool_id: '',
        allowed_pool_ids: [],
      },
      'edit',
      { isAdmin: true }
    )
    expect(adminLegacy).toMatchObject({
      pool_binding_mode: 'legacy_scope',
      default_pool_id: null,
      allowed_pool_ids: [],
      vm_pool_id: null,
    })

    // Non-admin payload never carries pool fields
    for (const mode of ['create', 'edit'] as const) {
      const tenant = keyLimitsPayload(strictDraft, mode, { isAdmin: false })
      expect(tenant).not.toHaveProperty('pool_binding_mode')
      expect(tenant).not.toHaveProperty('default_pool_id')
      expect(tenant).not.toHaveProperty('allowed_pool_ids')
      expect(tenant).not.toHaveProperty('vm_pool_id')
      expect(tenant.group_type).toBe('all')
    }

    // Legacy scope combined with an explicitly selected pool must not fail VM guard
    const legacyWithPool = keyLimitsPayload(
      {
        ...draft,
        category: 'oauth',
        group_type: 'anthropic',
        allowed_vms: [],
        pool_binding_mode: 'legacy_scope',
        default_pool_id: 'my-custom-pool',
        allowed_pool_ids: ['my-custom-pool'],
      },
      'create',
      { isAdmin: true }
    )
    expect(legacyWithPool).toMatchObject({
      pool_binding_mode: 'legacy_scope',
      default_pool_id: 'my-custom-pool',
      allowed_pool_ids: ['my-custom-pool'],
      group_type: 'anthropic',
    })
  })

  it('rejects negative and invalid USD quotas on blur and both click and Enter submit in create and edit modes', () => {
    expect(parseQuotaUsdText('-5')).toEqual({
      ok: false,
      message: 'USD 额度必须是 ≥ 0 的数字',
    })
    expect(parseQuotaUsdText('', true)).toEqual({
      ok: false,
      message: 'USD 额度必须是 ≥ 0 的数字',
    })
    expect(parseQuotaUsdText('')).toEqual({
      ok: false,
      message: '请填写 USD 额度',
    })
    expect(parseQuotaUsdText('   ')).toEqual({
      ok: false,
      message: '请填写 USD 额度',
    })
    expect(parseQuotaUsdText('0')).toEqual({
      ok: true,
      value: 0,
      formatted: '0',
    })

    for (const mode of ['create', 'edit'] as const) {
      formMock.enabled = true
      formMock.values = []
      const submitted: KeyLimitsDraft[] = []
      try {
        const render = () => {
          formMock.cursor = 0
          formMock.inputs = []
          formMock.forms = []
          return renderToStaticMarkup(
            createElement(KeyLimitsDialog, {
              mode,
              open: true,
              onOpenChange: () => {},
              initial:
                mode === 'edit'
                  ? ({
                      id: 'key_1',
                      name: 'ops',
                      category: 'oauth',
                      quota_usd: 10,
                    } as never)
                  : undefined,
              pending: false,
              onSubmit: (d) => submitted.push(d),
            })
          )
        }

        render()
        if (mode === 'create') {
          const nameInput = formMock.inputs.find(
            (i) => i.placeholder === 'client-a'
          )
          nameInput?.onChange?.({ target: { value: 'ops-key' } } as never)
          render()
        }

        const usdInput = () => formMock.inputs.find((i) => i.type === 'number')
        usdInput()?.onChange?.({
          target: { value: '-5' },
          currentTarget: { validity: { badInput: false } },
        } as never)
        render()

        // Clicking submit first blurs the USD input: negative value must NOT be overwritten to 0
        usdInput()?.onBlur?.({
          currentTarget: { validity: { badInput: false } },
        } as never)
        const afterBlurHtml = render()
        expect(usdInput()?.value).toBe('-5')
        expect(usdInput()?.['aria-invalid']).toBe(true)
        expect(afterBlurHtml).toContain('USD 额度必须是 ≥ 0 的数字')
        expect(afterBlurHtml).toContain('填 0 表示不限制')

        // Clearing the USD input must retain empty string + error on change/blur and block submit
        usdInput()?.onChange?.({
          target: { value: '' },
          currentTarget: { validity: { badInput: false } },
        } as never)
        render()
        usdInput()?.onBlur?.({
          currentTarget: { validity: { badInput: false } },
        } as never)
        const emptyHtml = render()
        expect(usdInput()?.value).toBe('')
        expect(usdInput()?.['aria-invalid']).toBe(true)
        expect(emptyHtml).toContain('请填写 USD 额度')

        // Both Enter submit and button-click submit block empty/invalid submission
        formMock.forms[0]?.onSubmit?.({
          preventDefault: () => {},
        } as never)
        expect(submitted).toHaveLength(0)

        // Fixing to a valid non-negative number allows submit with that exact value
        usdInput()?.onChange?.({
          target: { value: '12.5' },
          currentTarget: { validity: { badInput: false } },
        } as never)
        render()
        formMock.forms[0]?.onSubmit?.({
          preventDefault: () => {},
        } as never)
        expect(submitted).toHaveLength(1)
        expect(submitted[0]?.quota_usd).toBe(12.5)
      } finally {
        formMock.enabled = false
        formMock.values = []
      }
    }
  })
})
