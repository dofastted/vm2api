import { afterEach, describe, expect, it, vi } from 'vitest'
import {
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
