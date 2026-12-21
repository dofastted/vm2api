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
  GeminiTestPanelFallback,
  resolveGeminiDefaultGoogleSearch,
} from './gemini-install-pane'
import {
  classifyMaintenanceSubmitError,
  GEMINI_INSTALL_COMMAND,
  GEMINI_LOCAL_PREPARE_COMMAND,
  maintenanceQueryOptions,
  type MaintenanceSnapshot,
  type MaintenanceStatus,
} from './gemini-maintenance'
import { routingQueryOptions } from './queries'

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

function renderStatus(status: MaintenanceStatus) {
  const client = new QueryClient()
  client.setQueryData(maintenanceQueryOptions.queryKey, status)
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

  const draining = renderWithPhase('draining')
  expect(draining).toContain('排空在途请求')
  expect(draining).not.toContain('>draining<')

  const interrupting = renderWithPhase('interrupting')
  expect(interrupting).toContain('强制中断')
  expect(interrupting).not.toContain('>interrupting<')

  const verifyingHealth = renderWithPhase('verifying_health')
  expect(verifyingHealth).toContain('验证宿主服务健康')
  expect(verifyingHealth).not.toContain('>verifying_health<')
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
    'sudo curl -fsSL https://raw.githubusercontent.com/dofastted/vm2api/v1.5.114/deploy/install.sh -o /opt/vm2api/deploy/install.sh.new &amp;&amp; sudo mv -f /opt/vm2api/deploy/install.sh.new /opt/vm2api/deploy/install.sh &amp;&amp; echo 1.5.114 | sudo tee /opt/vm2api/VERSION &gt;/dev/null &amp;&amp; sudo bash /opt/vm2api/deploy/install.sh prepare-gemini --dir /opt/vm2api'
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

  test('isolates default Google Search card with unknown state, disabled switch, and retry when routing fails while keeping maintenance and download mounted', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, retryOnMount: false } },
    })
    client.setQueryData(maintenanceQueryOptions.queryKey, baseSnapshot())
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
      releases: [],
    })

    // First: pending with no snapshot -> shows 读取中 and disabled switch, not 已开启.
    const loadingHtml = renderToStaticMarkup(
      <QueryClientProvider client={client}>
        <GeminiInstallPane />
      </QueryClientProvider>
    )
    expect(loadingHtml).toContain('宿主状态与维护')
    expect(loadingHtml).toContain('CRAGGemini 一键下载与安装')
    expect(loadingHtml).toContain('读取中')
    expect(loadingHtml).toMatch(
      /<button[^>]*disabled=""[^>]*id="gemini-default-google-search"/
    )

    // Next: routing GET fails (e.g. 503) with no snapshot -> 状态未知, switch disabled, retry alert shown.
    client
      .getQueryCache()
      .build(client, { queryKey: routingQueryOptions().queryKey })
      .setState({
        status: 'error',
        error: new ApiError('HTTP 503', 503),
        data: undefined,
        fetchStatus: 'idle',
        errorUpdatedAt: Date.now(),
        errorUpdateCount: 1,
      })

    try {
      const errorHtml = renderToStaticMarkup(
        <QueryClientProvider client={client}>
          <GeminiInstallPane />
        </QueryClientProvider>
      )
      expect(errorHtml).toContain('宿主状态与维护')
      expect(errorHtml).toContain('CRAGGemini 一键下载与安装')
      expect(errorHtml).toContain('状态未知')
      expect(errorHtml).toContain('无法读取当前路由配置')
      expect(errorHtml).toContain('重试')
      expect(errorHtml).not.toContain('>已开启<')
      expect(errorHtml).toMatch(
        /<button[^>]*disabled=""[^>]*id="gemini-default-google-search"/
      )
    } finally {
      client.clear()
    }
  })

  test('GeminiTestPanelFallback renders form-section loading skeleton with status semantics', () => {
    const html = renderToStaticMarkup(<GeminiTestPanelFallback />)
    expect(html).toContain('role="status"')
    expect(html).toContain('aria-busy="true"')
    expect(html).toContain('data-slot="skeleton"')
    expect(html).not.toContain('<input')
    expect(html).not.toContain('<textarea')
    expect(html).not.toContain('<button')
  })

  test('renders accessible live status regions for bootstrap and host bundle drift notices', () => {
    const driftClient = new QueryClient()
    driftClient.setQueryData(
      maintenanceQueryOptions.queryKey,
      baseSnapshot({
        host_bundle_version: '0.1.0',
        control_plane_version: '0.2.0',
      })
    )
    try {
      const driftHtml = renderToStaticMarkup(
        <QueryClientProvider client={driftClient}>
          <GeminiInstallPane />
        </QueryClientProvider>
      )
      expect(driftHtml).toContain('复制宿主单升命令')
      expect(driftHtml).toContain('role="status"')
    } finally {
      driftClient.clear()
    }
  })
})
