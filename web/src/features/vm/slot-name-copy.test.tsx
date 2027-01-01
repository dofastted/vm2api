import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { Tabs } from '@/components/ui/tabs'
import { CodexKernelHealthFields } from './codex-kernel-health-card'
import {
  CRAG_DEBIAN13_SLOT_NOTICE,
  isCragDebian13Kernel,
} from './create-options'
import {
  CreateVmForm,
  draftSpecRows,
  resolveCreateVmRuntime,
} from './create-vm-form'
import { VmOpsTab } from './detail-ops-tab'
import { VmPhysicalFeaturesCard } from './physical-features-card'
import { RuntimeChip } from './runtime-chip'

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children: React.ReactNode }) => children,
}))

const draft = {
  name: '测试槽',
  setName: () => {},
  platform: 'anthropic',
  setPlatform: () => {},
  dataplane: 'wrap',
  setDataplane: () => {},
  cragDisabledReason: null,
  kernel: 'ubuntu-24.04',
  setKernel: () => {},
  placement: { visible: false, nodeId: '', nodes: [] },
  kvmAvail: { status: 'ready' },
  kvmBlocked: false,
  runtimeType: 'docker',
  setRuntime: () => {},
  memory: '1g',
  setMemory: () => {},
  vcpus: 2,
  setVcpus: () => {},
  diskGb: 1,
  setDiskGb: () => {},
  region: 'auto',
  setRegion: () => {},
  locale: 'en_US.UTF-8',
  setLocale: () => {},
  typedName: '测试槽',
  create: { isPending: false, mutate: () => {} },
  blocked: false,
  placementChecks: [],
  pinnedAfter: true,
}

describe('slot name wording', () => {
  it('offers the computer source selector on Claude slots with 3-OS alignment', () => {
    const html = renderToStaticMarkup(
      <CreateVmForm
        draft={
          {
            ...draft,
            computerSource: 'user_db',
            computerOs: 'linux',
            setComputerOs: () => {},
            computerDatabase: {
              id: 'shared',
              name: '共享真机数据库',
              entries: 3,
              kinds: ['linux'],
              distribution: { linux: 3, macos: 0, windows: 0, pc: 3 },
            },
            computerSourceBlocked:
              '共享真机数据库还没有 Linux 模板，请先到「规格」页导入',
          } as never
        }
        variant='dialog'
      />
    )
    expect(html).toContain('模拟计算机环境与特征来源')
    expect(html).toContain('用户共享真机库：Linux (PC) 3 条')
    expect(html).toContain('共享真机数据库还没有 Linux 模板')
    expect(html).toContain('管理共享规格与真机库')
  })

  it('keeps the display-name explanation visible', () => {
    const html = renderToStaticMarkup(
      <CreateVmForm draft={draft as never} variant='dialog' />
    )
    expect(html).toContain('aria-describedby="slot-name-help"')
    expect(html).toContain(
      '名称会显示在列表中；可用的字母或数字也会用于生成槽位 ID。留空或只填中文时自动编号'
    )
    expect(html).toContain('并发跟随设置里的全局默认')
  })

  it('hides the exit selector for non-admin users in the create dialog', () => {
    const exitDraft = {
      ...draft,
      pinnedAfter: false,
      after: 'proxy',
      setAfter: () => {},
      wantsExit: true,
      exit: {
        visible: false,
        value: '__auto__',
        setValue: () => {},
        options: [],
        poolLimit: 5,
        labelOpts: { revealNode: false },
        proxyId: null,
      },
    }
    const userHtml = renderToStaticMarkup(
      <CreateVmForm
        draft={{ ...exitDraft, isAdmin: false } as never}
        variant='dialog'
      />
    )
    expect(userHtml).not.toContain('aria-label="出口"')

    const adminHtml = renderToStaticMarkup(
      <CreateVmForm
        draft={
          {
            ...exitDraft,
            isAdmin: true,
            exit: { ...exitDraft.exit, visible: true },
          } as never
        }
        variant='dialog'
      />
    )
    expect(adminHtml).toContain('aria-label="出口"')
  })

  it('lists crag-debian13 in import flow with explicit CRAG slot occupancy notice and locks CRAG dataplane when selected', () => {
    expect(isCragDebian13Kernel('crag-debian13')).toBe(true)
    expect(isCragDebian13Kernel('debian-13')).toBe(true)
    expect(isCragDebian13Kernel('ubuntu-24.04')).toBe(false)

    const flowHtml = renderToStaticMarkup(
      <CreateVmForm
        draft={
          { ...draft, kernel: 'crag-debian13', dataplane: 'crag' } as never
        }
        variant='flow'
      />
    )
    expect(flowHtml).toContain('CRAG Debian 13')
    expect(flowHtml).toContain('使用会占用 CRAG 槽位')
    expect(flowHtml).toContain(CRAG_DEBIAN13_SLOT_NOTICE)
    expect(flowHtml).toContain('CRAG Debian 13 仅支持 CRAG 推理内核')

    const specRows = draftSpecRows({
      ...draft,
      kernel: 'crag-debian13',
      dataplane: 'crag',
    } as never)
    const osRow = specRows.find((r) => r.label === '系统')
    expect(osRow?.value).toBe('CRAG Debian 13（占用 CRAG 槽位）')

    const codexHtml = renderToStaticMarkup(
      <CreateVmForm
        draft={
          {
            ...draft,
            platform: 'openai',
            runtimeType: 'host',
            kernel: 'ubuntu-24.04',
          } as never
        }
        variant='flow'
      />
    )
    expect(codexHtml).toContain('宿主机服务（推荐）')
    expect(codexHtml).toContain('槽位形态')
    expect(codexHtml).not.toContain('客体系统')
    expect(codexHtml).not.toContain('槽位内存')

    const codexSpecRows = draftSpecRows({
      ...draft,
      platform: 'openai',
      runtimeType: 'host',
    } as never)
    expect(codexSpecRows.find((r) => r.label === '形态')?.value).toBe(
      '宿主机服务（无容器 / KVM）'
    )
    expect(codexSpecRows.find((r) => r.label === '系统')).toBeUndefined()
    expect(codexSpecRows.find((r) => r.label === '规格')).toBeUndefined()
  })
})

describe('Codex host runtime UI', () => {
  it('renders RuntimeChip for host, docker, and kvm', () => {
    expect(
      renderToStaticMarkup(<RuntimeChip vm={{ runtime_type: 'host' }} />)
    ).toContain('宿主机 Rust 内核')
    expect(
      renderToStaticMarkup(<RuntimeChip vm={{ runtime: { type: 'host' } }} />)
    ).toContain('宿主机 Rust 内核')
    expect(
      renderToStaticMarkup(<RuntimeChip vm={{ runtime_type: 'kvm' }} />)
    ).toContain('KVM')
    expect(renderToStaticMarkup(<RuntimeChip vm={{}} />)).toContain('容器')
  })

  it('renders CodexKernelHealthFields for both ABI 2 shared mode and legacy ABI 1', () => {
    const sharedHtml = renderToStaticMarkup(
      <CodexKernelHealthFields
        health={{
          reachable: true,
          mode: 'shared',
          abi: 2,
          registry_state: 'ready',
          worker_version: '0.5.0',
          proxy_ok: true,
          accounts: { total: 6, ready: 5, failing: 1 },
        }}
      />
    )
    expect(sharedHtml).toContain('共享守护 (ABI 2) · 已就绪')
    expect(sharedHtml).toContain('0.5.0')
    expect(sharedHtml).toContain('托管账号')
    expect(sharedHtml).toContain('共 6 · 就绪 5 · 异常 1')

    const legacyHtml = renderToStaticMarkup(
      <CodexKernelHealthFields
        health={{
          reachable: true,
          worker_version: '0.4.10',
          proxy_ok: true,
          accounts: 1,
        }}
      />
    )
    expect(legacyHtml).toContain('0.4.10')
    expect(legacyHtml).toContain('凭证条数')
    expect(legacyHtml).not.toContain('运行模式')
  })

  it('renders computer_profile and reset button on Codex VmPhysicalFeaturesCard without collect button', () => {
    const codexVm = {
      id: 'vm-c-01',
      name: 'Codex Host 01',
      platform: 'openai',
      family: 'codex',
      runtime_type: 'host' as const,
      computer_profile: {
        provider: 'codex',
        platform: 'linux',
        fingerprint_rev: 2,
        egress: {
          bound_ip: '198.51.100.10',
          request_ip_address: '203.0.113.42',
          geo: {
            country: 'United States',
            iso3166: 'US',
            region: 'Oregon',
            city: 'Portland',
            timezone: 'America/Los_Angeles',
            locale: 'en-US',
            source: 'proxy_geo',
          },
        },
        device: {
          hostname: 'wks-codex-01',
          mac_address: '00:1b:21:86:b5:94',
          machine_id: 'ce7f6831cfb9c49da065bb5064e3428f',
          installation_id: '11111111-2222-4333-8444-555555555555',
          os_id: 'ubuntu',
          os_version: '24.04',
          os_release: { id: 'ubuntu', version_id: '24.04' },
          machine: 'x86_64',
          term: 'xterm-256color',
          timezone: 'America/Los_Angeles',
          locale: 'en-US',
        },
      },
    }
    const html = renderToStaticMarkup(
      <VmPhysicalFeaturesCard
        vm={codexVm}
        onCollect={() => {}}
        onResetFingerprint={() => {}}
      />
    )
    expect(html).toContain('Linux · x86_64 · v2')
    expect(html).toContain('ubuntu 24.04')
    expect(html).toContain('wks-codex-01')
    expect(html).toContain('203.0.113.42')
    expect(html).toContain('Portland, Oregon · US')
    expect(html).toContain('实测')
    expect(html).toContain('重置硬件指纹')
    expect(html).not.toContain('>采集<')

    const claudeHtml = renderToStaticMarkup(
      <VmPhysicalFeaturesCard
        vm={{ id: 'vm-a-01', platform: 'anthropic', runtime_type: 'docker' }}
        onCollect={() => {}}
      />
    )
    expect(claudeHtml).toContain('>采集<')
    expect(claudeHtml).not.toContain('重置硬件指纹')
  })

  it('hides container card for host Codex and shows migration button for legacy Docker/KVM Codex in VmOpsTab', () => {
    const baseProps = {
      proxy: {},
      savingTimezone: false,
      onAction: () => {},
      busy: () => false,
      onRefresh: () => {},
      onTimezoneSave: () => {},
      onTimezoneFollowProxy: () => {},
      onReset: () => {},
      onDelete: () => {},
    }

    const renderOps = (vm: Parameters<typeof VmOpsTab>[0]['vm']) => {
      const qc = new QueryClient()
      return renderToStaticMarkup(
        <QueryClientProvider client={qc}>
          <Tabs defaultValue='ops'>
            <VmOpsTab {...baseProps} vm={vm} />
          </Tabs>
        </QueryClientProvider>
      )
    }

    const hostHtml = renderOps({
      id: 'vm-c-01',
      platform: 'openai',
      family: 'codex',
      runtime_type: 'host',
      runtime: { type: 'host' },
    })
    expect(hostHtml).toContain('宿主机运行形态')
    expect(hostHtml).toContain('宿主机 Rust 内核')
    expect(hostHtml).not.toContain('迁移至宿主机并清理空壳容器')
    expect(hostHtml).not.toContain('采集特征')

    const legacyHtml = renderOps({
      id: 'vm-c-02',
      platform: 'openai',
      family: 'codex',
      runtime_type: 'docker',
      runtime: { type: 'docker', container: 'kin-vm-c-02' },
    })
    expect(legacyHtml).toContain('迁移至宿主机并清理空壳容器')
    expect(legacyHtml).toContain('kin-vm-c-02')
    expect(legacyHtml).not.toContain('>采集特征<')
    expect(legacyHtml).not.toContain('>刷新凭证<')
    expect(legacyHtml).not.toContain('>执行官方初装<')

    const claudeOpsHtml = renderOps({
      id: 'vm-a-01',
      platform: 'anthropic',
      runtime_type: 'docker',
    })
    expect(claudeOpsHtml).toContain('对齐官方指纹')
    expect(claudeOpsHtml).not.toContain('>采集特征<')
    expect(claudeOpsHtml).not.toContain('>刷新凭证<')
    expect(claudeOpsHtml).not.toContain('>执行官方初装<')
  })

  it('lets GPT/Codex choose host service (default, no container/KVM) or switch to Docker/KVM in import flow', () => {
    expect(
      resolveCreateVmRuntime({
        platform: 'openai',
        defaultRuntime: 'kvm',
        runtimeOverride: null,
        kvmBlocked: false,
      })
    ).toBe('host')
    expect(
      resolveCreateVmRuntime({
        platform: 'openai',
        defaultRuntime: 'docker',
        runtimeOverride: 'docker',
        kvmBlocked: false,
      })
    ).toBe('docker')
    expect(
      resolveCreateVmRuntime({
        platform: 'openai',
        defaultRuntime: 'docker',
        runtimeOverride: 'kvm',
        kvmBlocked: true,
      })
    ).toBe('host')
    expect(
      resolveCreateVmRuntime({
        platform: 'anthropic',
        defaultRuntime: 'host',
        runtimeOverride: 'host',
        kvmBlocked: false,
      })
    ).toBe('docker')

    const codexHostDraft = {
      ...draft,
      platform: 'openai',
      runtimeType: 'host',
    }
    const hostHtml = renderToStaticMarkup(
      <CreateVmForm draft={codexHostDraft as never} variant='flow' />
    )
    expect(hostHtml).toContain('宿主机服务（推荐）')
    expect(hostHtml).toContain('容器 (Docker)')
    expect(hostHtml).toContain('虚拟机 (KVM)')
    expect(hostHtml).toContain('宿主机服务模式 · 无需配置容器 / KVM')
    expect(hostHtml).not.toContain('客体系统')
    expect(
      draftSpecRows(codexHostDraft as never).find((r) => r.label === '形态')
        ?.value
    ).toBe('宿主机服务（无容器 / KVM）')

    const codexDockerDraft = {
      ...draft,
      platform: 'openai',
      runtimeType: 'docker',
    }
    const dockerHtml = renderToStaticMarkup(
      <CreateVmForm draft={codexDockerDraft as never} variant='flow' />
    )
    expect(dockerHtml).toContain('宿主机服务（推荐）')
    expect(dockerHtml).toContain('客体系统')
    expect(dockerHtml).not.toContain('宿主机服务模式 · 无需配置容器 / KVM')
    expect(
      draftSpecRows(codexDockerDraft as never).find((r) => r.label === '形态')
        ?.value
    ).toBe('容器 (Docker)')
  })
})
