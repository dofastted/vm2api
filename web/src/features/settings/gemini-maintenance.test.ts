import { execFileSync, spawnSync } from 'node:child_process'
import * as fs from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  buildGeminiHostUpgradeCommand,
  classifyMaintenanceSubmitError,
  geminiCheckLabels,
  geminiMaintenanceCodeLabel,
  geminiPhaseLabels,
  maintenanceQueryOptions,
  startMaintenance,
} from './gemini-maintenance'

const apiMock = vi.hoisted(() => vi.fn())

vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  api: apiMock,
}))

type QueryFn = (context: { signal: AbortSignal }) => Promise<unknown>
const queryFn = maintenanceQueryOptions.queryFn as unknown as QueryFn

afterEach(() => {
  vi.useRealTimers()
  apiMock.mockReset()
})

it.skipIf(process.platform === 'win32')(
  'checks source before writing files and pins only image installs',
  () => {
    const dir = fs.mkdtempSync(join(tmpdir(), 'gemini-sync-'))
    try {
      const git = (...args: string[]) =>
        execFileSync('git', ['-C', dir, ...args])
      const commit = () => {
        git('add', 'VERSION', 'deploy', 'scripts')
        git('commit', '--no-gpg-sign', '-qm', 'fixture')
      }
      const command = buildGeminiHostUpgradeCommand('2.0.238', dir)
      expect(command).toContain(`--dir ${dir}`)
      const run = () =>
        spawnSync('bash', ['-c', `sudo() { "$@"; }\n${command}`], {
          encoding: 'utf8',
          env: { ...process.env, PATH: `${dir}:${process.env.PATH}` },
        })
      fs.mkdirSync(join(dir, 'deploy'))
      fs.mkdirSync(join(dir, 'scripts'))
      const installer = join(dir, 'deploy/install.sh')
      const version = join(dir, 'VERSION')
      const fetcher = join(dir, 'scripts/fetch-default-gemini.py')
      fs.writeFileSync(
        join(dir, 'curl'),
        '#!/bin/sh\necho "echo downloaded" > "$4"\n',
        { mode: 0o755 }
      )
      fs.writeFileSync(installer, 'echo "local $*"\n')
      fs.writeFileSync(version, '2.0.231\n')
      fs.writeFileSync(fetcher, 'old')
      git('init', '-q')
      expect(run().stderr).toContain('请先同步 v2.0.238 源码')
      git('config', 'user.name', 'test')
      git('config', 'user.email', 'test@example.org')
      commit()
      const refused = run()
      expect(refused.status).toBe(1)
      expect(refused.stderr).toContain('请先同步 v2.0.238 源码')
      expect(fs.readFileSync(version, 'utf8')).toBe('2.0.231\n')
      expect(fs.readFileSync(installer, 'utf8')).toBe('echo "local $*"\n')

      fs.writeFileSync(version, '2.0.238\n')
      expect(run().status).toBe(1)
      fs.writeFileSync(fetcher, 'new')
      commit()
      expect(run().stdout.trim()).toBe(`local prepare-gemini --dir ${dir}`)
      fs.writeFileSync(fetcher, 'old')
      expect(run().status).toBe(1)
      expect(fs.readFileSync(fetcher, 'utf8')).toBe('old')

      fs.rmSync(join(dir, '.git'), { recursive: true })
      fs.rmSync(version)
      expect(run().stdout.trim()).toBe('downloaded')
      expect(fs.readFileSync(version, 'utf8')).toBe('2.0.238\n')
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  }
)

it('lists only the tools the Python host actually requires', () => {
  const label = geminiMaintenanceCodeLabel('gemini_oauth_tools_missing')
  expect(label).toContain('bwrap')
  expect(label).not.toMatch(/\bnode\b/)
})

describe('maintenanceQueryOptions', () => {
  it('returns the unavailable/bootstrap status as data', async () => {
    const status = {
      available: false,
      bootstrap_required: true,
      code: 'gemini_maintenance_unavailable',
    }
    apiMock.mockResolvedValue(status)
    await expect(
      queryFn({ signal: new AbortController().signal })
    ).resolves.toEqual(status)
  })

  it('fails with a timeout code instead of staying pending when the read stalls', async () => {
    vi.useFakeTimers()
    apiMock.mockImplementation(
      (_path: string, opts: RequestInit) =>
        new Promise((_resolve, reject) => {
          opts.signal?.addEventListener('abort', () =>
            reject(new DOMException('aborted', 'AbortError'))
          )
        })
    )
    const result = queryFn({ signal: new AbortController().signal })
    const assertion = expect(result).rejects.toMatchObject({
      code: 'gemini_maintenance_timeout',
    })
    await vi.advanceTimersByTimeAsync(15_000)
    await assertion
  })

  it('propagates caller cancellation without rewriting it as a timeout', async () => {
    apiMock.mockImplementation(
      (_path: string, opts: RequestInit) =>
        new Promise((_resolve, reject) => {
          opts.signal?.addEventListener('abort', () =>
            reject(new DOMException('aborted', 'AbortError'))
          )
        })
    )
    const controller = new AbortController()
    const result = queryFn({ signal: controller.signal })
    controller.abort()
    await expect(result).rejects.toMatchObject({ name: 'AbortError' })
  })

  it('does not poll maintenance status in background tabs', () => {
    expect(maintenanceQueryOptions.refetchIntervalInBackground).toBe(false)
  })
})

describe('host component sync', () => {
  const answer = (host_sync: Record<string, unknown>) => ({
    available: true,
    job: null,
    payload: { state: 'installed' },
    host_sync,
  })

  it('never sends a version and accepts answers without a job', async () => {
    apiMock.mockResolvedValue(answer({ state: 'syncing' }))
    await startMaintenance({ action: 'sync_host' })
    expect(apiMock).toHaveBeenLastCalledWith(
      '/api/panel/gemini/maintenance/jobs',
      { method: 'POST', body: '{"action":"sync_host"}' }
    )

    const update = { action: 'update_native', release_id: 'r1' } as const
    await expect(startMaintenance(update)).rejects.toThrow()
    apiMock.mockResolvedValue(answer({ state: 'syncing', queued_update: true }))
    await expect(startMaintenance(update)).resolves.toBeTruthy()
  })

  it('keeps reading while something is still going to change', () => {
    const interval = maintenanceQueryOptions.refetchInterval as unknown as (
      query: unknown
    ) => number | false
    const every = (data: unknown) => interval({ state: { data } })
    expect(every(answer({ state: 'syncing' }))).toBe(1500)
    expect(every(answer({ state: 'current', queued_update: true }))).toBe(1500)
    expect(every({ available: false, host_syncing: true })).toBe(1500)
    expect(every(answer({ state: 'waiting_idle' }))).toBe(30_000)
    expect(every(answer({ state: 'failed', gave_up: false }))).toBe(30_000)
    expect(every(answer({ state: 'failed', gave_up: true }))).toBe(false)
    expect(every(answer({ state: 'manual' }))).toBe(false)
    expect(every(answer({ state: 'current' }))).toBe(false)
  })
})

describe('agy version check labels', () => {
  it('names the check and explains each failing code', () => {
    expect(geminiCheckLabels.agy_version).toBe('Antigravity CLI 版本')
    expect(
      geminiMaintenanceCodeLabel('gemini_maintenance_agy_missing')
    ).toContain('修复安装')
    expect(
      geminiMaintenanceCodeLabel('gemini_maintenance_agy_unsupported')
    ).toContain('prepare-gemini')
  })
})

describe('force update phase labels and request payload', () => {
  it('exposes Chinese labels for draining, interrupting, verifying_health and new error codes', () => {
    expect(geminiPhaseLabels.draining).toContain('排空')
    expect(geminiPhaseLabels.interrupting).toContain('中断')
    expect(geminiPhaseLabels.verifying_health).toContain('健康')
    expect(
      geminiMaintenanceCodeLabel('gemini_maintenance_service_health_failed')
    ).toContain('回滚')
    expect(geminiMaintenanceCodeLabel('gemini_maintenance_draining')).toContain(
      '维护'
    )
  })

  it('forwards force only when explicitly true and guides force retry on busy', async () => {
    const snap = {
      available: true,
      install_dir: '/opt/vm2api',
      service: { installed: true, active: true },
      payload: {
        state: 'installed',
        version: '0.6.14',
        cli_version: '1.5.20',
        activation_required: false,
        issue: null,
      },
      releases: [],
      rollback: { available: true, version: '0.6.13' },
      checks: [],
      job: {
        id: 'j1',
        action: 'update_native',
        status: 'running',
        phase: 'draining',
        error_code: null,
        started_at: '2026-12-14T00:00:00Z',
        finished_at: null,
      },
    }
    apiMock.mockResolvedValue(snap)
    await startMaintenance({
      action: 'update_native',
      release_id: 'payload-2026.12.14-gemini-0.6.14',
      force: false,
    })
    expect(apiMock).toHaveBeenLastCalledWith(
      '/api/panel/gemini/maintenance/jobs',
      {
        method: 'POST',
        body: JSON.stringify({
          action: 'update_native',
          release_id: 'payload-2026.12.14-gemini-0.6.14',
        }),
      }
    )

    await startMaintenance({
      action: 'update_native',
      release_id: 'payload-2026.12.14-gemini-0.6.14',
      force: true,
    })
    expect(apiMock).toHaveBeenLastCalledWith(
      '/api/panel/gemini/maintenance/jobs',
      {
        method: 'POST',
        body: JSON.stringify({
          action: 'update_native',
          release_id: 'payload-2026.12.14-gemini-0.6.14',
          force: true,
        }),
      }
    )

    const { ApiError } = await import('@/lib/api')
    const busyView = classifyMaintenanceSubmitError(
      new ApiError('gemini_maintenance_busy', 409, 'gemini_maintenance_busy')
    )
    expect(busyView.detail).toContain('强制更新')
  })
})
