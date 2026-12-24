import { createElement } from 'react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { readFileSync } from 'node:fs'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { AboutPane } from './about-pane'
import {
  changelogQueryOptions,
  versionQueryOptions,
  type ReleaseStatus,
} from './queries'

function renderStatus(overrides: Partial<ReleaseStatus>) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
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

  it('describes cluster slot refresh with kin-worker / kin-egress instead of obsolete Go telemetry', () => {
    const html = renderStatus({})
    expect(html).toContain('kin-worker / kin-egress')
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

  it('shows PG18 migration/keep-SQLite commands and disables in-panel upgrade when pg_migration_required is true', () => {
    const html = renderStatus({
      update_available: true,
      latest: '2.0.0',
      latest_tag: 'v2.0.0',
      db_engine: 'sqlite',
      pg_migration_required: true,
      pg_only_min_version: '2.0.0',
      sqlite_last_tag: 'v1.5.160',
      migrate_pg_command:
        'curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg --version v2.0.0',
      keep_sqlite_command:
        'curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --keep-sqlite',
    })
    expect(html).toContain('需要先迁移至 PostgreSQL 18 + Redis 8')
    expect(html).toContain('--migrate-pg --version v2.0.0')
    expect(html).toContain('--keep-sqlite')
    expect(html).toContain('v1.5.160')
    expect(html).toMatch(
      /<button[^>]*disabled=""[^>]*>(?:(?!<\/button>)[\s\S])*从面板发起/
    )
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

  // An in-panel upgrade is running and every version poll since `lastSuccessMs` ago has failed with a 502.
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
    // both the error alert (with its message) and the "GitHub 最新" badge come back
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
