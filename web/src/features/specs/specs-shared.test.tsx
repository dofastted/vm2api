import type { ElementType } from 'react'
import type * as JsxDevRuntime from 'react/jsx-dev-runtime'
import type * as JsxRuntime from 'react/jsx-runtime'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type {
  ComputerDatabaseReport,
  CreateOptionDatabase,
  SharedDatabase,
} from '@/types/panel-computer-specs'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { meQueryOptions } from '@/features/auth/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import {
  ReportView,
  rejectionText,
  validateDatabaseImport,
} from './computer-database-import'
import { ComputerDatabaseManager } from './computer-database-manager'
import {
  canImportDatabase,
  claudeComputerFields,
  computerSourceBlockedReason,
  createLocaleField,
  databaseImportBody,
  importPreviewKey,
  previewStillCurrent,
  emptySpecDraft,
  specDraftErrors,
  specPayload,
  specPreviewRows,
  type SpecDraft,
} from './custom-spec-model'
import DatabaseClearMenu from './database-clear-menu'
import { SpecsPage } from './index'
import { customSpecsQueryOptions, sharedDatabaseQueryOptions } from './queries'

const specsHookState = vi.hoisted(() => ({
  active: false,
  values: [] as unknown[],
  refs: [] as Array<{ current: unknown }>,
  cursor: 0,
  refCursor: 0,
  clearMenuProps: undefined as Record<string, unknown> | undefined,
  confirmProps: undefined as Record<string, unknown> | undefined,
}))

function captureSpecsControls<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (specsHookState.active && props && typeof props === 'object') {
      const record = props as Record<string, unknown>
      if (typeof record.onClear === 'function' && 'secondaryKind' in record) {
        specsHookState.clearMenuProps = record
      }
      if ('handleConfirm' in record && 'confirmText' in record) {
        specsHookState.confirmProps = record
      }
    }
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxRuntime>()
  return {
    ...actual,
    jsx: captureSpecsControls(actual.jsx),
    jsxs: captureSpecsControls(actual.jsxs),
  }
})
vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxDevRuntime>()
  return { ...actual, jsxDEV: captureSpecsControls(actual.jsxDEV) }
})

vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!specsHookState.active) return actual.useState(initial)
      const idx = specsHookState.cursor++
      if (idx >= specsHookState.values.length) {
        specsHookState.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      }
      return [
        specsHookState.values[idx],
        (next: unknown) => {
          specsHookState.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(specsHookState.values[idx])
              : next
        },
      ]
    },
    useRef: (initial: unknown) => {
      if (!specsHookState.active) return actual.useRef(initial)
      const idx = specsHookState.refCursor++
      specsHookState.refs[idx] ??= { current: initial }
      return specsHookState.refs[idx]
    },
  }
})

const apiMock = vi.hoisted(() => vi.fn())
vi.mock('@/lib/api', async (orig) => ({
  ...(await orig<typeof import('@/lib/api')>()),
  api: apiMock,
}))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children: unknown }) => children,
}))

const DB: SharedDatabase = {
  id: 'shared',
  name: '共享真机数据库',
  entries: 3,
  limit: 400,
  kinds: ['pc'],
  distribution: { macos: 0, pc: 3 },
  stripped_fields: { serial_number: 2 },
  updated_at: '2026-12-18T05:00:00.000Z',
  updated_by: 'u-a',
  items: [],
}

function render(role: 'admin' | 'user' | 'super') {
  const qc = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  qc.setQueryData(meQueryOptions().queryKey, { user: 'bob', role })
  qc.setQueryData(customSpecsQueryOptions().queryKey, [
    {
      id: 'cs_0123456789abcdef',
      name: 'Alice 的 Air',
      os: 'macos',
      hardware: {
        model_identifier: 'Mac14,2',
        chip_brand: 'Apple M2',
        ram_gb: 16,
      },
      preset: {},
      created_at: '2026-12-18T05:00:00.000Z',
      created_by: 'u-a',
      updated_at: '2026-12-18T05:00:00.000Z',
      updated_by: 'u-a',
    },
  ])
  qc.setQueryData(sharedDatabaseQueryOptions().queryKey, DB)
  qc.setQueryData(vmCreateOptionsQueryOptions().queryKey, {
    vm: {},
    kvm: { ok: true, accel: 'kvm', error: null },
    crag_supported: true,
  })
  if (role === 'admin')
    qc.setQueryData(routingQueryOptions().queryKey, { vm: {} })
  const html = renderToStaticMarkup(
    <QueryClientProvider client={qc}>
      <SpecsPage />
    </QueryClientProvider>
  )
  return { html, qc }
}

describe('SpecsPage by role (shared store)', () => {
  beforeEach(() => apiMock.mockReset())

  it.each(['user', 'super'] as const)(
    '%s sees and edits the shared sections without touching /routing',
    (role) => {
      const { html, qc } = render(role)
      expect(html).toContain('自定义规格（全员共享）')
      expect(html).toContain('共享真机数据库')
      expect(html).toContain('Alice 的 Air')
      expect(html).toContain('共 3 条模板')
      // Everyone may change the shared items: no read-only markers, no share toggle.
      expect(html).toContain('编辑')
      expect(html).not.toContain('只读')
      expect(html).not.toContain('共享给所有用户')
      // The admin-only defaults form is neither rendered nor queried.
      expect(html).not.toContain('默认形态')
      expect(qc.getQueryCache().find({ queryKey: ['panel', 'routing'] })).toBe(
        undefined
      )
      expect(apiMock).not.toHaveBeenCalledWith(
        '/api/panel/routing',
        expect.anything()
      )
      expect(apiMock.mock.calls.map((c) => c[0])).not.toContain(
        '/api/panel/routing'
      )
    }
  )

  it('admin gets the global defaults plus the same shared sections', () => {
    const { html } = render('admin')
    expect(html).toContain('默认形态')
    expect(html).toContain('自定义规格（全员共享）')
    expect(html).toContain('共享真机数据库')
  })
})

const macDraft = (patch: Partial<SpecDraft['hardware']> = {}): SpecDraft => ({
  ...emptySpecDraft('macos'),
  name: 'Air',
  hardware: {
    model_identifier: 'Mac14,2',
    model_name: 'MacBook Air',
    arch: 'arm64',
    chip_brand: 'Apple M2',
    cores_total: '8',
    cores_perf: '4',
    cores_eff: '4',
    ram_gb: '16',
    ...patch,
  },
})

describe('manual spec validation', () => {
  it('accepts a complete Mac and builds a whitelist payload', () => {
    const d = { ...macDraft(), macOui: '3C:22:FB', timezone: 'Asia/Tokyo' }
    expect(specDraftErrors(d)).toEqual({})
    expect(specPayload(d)).toEqual({
      name: 'Air',
      os: 'macos',
      hardware: {
        model_identifier: 'Mac14,2',
        model_name: 'MacBook Air',
        arch: 'arm64',
        chip_brand: 'Apple M2',
        cores_total: 8,
        cores_perf: 4,
        cores_eff: 4,
        ram_gb: 16,
      },
      preset: { timezone: 'Asia/Tokyo' },
      mac_oui: '3C:22:FB',
    })
    expect('shared' in specPayload(d)).toBe(false)
  })

  it('flags the same bounds kin-computer enforces', () => {
    expect(specDraftErrors(macDraft({ cores_eff: '3' }))).toHaveProperty(
      'hardware.cores_perf'
    )
    expect(
      specDraftErrors(macDraft({ chip_brand: 'Intel i7' }))
    ).toHaveProperty('hardware.chip_brand')
    expect(specDraftErrors(macDraft({ ram_gb: '4' }))).toHaveProperty(
      'hardware.ram_gb'
    )
    expect(
      specDraftErrors(macDraft({ ssd_model: 'Samsung 990' }))
    ).toHaveProperty('hardware.ssd_model')
    expect(
      specDraftErrors(macDraft({ model_identifier: 'Air' }))
    ).toHaveProperty('hardware.model_identifier')
    expect(
      specDraftErrors({ ...macDraft(), macOui: '01:00:5e' })
    ).toHaveProperty('mac_oui')
    const pc: SpecDraft = { ...emptySpecDraft('windows'), name: 'Dell' }
    expect(Object.keys(specDraftErrors(pc))).toEqual(
      expect.arrayContaining([
        'hardware.manufacturer',
        'hardware.product_name',
        'hardware.cpu_model',
        'hardware.ram_gb',
      ])
    )
  })

  it('previews per-slot identifiers as derived, never filled', () => {
    const rows = specPreviewRows(macDraft())
    const derived = rows.filter((r) => r.derived).map((r) => r.key)
    expect(derived.join(' ')).toMatch(/serial/)
    expect(derived.join(' ')).toMatch(/uuid/i)
    expect(derived.join(' ')).toMatch(/mac/)
    expect(new Set(rows.map((r) => r.file))).toEqual(
      new Set([
        'identity.json',
        'slot-hardware-manifest.json',
        '10-slot-preset.json',
      ])
    )
  })
})

describe('shared database dry run and import', () => {
  const report: ComputerDatabaseReport = {
    valid: true,
    total: 4,
    entries: 3,
    kinds: ['macos', 'pc'],
    distribution: { macos: 1, pc: 2 },
    stripped_fields: { serial_number: 2, en0_mac: 1 },
    ignored_fields: { vendor_note: 1 },
    warnings: [],
    errors: [{ index: 3, message: 'profiles[3] 无法识别' }],
  }

  it('shows counts, OS distribution, stripped identifiers and errors', () => {
    const html = renderToStaticMarkup(<ReportView report={report} />)
    expect(html).toContain('有效模板 <strong>3</strong> / 4 条')
    expect(html).toContain('macOS 1 · PC 2')
    expect(html).toContain('已自动剥离 3 个个人设备标识')
    expect(html).toContain('vendor_note')
    expect(html).toContain('profiles[3] 无法识别')
  })

  it('only a clean, non-empty report can be imported; body is content + mode', () => {
    expect(canImportDatabase(null)).toBe(false)
    expect(canImportDatabase({ ...report, valid: false })).toBe(false)
    expect(canImportDatabase({ ...report, entries: 0 })).toBe(false)
    expect(canImportDatabase(report)).toBe(true)
    expect(databaseImportBody({ content: '[]', mode: 'replace' })).toEqual({
      content: '[]',
      mode: 'replace',
    })
  })

  it.each(['append', 'replace'] as const)(
    '「校验并预览」sends the chosen mode (%s) with the content',
    async (mode) => {
      apiMock.mockReset()
      apiMock.mockResolvedValueOnce(report)
      await expect(
        validateDatabaseImport({ content: '[{"a":1}]', mode })
      ).resolves.toBe(report)
      expect(apiMock).toHaveBeenCalledTimes(1)
      const [url, init] = apiMock.mock.calls[0]
      expect(url).toBe('/api/panel/computer-databases/validate')
      expect(init.method).toBe('POST')
      expect(JSON.parse(init.body)).toEqual({ content: '[{"a":1}]', mode })
    }
  )

  it('a secret refusal names the path, never the value', async () => {
    const { ApiError } = await import('@/lib/api')
    const e = new ApiError('检测到疑似密钥或凭证，整批已拒收且未保存。', 400, {
      code: 'secret_detected',
      details: { path: 'line 2.password' },
    })
    expect(rejectionText(e)).toBe(
      '检测到疑似密钥或凭证，整批已拒收且未保存。（位置：line 2.password）'
    )
  })
})

describe('create form source selection', () => {
  const db: CreateOptionDatabase = {
    id: 'shared',
    name: '共享真机数据库',
    entries: 3,
    kinds: ['pc'],
    distribution: { macos: 0, pc: 3 },
  }
  const specs = [
    { id: 'cs_0123456789abcdef', name: 'Dell', os: 'windows' as const },
  ]

  it('builtin sends exactly the old fields', () => {
    expect(
      claudeComputerFields({
        dataplane: 'wrap',
        computerOs: 'macos',
        source: 'builtin',
        specId: 'cs_0123456789abcdef',
        specs,
      })
    ).toEqual({ dataplane: 'wrap', computer_os: 'macos' })
  })

  it('shared database sources need no database id', () => {
    for (const source of ['user_db', 'merged_prefer_user'] as const) {
      expect(
        claudeComputerFields({
          dataplane: 'wrap',
          computerOs: 'linux',
          source,
          specId: '',
          specs,
        })
      ).toEqual({
        dataplane: 'wrap',
        computer_os: 'linux',
        computer_source: source,
      })
    }
  })

  it('custom_spec sends the spec id and takes its system', () => {
    expect(
      claudeComputerFields({
        dataplane: 'wrap',
        computerOs: 'macos',
        source: 'custom_spec',
        specId: 'cs_0123456789abcdef',
        specs,
      })
    ).toEqual({
      dataplane: 'wrap',
      computer_os: 'windows',
      computer_source: 'custom_spec',
      computer_spec_id: 'cs_0123456789abcdef',
    })
  })

  it('blocks only what the backend would refuse', () => {
    const base = { specId: '', specs, database: db }
    expect(
      computerSourceBlockedReason({
        ...base,
        source: 'user_db',
        computerOs: 'macos',
      })
    ).toMatch(/macOS/)
    expect(
      computerSourceBlockedReason({
        ...base,
        source: 'user_db',
        computerOs: 'linux',
      })
    ).toBeNull()
    // merged falls back to the bundled pool when the shared database has nothing.
    expect(
      computerSourceBlockedReason({
        ...base,
        source: 'merged_prefer_user',
        computerOs: 'macos',
      })
    ).toBeNull()
    expect(
      computerSourceBlockedReason({
        ...base,
        source: 'custom_spec',
        computerOs: 'macos',
      })
    ).toBe('请选择一个自定义规格')
    expect(
      computerSourceBlockedReason({
        ...base,
        specs: [],
        source: 'custom_spec',
        computerOs: 'macos',
      })
    ).toMatch(/规格」页/)
  })
})

describe('Codex round 1 P2-2: form rules match the backend', () => {
  it('x64 chips must name an Intel Core iN / Xeon W part', () => {
    const x64 = {
      arch: 'x64',
      model_identifier: 'MacBookPro16,1',
      model_name: 'MacBook Pro',
      cores_total: '8',
      cores_perf: '8',
      cores_eff: '0',
    }
    expect(
      specDraftErrors(macDraft({ ...x64, chip_brand: 'Intel Core i9' }))
    ).toHaveProperty('hardware.chip_brand')
    expect(
      specDraftErrors(
        macDraft({
          ...x64,
          chip_brand: 'Intel(R) Core(TM) i9-9880H CPU @ 2.30GHz',
        })
      )
    ).not.toHaveProperty('hardware.chip_brand')
  })

  it('a macOS version outside the bundled pool needs a matching build', () => {
    expect(specDraftErrors(macDraft({ macos_version: '15.6' }))).toHaveProperty(
      'hardware.macos_build'
    )
    expect(
      specDraftErrors(macDraft({ macos_version: '15.6', macos_build: '23G84' }))
    ).toHaveProperty('hardware.macos_build')
    expect(
      specDraftErrors(
        macDraft({ macos_version: '13.6', macos_build: '22G120' })
      )
    ).toHaveProperty('hardware.macos_version')
    expect(
      specDraftErrors(macDraft({ macos_version: '15.6', macos_build: '24G84' }))
    ).toEqual({})
    // A bundled release keeps its own build.
    expect(specDraftErrors(macDraft({ macos_version: '15.7.3' }))).toEqual({})
    expect(
      specDraftErrors(
        macDraft({ macos_version: '15.7.3', macos_build: '24G84' })
      )
    ).toHaveProperty('hardware.macos_build')
  })

  it('PC threads alone are checked against the 6-core default', () => {
    const pc: SpecDraft = {
      ...emptySpecDraft('linux'),
      name: 'Box',
      hardware: {
        manufacturer: 'Dell Inc.',
        product_name: 'OptiPlex 7090',
        cpu_model: 'Intel(R) Core(TM) i7-10700 CPU @ 2.90GHz',
        ram_gb: '16',
        threads: '4',
      },
    }
    expect(specDraftErrors(pc)).toHaveProperty('hardware.threads')
    expect(
      specDraftErrors({ ...pc, hardware: { ...pc.hardware, threads: '6' } })
    ).not.toHaveProperty('hardware.threads')
    expect(
      specDraftErrors({
        ...pc,
        hardware: { ...pc.hardware, threads: '4', cores: '4' },
      })
    ).not.toHaveProperty('hardware.threads')
  })
})

describe('Codex round 1 P2-4: the spec preset is not overridden by defaults', () => {
  it('a custom spec without a picked locale leaves it to the preset', () => {
    expect(
      createLocaleField({
        source: 'custom_spec',
        localeOverride: null,
        locale: 'en_US.UTF-8',
      })
    ).toEqual({})
    expect(
      createLocaleField({
        source: 'custom_spec',
        localeOverride: 'ja_JP.UTF-8',
        locale: 'ja_JP.UTF-8',
      })
    ).toEqual({ locale: 'ja_JP.UTF-8' })
    // builtin / database sources: exactly as before.
    for (const source of ['builtin', 'user_db'] as const) {
      expect(
        createLocaleField({
          source,
          localeOverride: null,
          locale: 'zh_CN.UTF-8',
        })
      ).toEqual({ locale: 'zh_CN.UTF-8' })
    }
  })
})

describe('Codex round 1 P2-8: a dry run only counts for what it checked', () => {
  it('a stale or out-of-order preview cannot be confirmed', () => {
    const key = importPreviewKey('[{"a":1}]', 'append')
    expect(importPreviewKey('[{"a":1}]', 'append')).toBe(key)
    expect(importPreviewKey('[{"a":2}]', 'append')).not.toBe(key)
    expect(importPreviewKey('[{"a":1}]', 'replace')).not.toBe(key)
    // A response answers the request it was sent for, and only the newest one counts.
    expect(
      previewStillCurrent({ requestId: 2, latestId: 2, key, currentKey: key })
    ).toBe(true)
    expect(
      previewStillCurrent({ requestId: 1, latestId: 2, key, currentKey: key })
    ).toBe(false)
    expect(
      previewStillCurrent({
        requestId: 2,
        latestId: 2,
        key,
        currentKey: importPreviewKey('[{"a":1}]', 'replace'),
      })
    ).toBe(false)
  })
})

describe('Codex round 1 P2-9: the picked spec must still exist', () => {
  it('a spec deleted since it was picked blocks the submit', () => {
    const specs = [
      { id: 'cs_0123456789abcdef', name: 'Dell', os: 'windows' as const },
    ]
    expect(
      computerSourceBlockedReason({
        source: 'custom_spec',
        specId: 'cs_ffffffffffffffff',
        specs,
        database: null,
        computerOs: 'macos',
      })
    ).toMatch(/重新选择/)
    expect(
      computerSourceBlockedReason({
        source: 'custom_spec',
        specId: 'cs_0123456789abcdef',
        specs,
        database: null,
        computerOs: 'macos',
      })
    ).toBeNull()
  })

  it('caps inline clear actions at 2 when both macOS and PC templates exist and checks unsupported locale', () => {
    const qc = new QueryClient()
    qc.setQueryData(sharedDatabaseQueryOptions().queryKey, {
      ...DB,
      kinds: ['macos', 'pc'],
      distribution: { macos: 2, pc: 1 },
    } satisfies SharedDatabase)
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <ComputerDatabaseManager />
      </QueryClientProvider>
    )
    expect(html).toContain('查看条目')
    expect(html).toContain('清空 macOS')
    expect(html).toContain('更多')
    expect(html).not.toContain('全部清空')

    const menuHtml = renderToStaticMarkup(
      <DatabaseClearMenu
        secondaryKind='pc'
        kindLabel='PC'
        defaultOpen={false}
        onClear={() => {}}
      />
    )
    expect(menuHtml).toContain('更多清空操作')

    expect(
      specDraftErrors({
        ...emptySpecDraft('macos'),
        name: 'MacTest',
        locale: 'invalid_LOCALE',
      })
    ).toHaveProperty('preset.locale')
  })

  it('marks both 更多 clear actions destructive with separators and passes returnFocusRef to ConfirmDialog', () => {
    const collectNodes = (
      node: unknown,
      out: Array<{ type: unknown; props: Record<string, unknown> }> = []
    ) => {
      if (!node || typeof node !== 'object') return out
      if (Array.isArray(node)) {
        for (const item of node) collectNodes(item, out)
        return out
      }
      const el = node as { type?: unknown; props?: Record<string, unknown> }
      if (el.props) {
        out.push({ type: el.type, props: el.props })
        collectNodes(el.props.children, out)
      }
      return out
    }

    const menuTree = DatabaseClearMenu({
      secondaryKind: 'pc',
      kindLabel: 'PC',
      defaultOpen: true,
      onClear: () => {},
    })
    const nodes = collectNodes(menuTree)
    const destructiveItems = nodes.filter(
      (n) => n.props.variant === 'destructive'
    )
    expect(destructiveItems).toHaveLength(2)
    expect(
      JSON.stringify(destructiveItems.map((n) => n.props.children))
    ).toContain('PC')
    expect(
      JSON.stringify(destructiveItems.map((n) => n.props.children))
    ).toContain('清空全部模板')
    expect(
      nodes.filter(
        (n) =>
          typeof n.props.children === 'undefined' &&
          typeof n.type === 'function' &&
          (n.type as { name?: string }).name === 'DropdownMenuSeparator'
      )
    ).toHaveLength(2)

    const qc = new QueryClient()
    qc.setQueryData(sharedDatabaseQueryOptions().queryKey, {
      ...DB,
      kinds: ['macos', 'pc'],
      distribution: { macos: 2, pc: 1 },
    } satisfies SharedDatabase)

    specsHookState.active = true
    specsHookState.values = []
    specsHookState.refs = []
    try {
      const renderManager = () => {
        specsHookState.cursor = 0
        specsHookState.refCursor = 0
        specsHookState.clearMenuProps = undefined
        specsHookState.confirmProps = undefined
        renderToStaticMarkup(
          <QueryClientProvider client={qc}>
            <ComputerDatabaseManager />
          </QueryClientProvider>
        )
      }

      renderManager()
      const triggerRef = specsHookState.clearMenuProps?.triggerRef
      expect(triggerRef).toBeDefined()

      ;(specsHookState.clearMenuProps?.onClear as (kind: string) => void)('pc')
      renderManager()
      expect(specsHookState.confirmProps?.open).toBe(true)
      expect(specsHookState.confirmProps?.confirmText).toBe('清空 PC')
      expect(specsHookState.confirmProps?.returnFocusRef).toBe(triggerRef)

      ;(specsHookState.confirmProps?.onOpenChange as (open: boolean) => void)(
        false
      )
      renderManager()
      expect(specsHookState.confirmProps?.open).toBe(false)

      ;(specsHookState.clearMenuProps?.onClear as (kind: string) => void)('all')
      renderManager()
      expect(specsHookState.confirmProps?.open).toBe(true)
      expect(specsHookState.confirmProps?.confirmText).toBe('清空全部模板')
      expect(specsHookState.confirmProps?.returnFocusRef).toBe(triggerRef)
    } finally {
      specsHookState.active = false
    }
  })
})
