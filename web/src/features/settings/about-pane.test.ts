import { createElement, type ReactNode } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { execFileSync } from 'node:child_process'
import * as fs from 'node:fs'
import { readFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { AppTitle } from '@/components/layout/app-title'
import { AboutPane } from './about-pane'
import {
  geminiHostUpgradeHint,
  maintenanceQueryOptions,
  type MaintenanceStatus,
} from './gemini-maintenance'
import {
  changelogQueryOptions,
  versionQueryOptions,
  type ReleaseStatus,
} from './queries'

vi.mock('@tanstack/react-router', () => ({
  Link: ({
    children,
    to,
    params,
    hash,
    title,
    className,
  }: {
    children?: ReactNode
    to: string
    params?: Record<string, string>
    hash?: string
    title?: string
    className?: string
  }) => {
    let href = to
    if (params) {
      for (const [k, v] of Object.entries(params)) {
        href = href.replace(`$${k}`, v)
      }
    }
    if (hash) href = `${href}#${hash}`
    return createElement('a', { href, title, className }, children)
  },
}))

vi.mock('@/components/ui/sidebar', () => ({
  SidebarMenu: ({ children }: { children?: ReactNode }) =>
    createElement('ul', null, children),
  SidebarMenuItem: ({
    children,
    className,
  }: {
    children?: ReactNode
    className?: string
  }) => createElement('li', { className }, children),
  useSidebar: () => ({
    setOpenMobile: () => {},
    toggleSidebar: () => {},
  }),
}))

function renderStatus(
  overrides: Partial<ReleaseStatus>,
  host?: MaintenanceStatus
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  if (host) client.setQueryData(maintenanceQueryOptions.queryKey, host)
  client.setQueryData(versionQueryOptions().queryKey, {
    current: '1.3.179',
    current_tag: 'v1.3.179',
    latest: '1.3.179',
    latest_tag: 'v1.3.179',
    update_available: false,
    check_status: 'ok',
    html_url: '',
    published_at: null,
    name: null,
    notes: '',
    needs_wrap_cli_sync: false,
    upgrade_command: '',
    check_command: '',
    repo: 'dofastted/vm2api',
    source_error: null,
    changelog: [],
    ...overrides,
  })
  client.setQueryData(changelogQueryOptions().queryKey, {
    current: '1.3.179',
    current_tag: 'v1.3.179',
    entries: [],
  })
  try {
    return renderToStaticMarkup(
      createElement(QueryClientProvider, { client }, createElement(AboutPane))
    )
  } finally {
    client.clear()
  }
}

describe('release check display', () => {
  it('offers a confirmed force release only for an ended helper or an expired orphan', () => {
    const maintenance = {
      mode: 'upgrade' as const,
      in_flight: 0,
      busy_slots: [],
      timed_out: false,
      message: '维护中',
      lease_expired: true,
    }
    const upgrade = {
      state: 'running' as const,
      target: 'v1.3.180',
      exit_code: null,
      log_command: '',
    }
    expect(renderStatus({ maintenance, upgrade })).not.toContain('强制恢复放行')
    expect(
      renderStatus({ maintenance: { ...maintenance, lease_expired: false } })
    ).not.toContain('强制恢复放行')
    expect(
      renderStatus({ maintenance, upgrade: { ...upgrade, state: 'failed' } })
    ).toContain('强制恢复放行')
    expect(renderStatus({ maintenance })).toContain('强制恢复放行')
  })

  it('shows the current drain count, busy slots and the manual maintenance action', () => {
    const html = renderStatus({
      maintenance: {
        mode: 'manual',
        in_flight: 3,
        busy_slots: ['vm-01'],
        message: '请稍后回来',
        timed_out: false,
      },
    })
    expect(html).toContain('在途 3')
    expect(html).toContain('vm-01')
    expect(html).toContain('请稍后回来')
    expect(html).toContain('恢复放行')
  })

  it('never labels a failed check as up to date (including older API responses)', () => {
    const html = renderStatus({ source_error: 'github_http_503' })
    expect(html).not.toContain('已是最新')
    expect(html).toContain('检查失败')
  })

  it('does not advertise a cached update or enable upgrade when refresh failed', () => {
    const html = renderStatus({
      source_error: 'offline',
      update_available: true,
      latest_tag: 'v1.3.180',
    })
    expect(html).not.toContain('有更新')
    expect(html).not.toContain('已是最新')
    expect(html).toMatch(
      /<button[^>]*disabled=""[^>]*>(?:(?!<\/button>)[\s\S])*从面板发起/
    )
  })

  it('continues to show successful up-to-date and newer-release results', () => {
    expect(renderStatus({})).toContain('已是最新')
    expect(
      renderStatus({ update_available: true, latest_tag: 'v1.3.180' })
    ).toContain('有更新')
  })

  it('describes cluster slot refresh with kin-egress instead of obsolete Go telemetry', () => {
    const html = renderStatus({})
    expect(html).toContain('cli-node 与 kin-egress')
    expect(html).not.toContain('kin-worker')
    expect(html).not.toContain('Go 遥测')
  })

  it('keeps the slot rebuild dialogs free of the retired Go telemetry wording', () => {
    for (const file of [
      '../fleet/fleet-dialogs.tsx',
      '../vm/detail-page.tsx',
      '../vm/vm-slot-dialogs.tsx',
    ]) {
      const source = readFileSync(new URL(file, import.meta.url), 'utf8')
      expect(source, file).not.toMatch(/Go\s+遥测/)
    }
  })

  it('uses kernel sync copy instead of legacy wrap-cli wording while noting the compatible API route', () => {
    const html = renderStatus({ needs_wrap_cli_sync: true })
    expect(html).toContain('需要重装槽内 kernel')
    expect(html).toContain('/api/panel/wrap-cli/sync')
    expect(html).toContain('前往内核页重装')
    expect(html).toContain('href="/wrap"')
    expect(html).not.toContain('>wrap-cli/sync<')
  })

  it('surfaces changelog load error instead of showing empty release notes copy', async () => {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, retryOnMount: false } },
    })
    client.setQueryData(versionQueryOptions().queryKey, {
      current: '1.3.179',
      current_tag: 'v1.3.179',
      latest: '1.3.179',
      latest_tag: 'v1.3.179',
      update_available: false,
      check_status: 'ok',
      html_url: '',
      published_at: null,
      name: null,
      notes: '',
      needs_wrap_cli_sync: false,
      upgrade_command: '',
      check_command: '',
      repo: 'dofastted/vm2api',
      source_error: null,
      changelog: [],
    })
    await client.prefetchQuery({
      queryKey: changelogQueryOptions().queryKey,
      queryFn: () => Promise.reject(new Error('changelog 502')),
      retry: false,
    })
    try {
      const html = renderToStaticMarkup(
        createElement(QueryClientProvider, { client }, createElement(AboutPane))
      )
      expect(html).toContain('role="alert"')
      expect(html).toContain('无法读取 Changelog：changelog 502')
      expect(html).not.toContain('没有比当前版本更新的条目')
    } finally {
      client.clear()
    }
  })

  it('shows common failure causes and log command when an in-panel upgrade failed', () => {
    const html = renderStatus({
      update_available: true,
      latest: '2.0.149',
      latest_tag: 'v2.0.149',
      upgrade: {
        state: 'failed',
        target: 'v2.0.149',
        exit_code: 1,
        log_command: 'docker logs vm2api-upgrade-vm2api',
      },
    })
    expect(html).toContain('更新失败（v2.0.149）')
    expect(html).toContain('GHCR')
    expect(html).toContain('docker-compose.yml')
    expect(html).toContain('docker logs vm2api-upgrade-vm2api')
  })

  async function renderUpgradePollError(lastSuccessMs: number) {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false, retryOnMount: false } },
    })
    client.setQueryData(
      versionQueryOptions().queryKey,
      {
        current: '2.0.148',
        current_tag: 'v2.0.148',
        latest: '2.0.149',
        latest_tag: 'v2.0.149',
        update_available: true,
        check_status: 'ok',
        html_url: '',
        published_at: null,
        name: null,
        notes: '',
        needs_wrap_cli_sync: false,
        upgrade_command: '',
        check_command: '',
        repo: 'dofastted/vm2api',
        source_error: null,
        changelog: [],
        upgrade: {
          state: 'running',
          target: 'v2.0.149',
          exit_code: null,
          log_command: 'docker logs vm2api-upgrade-vm2api',
        },
      },
      { updatedAt: lastSuccessMs }
    )
    client.setQueryData(changelogQueryOptions().queryKey, {
      current: '2.0.148',
      current_tag: 'v2.0.148',
      entries: [],
    })
    await client.prefetchQuery({
      queryKey: versionQueryOptions().queryKey,
      queryFn: () => Promise.reject(new Error('HTTP 502')),
      retry: false,
    })
    try {
      return renderToStaticMarkup(
        createElement(QueryClientProvider, { client }, createElement(AboutPane))
      )
    } finally {
      client.clear()
    }
  }

  it('treats transient version polling errors during an active upgrade as restarting instead of check failure', async () => {
    const html = await renderUpgradePollError(Date.now())
    expect(html).toContain('正在更新到 v2.0.149')
    expect(html).toContain('控制面正在重启')
    expect(html).toContain('502')
    expect(html).not.toContain('检查失败')
  })

  it('stops calling polling errors a restart once the control plane has been unreachable for over five minutes', async () => {
    const html = await renderUpgradePollError(Date.now() - 6 * 60 * 1000)
    expect(html).toContain('正在更新到 v2.0.149')
    expect(html).toContain('无法读取版本')
    expect(html.split('检查失败').length - 1).toBe(2)
    expect(html).not.toContain('控制面正在重启')
  })

  it('does not tell source installs that the in-panel upgrade leaves docker-compose.yml alone', () => {
    const html = renderStatus({
      update_available: true,
      latest: '2.0.149',
      latest_tag: 'v2.0.149',
      upgrade: {
        state: 'failed',
        target: 'v2.0.149',
        exit_code: 1,
        log_command: 'docker logs vm2api-upgrade-vm2api',
      },
    })
    expect(html).toContain('镜像安装的面板升级不会更新')
    expect(html).not.toContain('（面板升级不会更新')
  })
})

const hostBundle = (code: string | null) => ({
  checks: [
    {
      id: 'host_bundle',
      state: code === 'gemini_host_bundle_outdated' ? 'warning' : 'pass',
      code,
    },
  ],
})
const outdated = hostBundle('gemini_host_bundle_outdated')

function hostSnapshot(
  host: string | null,
  extra: Record<string, unknown> = {}
): MaintenanceStatus {
  return {
    available: true,
    install_dir: '/srv/vm2api',
    service: { installed: true, active: true },
    payload: {
      state: 'installed',
      version: '0.6.52',
      cli_version: '1.6.0',
      activation_required: false,
      issue: null,
    },
    releases: [],
    rollback: { available: false, version: null },
    checks: [],
    job: null,
    host_bundle_version: host,
    control_plane_version: '2.0.262',
    ...extra,
  } as MaintenanceStatus
}

const unreachable = (host_installed?: boolean | null): MaintenanceStatus => ({
  available: false,
  bootstrap_required: true,
  code: 'gemini_maintenance_unavailable',
  ...(host_installed === undefined ? {} : { host_installed }),
})

const upgraded = (state: 'running' | 'succeeded' | 'failed' = 'succeeded') => ({
  upgrade: {
    state,
    target: 'v2.0.262',
    exit_code: state === 'succeeded' ? 0 : null,
    log_command: 'docker logs vm2api-upgrade-vm2api',
  },
})

describe('Google host notice in the panel upgrade result', () => {
  it('says the host is behind and gives the command for the real directory', () => {
    for (const state of ['succeeded', 'failed'] as const) {
      const html = renderStatus(
        upgraded(state),
        hostSnapshot('2.0.261', outdated)
      )
      expect(html).toContain('Google 宿主还没更新')
      expect(html).toContain('v2.0.261')
      expect(html).toContain('cd /srv/vm2api')
      expect(html).toContain('prepare-gemini --dir /srv/vm2api')
      expect(html).not.toContain('/opt/vm2api')
    }
  })

  it('says an update that blocks nothing can wait', () => {
    const html = renderStatus(
      upgraded(),
      hostSnapshot('2.0.261', hostBundle('gemini_host_bundle_update_available'))
    )
    expect(html).toContain('Google 宿主脚本有更新')
    expect(html).toContain('不影响使用')
    expect(html).not.toContain('还没更新')
    expect(html).not.toContain('不能安装')
  })

  it('asks for nothing while the control plane syncs the host by itself', () => {
    const synced = (host_sync: Record<string, unknown>) =>
      renderStatus(
        upgraded(),
        hostSnapshot('2.0.261', { ...outdated, host_sync })
      )
    const syncing = synced({ state: 'syncing' })
    expect(syncing).toContain('正在同步宿主组件')
    expect(syncing).not.toContain('prepare-gemini')
    const failed = synced({
      state: 'failed',
      reason: 'gemini_maintenance_sync_apply_failed',
    })
    expect(failed).toContain('已恢复旧版本')
    expect(failed).toContain('prepare-gemini --dir /srv/vm2api')
  })

  it('stays quiet when current, not installed, still upgrading or never upgraded', () => {
    for (const html of [
      renderStatus(upgraded(), hostSnapshot('2.0.261', hostBundle(null))),
      renderStatus(upgraded(), unreachable(false)),
      renderStatus(upgraded('running'), hostSnapshot('2.0.261', outdated)),
      renderStatus({}, hostSnapshot('2.0.261', outdated)),
    ]) {
      expect(html).not.toContain('Google 宿主')
    }
  })

  it('says it cannot tell, never that a command is needed', () => {
    for (const host of [
      unreachable(true),
      unreachable(null),
      hostSnapshot('2.0.261'),
    ]) {
      const html = renderStatus(upgraded(), host)
      expect(html).toContain('无法确认')
      expect(html).not.toContain('还没更新')
      expect(html).not.toContain('prepare-gemini')
    }
    expect(renderStatus(upgraded(), unreachable(true))).toContain(
      'systemctl status vm2api-gemini-maintenance.service'
    )
    expect(geminiHostUpgradeHint(undefined, true)?.kind).toBe('unknown')
  })

  it('ignores an answer without the new field (older control plane)', () => {
    expect(renderStatus(upgraded(), unreachable())).not.toContain('Google 宿主')
    expect(geminiHostUpgradeHint(undefined, false)).toBeNull()
  })

  it('does not guess the directory when the host does not report it', () => {
    const html = renderStatus(
      upgraded(),
      hostSnapshot('2.0.261', { ...outdated, install_dir: null })
    )
    expect(html).toContain('Google 宿主还没更新')
    expect(html).not.toContain('prepare-gemini')
    expect(html).not.toContain('/opt/vm2api')
  })

  it.skipIf(process.platform === 'win32')(
    'never runs an installer that the upgrade failed to replace',
    () => {
      const dir = fs.mkdtempSync(join(tmpdir(), 'gemini-hint-'))
      try {
        fs.mkdirSync(join(dir, 'deploy'))
        fs.writeFileSync(join(dir, 'deploy/install.sh'), 'echo "old $*"\n')
        fs.writeFileSync(
          join(dir, 'curl'),
          '#!/bin/sh\necho \'echo "downloaded $*"\' > "$4"\n',
          { mode: 0o755 }
        )
        const hint = geminiHostUpgradeHint(
          hostSnapshot('2.0.261', { ...outdated, install_dir: dir }),
          false
        )
        if (hint?.kind !== 'outdated' || !hint.command) {
          throw new Error('expected a command')
        }
        const output = execFileSync(
          'bash',
          ['-c', `sudo() { "$@"; }\n${hint.command}`],
          {
            encoding: 'utf8',
            env: { ...process.env, PATH: `${dir}:${process.env.PATH}` },
          }
        )
        expect(output).toBe(`downloaded prepare-gemini --dir ${dir}\n`)
      } finally {
        fs.rmSync(dir, { recursive: true, force: true })
      }
    }
  )

  it('offers one-click host sync, maintenance link, and collapsible manual fallback when sync is supported', () => {
    const html = renderStatus(
      upgraded(),
      hostSnapshot('2.0.261', {
        ...outdated,
        host_sync: {
          state: 'failed',
          reason: 'gemini_maintenance_sync_apply_failed',
          runtime: 'pending',
          stage: 'maintenance',
          phase: null,
          gave_up: true,
          queued_update: false,
          queue_error: null,
        },
      })
    )
    expect(html).toContain('立即同步宿主脚本')
    expect(html).toContain('前往宿主维护')
    expect(html).toContain('href="/settings/google-host#gemini-maintenance"')
    expect(html).toContain('<details')
    expect(html).toContain('查看手动同步命令（备用）')
    expect(html).toContain('prepare-gemini --dir /srv/vm2api')
  })

  it('links to host maintenance even when only manual sync is available', () => {
    const html = renderStatus(upgraded(), hostSnapshot('2.0.261', outdated))
    expect(html).not.toContain('立即同步宿主脚本')
    expect(html).toContain('前往宿主维护')
    expect(html).toContain('href="/settings/google-host#gemini-maintenance"')
  })

  it('disables one-click host sync when another maintenance job is running', () => {
    const html = renderStatus(
      upgraded(),
      hostSnapshot('2.0.261', {
        ...outdated,
        job: {
          id: 'job-running',
          action: 'diagnose',
          status: 'running',
          phase: 'checking',
          error_code: null,
          started_at: '2026-12-31T00:00:00Z',
          finished_at: null,
        },
        host_sync: {
          state: 'failed',
          reason: 'gemini_maintenance_sync_apply_failed',
          runtime: 'pending',
          stage: 'maintenance',
          phase: null,
          gave_up: true,
          queued_update: false,
          queue_error: null,
        },
      })
    )
    expect(html).toMatch(
      /<button[^>]*disabled=""[^>]*>(?:(?!<\/button>)[\s\S])*立即同步宿主脚本/
    )
  })
})

describe('sidebar version and update links', () => {
  function renderTitle(canOpenSettings: boolean) {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    client.setQueryData(['github-latest-release'], {
      version: '2.0.290',
      url: 'https://github.com/dofastted/vm2api/releases/tag/v2.0.290',
    })
    try {
      return renderToStaticMarkup(
        createElement(
          QueryClientProvider,
          { client },
          createElement(AppTitle, {
            version: 'v2.0.289',
            canOpenSettings,
          } as { version?: string; canOpenSettings?: boolean })
        )
      )
    } finally {
      client.clear()
    }
  }

  it('routes VersionChip and UpdateNotice to in-console /settings/about when user can open settings', () => {
    const html = renderTitle(true)
    expect(html).toContain('v2.0.289')
    expect(html).toContain('现在有更新')
    expect(html).toContain('href="/settings/about"')
    expect(html).not.toContain('releases/tag/v2.0.289')
    expect(html).not.toContain('releases/tag/v2.0.290')
  })

  it('falls back to external GitHub release links when user cannot open settings', () => {
    const html = renderTitle(false)
    expect(html).toContain('releases/tag/v2.0.289')
    expect(html).toContain('releases/tag/v2.0.290')
    expect(html).not.toContain('href="/settings/about"')
  })
})
