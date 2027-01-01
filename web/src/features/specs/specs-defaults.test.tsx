import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { Route as importRoute } from '@/routes/_authenticated/import'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { meQueryOptions } from '@/features/auth/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import {
  draftSpecRows,
  resolveCreateVmDefaults,
} from '@/features/vm/create-vm-form'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { resolveImportSpec } from './import-spec'
import { SpecsPage } from './index'

vi.mock('@tanstack/react-router', async (original) => ({
  ...(await original<typeof import('@tanstack/react-router')>()),
  Link: ({
    to,
    search,
    children,
  }: {
    to: string
    search: Record<string, string>
    children: string
  }) => <a href={`${to}?${new URLSearchParams(search)}`}>{children}</a>,
}))

describe('spec handoff', () => {
  it('shows the selected machine name alongside the resource summary', () => {
    const rows = draftSpecRows({
      platform: 'anthropic',
      runtimeType: 'docker',
      placement: {},
      computerSource: 'custom_spec',
      computerSpecId: 'cs_0123456789abcdef',
      customSpecs: [{ id: 'cs_0123456789abcdef', name: 'Atlas', os: 'linux' }],
      memory: '2g',
      vcpus: 2,
      diskGb: 1,
      kernel: 'ubuntu-24.04',
    } as Parameters<typeof draftSpecRows>[0])
    expect(rows.some((row) => row.value === 'Atlas')).toBe(true)
    expect(rows.some((row) => row.label === '规格')).toBe(true)
  })
  it('checks the current inventory before applying an explicit choice', () => {
    const id = 'cs_0123456789abcdef'
    const options = {
      vm: {},
      kvm: { ok: true, accel: 'kvm' as const, error: null },
      crag_supported: true,
    }
    expect(resolveImportSpec(id, options)).toContain('还没有自定义规格')
    expect(resolveImportSpec('user_db', options)).toContain('还没有 Linux 模板')
    expect(
      resolveImportSpec(id, {
        ...options,
        custom_specs: [{ id, name: 'mac', os: 'macos' }],
      })
    ).toEqual({ source: 'custom_spec', specId: id, computerOs: 'macos' })
    expect(
      resolveImportSpec(id, {
        ...options,
        custom_specs: [{ id, name: 'bad', os: 'solaris' as never }],
      })
    ).toContain('不受支持')
    expect(
      resolveImportSpec(id, {
        ...options,
        custom_specs: [{ id, name: 'current', os: 'linux' }],
      })
    ).toEqual({ source: 'custom_spec', specId: id, computerOs: 'linux' })
    expect(
      resolveImportSpec('user_db', {
        ...options,
        computer_database: {
          id: 'shared',
          name: 'Shared',
          entries: 2,
          kinds: ['macos'],
          distribution: { pc: 0, macos: 2 },
        },
      })
    ).toEqual({ source: 'user_db', specId: '', computerOs: 'macos' })
    expect(resolveImportSpec('default', options)).toBeNull()
  })
  it('retains a requested spec only on the new slot tab and rejects malformed selections', () => {
    const parse = importRoute.options.validateSearch
    if (typeof parse !== 'function')
      throw new Error('Missing import route validator')
    const spec = 'cs_0123456789abcdef'
    expect(parse({ tab: 'onboard', spec })).toEqual({ tab: 'onboard', spec })
    expect(parse({ tab: 'onboard', spec: [spec] })).toEqual({
      tab: 'onboard',
      spec: 'invalid',
    })
    expect(parse({ tab: 'onboard', spec: '../unknown' })).toEqual({
      tab: 'onboard',
      spec: 'invalid',
    })
    for (const tab of [
      'account',
      'package',
      'codex',
      'siwc',
      'gemini',
      'claude',
      'manual',
    ]) {
      expect(parse({ tab, spec })).toEqual({ tab })
    }
  })

  it('offers only usable local sources to users who can import', () => {
    const qc = new QueryClient()
    const render = (views: string[]) => {
      qc.setQueryData(meQueryOptions().queryKey, {
        user: 'member',
        role: 'user',
        views,
      })
      return renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <SpecsPage />
        </QueryClientProvider>
      )
    }
    qc.setQueryData(vmCreateOptionsQueryOptions().queryKey, {
      vm: { default_platform: 'openai', default_locale: 'zh_CN.UTF-8' },
      custom_specs: [
        { id: 'cs_0123456789abcdef', name: 'Atlas', os: 'linux' },
        { id: 'cs_123456789abcdef0', name: 'MacBook', os: 'macos' },
        { id: 'cs_223456789abcdef0', name: 'Legacy', os: 'solaris' as never },
      ],
      computer_database: {
        id: 'shared',
        name: 'Shared',
        entries: 0,
        kinds: [],
        distribution: { pc: 0, macos: 0, windows: 0 },
      },
      kvm: { ok: true, accel: 'kvm', error: null },
      crag_supported: true,
    })
    const html = render(['specs', 'import'])
    expect(html).toContain('GPT · 宿主机 · 中文')
    expect(html).toContain('/import?tab=onboard&amp;spec=cs_0123456789abcdef')
    expect(html).toContain('/import?tab=onboard&amp;spec=cs_123456789abcdef0')
    expect(html).not.toContain('spec=cs_223456789abcdef0')
    expect(html).not.toContain('spec=user_db')
    expect(render(['specs'])).not.toContain('/import?')
  })
})

describe('resolveCreateVmDefaults (Create & Import prefill)', () => {
  it('prefills platform, dataplane, kernel, region, and locale from specs defaults', () => {
    const vmCfg = normalizeVmConfig({
      default_platform: 'anthropic',
      default_dataplane: 'crag',
      default_runtime: 'kvm',
      default_kernel: 'debian-12',
      default_region: 'us-west',
      default_locale: 'zh_CN.UTF-8',
      default_computer_os: 'win32',
    })
    expect(
      resolveCreateVmDefaults({
        vmCfg,
        platformOverride: null,
        dataplaneOverride: null,
        kernelOverride: null,
        regionOverride: null,
        localeOverride: null,
        cragDisabledReason: null,
      })
    ).toEqual({
      platform: 'anthropic',
      dataplane: 'crag',
      kernel: 'debian-12',
      region: 'us-west',
      locale: 'zh_CN.UTF-8',
      computerOs: 'windows',
      cragOsSelected: false,
      cragOsDisabledReason: null,
    })
  })

  it('gracefully falls back when CRAG is unavailable on the host without losing other defaults', () => {
    const vmCfg = normalizeVmConfig({
      default_platform: 'anthropic',
      default_dataplane: 'crag',
      default_kernel: 'crag-debian13',
      default_region: 'ap-east',
      default_locale: 'ja_JP.UTF-8',
    })
    expect(
      resolveCreateVmDefaults({
        vmCfg,
        platformOverride: null,
        dataplaneOverride: null,
        kernelOverride: null,
        regionOverride: null,
        localeOverride: null,
        cragDisabledReason: '此机器不支持 CRAG，只安装标准内核',
      })
    ).toMatchObject({
      platform: 'anthropic',
      dataplane: 'wrap',
      kernel: 'ubuntu-24.04',
      region: 'ap-east',
      locale: 'ja_JP.UTF-8',
      computerOs: 'linux',
      cragOsSelected: false,
    })
  })

  it('lets manual per-slot overrides win over specs defaults', () => {
    const vmCfg = normalizeVmConfig({
      default_platform: 'openai',
      default_kernel: 'archlinux',
      default_region: 'eu-west',
      default_locale: 'C.UTF-8',
    })
    expect(
      resolveCreateVmDefaults({
        vmCfg,
        platformOverride: 'anthropic',
        dataplaneOverride: 'crag',
        kernelOverride: 'fedora-41',
        regionOverride: 'us-east',
        localeOverride: 'zh_CN.UTF-8',
        cragDisabledReason: null,
      })
    ).toMatchObject({
      platform: 'anthropic',
      dataplane: 'crag',
      kernel: 'fedora-41',
      region: 'us-east',
      locale: 'zh_CN.UTF-8',
      computerOs: 'linux',
    })
  })
})

describe('SpecsPage slot defaults UI', () => {
  it('renders platform/dataplane, system/environment groups and right-rail summary', () => {
    const qc = new QueryClient()
    qc.setQueryData(meQueryOptions().queryKey, { user: 'admin', role: 'admin' })
    qc.setQueryData(routingQueryOptions().queryKey, {
      vm: {
        default_platform: 'anthropic',
        default_dataplane: 'crag',
        default_runtime: 'kvm',
        default_kernel: 'debian-12',
        default_region: 'us-west',
        default_locale: 'zh_CN.UTF-8',
        memory: '2g',
        vcpus: 2,
        disk_gb: 1,
      },
    })
    qc.setQueryData(vmCreateOptionsQueryOptions().queryKey, {
      vm: {},
      kvm: { ok: true, accel: 'kvm', error: null },
      crag_supported: true,
    })
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <SpecsPage />
      </QueryClientProvider>
    )
    expect(html).toContain('默认平台与内核')
    expect(html).toContain('Claude · CRAG')
    expect(html).toContain('默认形态')
    expect(html).toContain('默认系统与环境')
    expect(html).toContain('Debian 12 · 美西 · zh_CN')
    expect(html).not.toContain('模拟计算机系统')
    expect(html).toContain('新建 / 导入默认预选')
    expect(html).toContain('中文 (zh_CN)')
    expect(html).toContain('1 GB')
  })
})
