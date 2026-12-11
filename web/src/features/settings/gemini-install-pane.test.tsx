import type { ComponentProps, MouseEvent, ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, test, vi } from 'vitest'
import { ApiError } from '@/lib/api'
import {
  ARTIFACT_ACCESS_QUERY_KEY,
  artifactCatalogQueryKey,
} from '@/features/wrap/artifact-download'
import {
  GeminiInstallPane,
  resolveGeminiDefaultGoogleSearch,
} from './gemini-install-pane'
import {
  classifyMaintenanceSubmitError,
  GEMINI_INSTALL_COMMAND,
  GEMINI_LOCAL_PREPARE_COMMAND,
  maintenanceQueryOptions,
  type MaintenanceAgy,
  type MaintenanceSnapshot,
  type MaintenanceStatus,
} from './gemini-maintenance'
import { routingQueryOptions } from './queries'

type ButtonProps = ComponentProps<
  typeof import('@/components/ui/button').Button
>

const interaction = vi.hoisted(() => ({
  values: null as unknown[] | null,
  cursor: 0,
  buttons: [] as ButtonProps[],
  api: vi.fn(),
}))

vi.mock('react', async (importOriginal) => {
  const react = await importOriginal<typeof import('react')>()
  return {
    ...react,
    useState: (initial: unknown) => {
      const values = interaction.values
      if (!values) return react.useState(initial)
      const index = interaction.cursor++
      if (index >= values.length)
        values[index] = typeof initial === 'function' ? initial() : initial
      return [
        values[index],
        (next: unknown) => {
          values[index] = next
        },
      ]
    },
  }
})

vi.mock('@/components/ui/button', async (importOriginal) => {
  const original =
    await importOriginal<typeof import('@/components/ui/button')>()
  return {
    ...original,
    Button: (props: ButtonProps) => {
      if (interaction.values) interaction.buttons.push(props)
      return <original.Button {...props} />
    },
  }
})

vi.mock('@/components/ui/alert-dialog', () => {
  const passthrough = ({ children }: { children: ReactNode }) => <>{children}</>
  return {
    AlertDialog: ({
      open,
      children,
    }: {
      open: boolean
      children: ReactNode
    }) => (open ? <>{children}</> : null),
    AlertDialogContent: passthrough,
    AlertDialogDescription: passthrough,
    AlertDialogFooter: passthrough,
    AlertDialogHeader: passthrough,
    AlertDialogTitle: passthrough,
    AlertDialogCancel: passthrough,
  }
})

vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: interaction.api,
}))

vi.mock('@tanstack/react-router', () => ({
  Link: ({ children }: { children: string }) => <a>{children}</a>,
}))

function baseSnapshot(
  overrides: Partial<MaintenanceSnapshot> = {}
): MaintenanceSnapshot {
  return {
    available: true,
    install_dir: '/opt/vm2api',
    service: { installed: true, active: true },
    payload: {
      state: 'installed',
      version: '0.3.0-rc.3',
      cli_version: '1.5.9',
      activation_required: false,
      issue: null,
    },
    releases: [],
    rollback: { available: false, version: null },
    checks: [],
    job: null,
    ...overrides,
  }
}

function renderStatus(status: MaintenanceStatus, downloadAllowed = false) {
  const client = new QueryClient()
  client.setQueryData(maintenanceQueryOptions.queryKey, status)
  client.setQueryData(ARTIFACT_ACCESS_QUERY_KEY, {
    products: { craggemini: { download_available: downloadAllowed } },
  })
  client.setQueryData(['panel', 'gemini-environments'], {
    available: true,
    environments: [],
  })
  try {
    return renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiInstallPane />
      </QueryClientProvider>
    )
  } finally {
    client.clear()
  }
}

describe('Antigravity CLI maintenance', () => {
  const agy: MaintenanceAgy = {
    version: '1.5.20',
    state: 'ok',
    patched: true,
    supported: true,
    default: false,
    supported_versions: ['1.5.27', '1.5.20'],
    default_version: '1.5.27',
    recommended_cli_version: '1.5.27',
  }

  test('shows the digest-reported version and suggests a switch even without cloud download access', () => {
    const html = renderStatus(baseSnapshot({ agy }))
    expect(html).toContain('>Antigravity CLI</h3>')
    expect(html).toContain('>1.5.20</span>')
    expect(html).toContain('>受支持</span>')
    expect(html).not.toContain('>1.5.9</dd>')
    expect(html).toMatch(
      /role="status"[^>]*><div[^>]*>当前为受支持的 1\.5\.20，建议切换到固定版本 1\.5\.27/
    )
    expect(html).toMatch(
      /<button(?![^>]* disabled="")[^>]*><span[^>]*>切换到 1\.5\.27<\/span><\/button>/
    )
  })

  test('warns that inference rejects an unsupported digest and omits the currently reported target', () => {
    const unsupported = {
      ...agy,
      state: 'unsupported',
      patched: null,
      supported: false,
    } as const
    const html = renderStatus(
      baseSnapshot({ agy: { ...unsupported, version: '1.5.29' } })
    )
    expect(html).toMatch(
      /role="alert"[^>]*><div[^>]*>[^<]*内核按摘要严格匹配，推理时会被拒绝/
    )
    expect(html).toContain('切换到 1.5.27')
    expect(html).toContain('切换到 1.5.20')
    const sameVersion = renderStatus(baseSnapshot({ agy: unsupported }))
    expect(sameVersion).toContain('切换到 1.5.27')
    expect(sameVersion).not.toContain('切换到 1.5.20')
  })

  test('guides missing agy to the existing repair action but does not offer a version switch', () => {
    const html = renderStatus(
      baseSnapshot({
        agy: {
          ...agy,
          version: null,
          state: 'missing',
          patched: null,
          supported: false,
        },
      }),
      true
    )
    expect(html).toContain('>缺失</span>')
    expect(html).toMatch(
      /role="alert"[^>]*text-destructive[^>]*><div[^>]*>宿主缺少 Antigravity CLI（agy），请点「修复安装」/
    )
    expect(html).toMatch(
      /<button(?![^>]* disabled="")[^>]*><span[^>]*>修复安装<\/span><\/button>/
    )
    expect(html).not.toContain('切换到 1.5.')
  })

  test('shows no advice at the default and preserves the legacy version row without agy', () => {
    const fixed = renderStatus(
      baseSnapshot({
        agy: {
          ...agy,
          version: '1.5.27',
          default: true,
          recommended_cli_version: null,
        },
      })
    )
    expect(fixed).toContain('>1.5.27</span>')
    expect(fixed).not.toContain('切换到 1.5.')
    const legacy = renderStatus(baseSnapshot())
    expect(legacy).toContain('当前 Antigravity CLI 版本')
    expect(legacy).not.toContain('>Antigravity CLI</h3>')
  })

  test('disables the agy switch while a maintenance job is running', () => {
    const html = renderStatus(
      baseSnapshot({
        agy,
        job: {
          id: 'repair-job',
          action: 'repair',
          status: 'running',
          phase: 'verifying',
          error_code: null,
          started_at: '2026-11-22T09:00:00Z',
          finished_at: null,
        },
      })
    )
    expect(html).toMatch(
      /<button[^>]* disabled=""[^>]*><span[^>]*>切换到 1\.5\.27<\/span><\/button>/
    )
  })

  test('opens the existing confirmation and submits an agy switch without download access only after confirming', async () => {
    const initial = baseSnapshot({ agy })
    const snapshot = {
      ...initial,
      payload: { ...initial.payload, state: 'unverified' },
    }
    const event = { currentTarget: {} } as MouseEvent<HTMLButtonElement>
    interaction.values = []
    interaction.api.mockResolvedValue({
      ...snapshot,
      job: { action: 'update_cli' },
    })
    try {
      interaction.cursor = 0
      renderStatus(snapshot)
      const trigger = interaction.buttons.find(
        ({ children }) =>
          Array.isArray(children) && children.join('') === '切换到 1.5.27'
      )
      expect(trigger?.disabled).toBe(false)
      expect(trigger?.onClick).toBeTypeOf('function')
      trigger?.onClick?.(event)
      expect(interaction.api).not.toHaveBeenCalled()

      interaction.cursor = 0
      interaction.buttons.length = 0
      const dialog = renderStatus(snapshot)
      expect(dialog).toContain('切换 Antigravity CLI？')
      expect(dialog).toContain('目标：1.5.27')
      expect(dialog).toContain('可能启动或重启 Gemini 服务')
      const accept = interaction.buttons.find(
        ({ children }) => children === '切换 Antigravity CLI'
      )
      expect(accept?.disabled).toBe(false)
      expect(accept?.onClick).toBeTypeOf('function')
      accept?.onClick?.(event)

      await vi.waitFor(() =>
        expect(interaction.api).toHaveBeenCalledExactlyOnceWith(
          '/api/panel/gemini/maintenance/jobs',
          {
            method: 'POST',
            body: JSON.stringify({
              action: 'update_cli',
              cli_version: '1.5.27',
            }),
          }
        )
      )
    } finally {
      interaction.values = null
      interaction.buttons.length = 0
      interaction.api.mockReset()
    }
  })
})

function renderWithPhase(phase: string) {
  return renderStatus(
    baseSnapshot({
      job: {
        id: 'job-1',
        action: 'repair',
        status: 'running',
        phase,
        error_code: null,
        started_at: '2026-11-22T09:00:00Z',
        finished_at: null,
      },
    })
  )
}

test('renders Chinese phase labels for applying and starting maintenance phases', () => {
  const applying = renderWithPhase('applying')
  expect(applying).toContain('应用变更')
  expect(applying).not.toContain('>applying<')

  const starting = renderWithPhase('starting')
  expect(starting).toContain('启动 Gemini 服务')
  expect(starting).not.toContain('>starting<')
})

test('maps check ids, check codes, and failed job error codes to Chinese with secondary code tags', () => {
  const html = renderStatus(
    baseSnapshot({
      checks: [
        {
          id: 'runtime_service',
          state: 'warning',
          code: 'gemini_maintenance_service_inactive',
        },
        {
          id: 'ipv4_forwarding',
          state: 'warning',
          code: 'gemini_maintenance_ipv4_forwarding_disabled',
        },
        {
          id: 'sandbox',
          state: 'fail',
          code: 'gemini_sandbox_apparmor_restricted',
        },
        {
          id: 'agy_patch',
          state: 'fail',
          code: 'gemini_maintenance_agy_patch_missing',
        },
      ],
      job: {
        id: 'job-2',
        action: 'repair',
        status: 'failed',
        phase: 'failed',
        error_code: 'gemini_maintenance_busy',
        started_at: '2026-11-22T09:00:00Z',
        finished_at: '2026-11-22T09:00:05Z',
      },
    })
  )
  expect(html).toContain('Gemini 运行服务')
  expect(html).toContain('Gemini 运行服务（vm2api-gemini.service）当前未运行')
  expect(html).toContain('gemini_maintenance_service_inactive')
  expect(html).toContain('IPv4 转发')
  expect(html).toContain('宿主机未开启 IPv4 转发')
  expect(html).toContain('非特权沙箱（bwrap / AppArmor）')
  expect(html).toContain('AppArmor 限制了非特权 user namespace')
  expect(html).toContain('gemini_sandbox_apparmor_restricted')
  expect(html).toContain('Antigravity CLI 资格补丁')
  expect(html).toContain('尚未应用资格补丁')
  expect(html).toContain('gemini_maintenance_agy_patch_missing')
  expect(html).toContain('宿主仍有进行中的 Gemini 授权、终端、推理或维护任务')
  expect(html).toContain('gemini_maintenance_busy')

  const unavailableHtml = renderStatus(
    baseSnapshot({
      checks: [
        {
          id: 'sandbox',
          state: 'fail',
          code: 'gemini_sandbox_unavailable',
        },
      ],
      job: {
        id: 'job-3',
        action: 'repair',
        status: 'failed',
        phase: 'failed',
        error_code: 'gemini_maintenance_apparmor_policy_conflict',
        started_at: '2026-11-22T09:00:00Z',
        finished_at: '2026-11-22T09:00:05Z',
      },
    })
  )
  expect(unavailableHtml).toContain('非特权沙箱（bwrap）不可用')
  expect(unavailableHtml).toContain('gemini_sandbox_unavailable')
  expect(unavailableHtml).toContain('/etc/apparmor.d/vm2api-gemini')
  expect(unavailableHtml).toContain(
    'gemini_maintenance_apparmor_policy_conflict'
  )
})

test('bootstrap notice offers both local prepare-gemini script and remote curl command', () => {
  const html = renderStatus({
    available: false,
    bootstrap_required: true,
    code: 'gemini_maintenance_unavailable',
  })
  expect(html).toContain(GEMINI_LOCAL_PREPARE_COMMAND)
  expect(html).toContain(GEMINI_INSTALL_COMMAND)
  expect(html).toContain('复制本地命令')
  expect(html).toContain('复制远程命令')
})

test('warns and displays version-pinned prepare-gemini command when host bundle lags behind control plane (#2925)', () => {
  const html = renderStatus(
    baseSnapshot({
      host_bundle_version: '1.5.094',
      control_plane_version: '1.5.114',
      checks: [
        {
          id: 'host_bundle',
          state: 'warning',
          code: 'gemini_host_bundle_outdated',
        },
      ],
    })
  )
  expect(html).toContain('宿主机 Gemini 维护组件版本落后')
  expect(html).toContain('v1.5.094')
  expect(html).toContain('v1.5.114')
  expect(html).toContain(
    'curl -fsSL https://raw.githubusercontent.com/dofastted/vm2api/v1.5.114/deploy/install.sh | sudo bash -s -- prepare-gemini --dir /opt/vm2api'
  )
  expect(html).toContain('宿主维护组件版本')
  expect(html).toContain('gemini_host_bundle_outdated')
})

describe('classifyMaintenanceSubmitError', () => {
  test('treats deterministic 4xx/503 rejections as 任务未提交 with Chinese reason', () => {
    const busy = classifyMaintenanceSubmitError(
      new ApiError('gemini_maintenance_busy', 409, 'gemini_maintenance_busy')
    )
    expect(busy.kind).toBe('rejected')
    expect(busy.title).toMatch(/^任务未提交：/)
    expect(busy.title).toContain('进行中的 Gemini')
    expect(busy.code).toBe('gemini_maintenance_busy')

    const denied = classifyMaintenanceSubmitError(
      new ApiError(
        'gemini_maintenance_denied',
        503,
        'gemini_maintenance_denied'
      )
    )
    expect(denied.kind).toBe('rejected')
    expect(denied.title).toMatch(/^任务未提交：/)
    expect(denied.title).toContain('无权访问')
  })

  test('treats network drops and timeouts as 未能确认任务已提交', () => {
    const network = classifyMaintenanceSubmitError(
      new TypeError('Failed to fetch')
    )
    expect(network.kind).toBe('uncertain')
    expect(network.title).toBe('未能确认任务已提交')

    const timeout = classifyMaintenanceSubmitError(
      new ApiError(
        'gemini_maintenance_timeout',
        503,
        'gemini_maintenance_timeout'
      )
    )
    expect(timeout.kind).toBe('uncertain')
    expect(timeout.title).toBe('未能确认任务已提交')
    expect(timeout.detail).toContain('超时')
  })
})

describe('CRAGGemini one-click download and system install UI', () => {
  function renderWithCatalog(status: MaintenanceStatus) {
    const client = new QueryClient()
    client.setQueryData(maintenanceQueryOptions.queryKey, status)
    client.setQueryData(['panel', 'gemini-environments'], {
      available: true,
      environments: [],
    })
    client.setQueryData(ARTIFACT_ACCESS_QUERY_KEY, {
      products: {
        crag: { download_available: false },
        craggemini: { download_available: true },
      },
    })
    client.setQueryData(artifactCatalogQueryKey('craggemini'), {
      product: 'craggemini',
      arch: 'linux-amd64',
      releases: [
        {
          tag: 'payload-2026.12.06-gemini-0.6.13',
          version: '0.6.13',
          channel: 'stable',
          assets: {
            craggemini: { size: 1_048_576, sha256: 'a'.repeat(64) },
            'craggemini.payload.enc': {
              size: 7_340_032,
              sha256: 'b'.repeat(64),
            },
            'libagy_bridge.so': { size: 698_368, sha256: 'c'.repeat(64) },
            'crag-license-public.pem': { size: 113, sha256: 'd'.repeat(64) },
            'manifest.json': { size: 3200, sha256: 'e'.repeat(64) },
          },
        },
      ],
    })
    try {
      return renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <GeminiInstallPane />
        </QueryClientProvider>
      )
    } finally {
      client.clear()
    }
  }

  test('omits manual file picker and shows one-click system install/update plus direct tar.gz package download', () => {
    const upgradeHtml = renderWithCatalog(baseSnapshot())
    expect(upgradeHtml).toContain('CRAGGemini 一键下载与安装')
    expect(upgradeHtml).toContain('一键下载并更新到 v0.6.13')
    expect(upgradeHtml).toContain('下载完整安装包 (.tar.gz)')
    expect(upgradeHtml).not.toContain('下载文件')
    expect(upgradeHtml).not.toContain('获取全部 5 个必要文件链接')

    const freshHtml = renderWithCatalog(
      baseSnapshot({
        payload: {
          state: 'missing',
          version: null,
          cli_version: null,
          activation_required: false,
          issue: null,
        },
      })
    )
    expect(freshHtml).toContain('一键下载并安装到系统')
    expect(freshHtml).toContain('下载完整安装包 (.tar.gz)')

    const bootstrapHtml = renderWithCatalog({
      available: false,
      bootstrap_required: true,
      code: 'gemini_maintenance_unavailable',
    })
    expect(bootstrapHtml).toContain('下载完整安装包 (.tar.gz)')
    expect(bootstrapHtml).toContain('复制一键安装命令')
    expect(bootstrapHtml).toContain('sudo bash install.sh')
  })

  test('renders default Google Search card and reflects routing.gemini.default_google_search state', () => {
    expect(resolveGeminiDefaultGoogleSearch(undefined)).toBe(true)
    expect(
      resolveGeminiDefaultGoogleSearch({
        gemini: { default_google_search: false },
      })
    ).toBe(false)
    expect(
      resolveGeminiDefaultGoogleSearch({
        gemini: { default_google_search: true },
      })
    ).toBe(true)

    const renderWithDefaultSearch = (enabled: boolean) => {
      const client = new QueryClient()
      client.setQueryData(maintenanceQueryOptions.queryKey, baseSnapshot())
      client.setQueryData(['panel', 'gemini-environments'], {
        available: true,
        environments: [],
      })
      client.setQueryData(routingQueryOptions().queryKey, {
        gemini: { enabled: true, default_google_search: enabled },
      })
      try {
        return renderToStaticMarkup(
          <QueryClientProvider client={client}>
            <GeminiInstallPane />
          </QueryClientProvider>
        )
      } finally {
        client.clear()
      }
    }

    const offHtml = renderWithDefaultSearch(false)
    expect(offHtml).toContain('默认联网搜索（Google Search）')
    expect(offHtml).toContain('CRAGGemini 默认携带 Google 搜索')
    expect(offHtml).toContain('已关闭')
    expect(offHtml).toContain('aria-checked="false"')

    const onHtml = renderWithDefaultSearch(true)
    expect(onHtml).toContain('默认联网搜索（Google Search）')
    expect(onHtml).toContain('已开启')
    expect(onHtml).toContain('aria-checked="true"')
  })
})
