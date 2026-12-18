import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { meQueryOptions } from '@/features/auth/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import { resolveCreateVmDefaults } from '@/features/vm/create-vm-form'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { SpecsPage } from './index'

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
      computerOs: 'macos',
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
        computerOsOverride: 'auto',
        cragDisabledReason: null,
      })
    ).toMatchObject({
      platform: 'anthropic',
      dataplane: 'crag',
      kernel: 'fedora-41',
      region: 'us-east',
      locale: 'zh_CN.UTF-8',
      computerOs: 'auto',
    })
  })
})

describe('SpecsPage slot defaults UI', () => {
  it('renders platform/dataplane, system/environment groups and right-rail summary', () => {
    const qc = new QueryClient()
    // The global defaults form is the admin view of /specs.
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
    expect(html).toContain('Debian 12 · macOS (Apple 真机) · 美西 · zh_CN')
    expect(html).toContain('模拟计算机')
    expect(html).toContain('新建 / 导入默认预选')
    expect(html).toContain('中文 (zh_CN)')
    expect(html).toContain('1 GB')
  })
})
