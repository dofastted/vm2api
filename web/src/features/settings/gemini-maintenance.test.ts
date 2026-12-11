import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  geminiAgyAdvice,
  geminiCheckLabels,
  geminiMaintenanceCodeLabel,
  maintenanceQueryOptions,
  startMaintenance,
  type MaintenanceAgy,
  type MaintenanceRequest,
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

describe('startMaintenance', () => {
  const releaseId = 'payload-test'
  const cliVersion = '1.5.27'
  const mixedSelectors = {
    action: 'update_cli',
    cli_version: cliVersion,
    release_id: releaseId,
  } as const
  const rejectsMixedSelectors: typeof mixedSelectors extends MaintenanceRequest
    ? false
    : true = true
  const cases = [
    [
      'agy switch',
      { action: 'update_cli', cli_version: cliVersion },
      { cli_version: cliVersion },
    ],
    [
      'release update',
      { action: 'update_cli', release_id: releaseId },
      { release_id: releaseId },
    ],
    [
      'untyped input with both selectors',
      mixedSelectors as unknown as MaintenanceRequest,
      { cli_version: cliVersion },
    ],
  ] as const

  it('excludes mixed selectors at the type level', () => {
    expect(rejectsMixedSelectors).toBe(true)
  })

  it.each(cases)(
    'sends only the intended selector for %s',
    async (_case, request, selector) => {
      const snapshot = { available: true, job: { action: 'update_cli' } }
      apiMock.mockResolvedValue(snapshot)
      await expect(startMaintenance(request)).resolves.toBe(snapshot)
      expect(apiMock).toHaveBeenCalledExactlyOnceWith(
        '/api/panel/gemini/maintenance/jobs',
        {
          method: 'POST',
          body: JSON.stringify({ action: 'update_cli', ...selector }),
        }
      )
    }
  )

  it('still rejects a snapshot acknowledging a different job action', async () => {
    apiMock.mockResolvedValue({
      available: true,
      job: { action: 'update_native' },
    })
    await expect(
      startMaintenance({ action: 'update_cli', cli_version: cliVersion })
    ).rejects.toMatchObject({ status: 502 })
  })
})

describe('geminiAgyAdvice', () => {
  const agy: MaintenanceAgy = {
    version: '1.5.27',
    state: 'ok',
    patched: true,
    supported: true,
    default: true,
    supported_versions: ['1.5.20', '1.5.27'],
    default_version: '1.5.27',
    recommended_cli_version: null,
  }

  it('omits advice for a legacy host', () => {
    expect(geminiAgyAdvice()).toBeNull()
  })

  it('omits advice for the supported default', () => {
    expect(geminiAgyAdvice(agy)).toBeNull()
  })

  it('recommends only the fixed version when the host uses the supported fallback', () => {
    expect(
      geminiAgyAdvice({
        ...agy,
        version: '1.5.20',
        default: false,
        recommended_cli_version: '1.5.27',
      })
    ).toEqual({
      tone: 'info',
      message: '当前为受支持的 1.5.20，建议切换到固定版本 1.5.27',
      targets: ['1.5.27'],
    })
  })

  it('warns that an unpatched agy needs repair, without a version switch', () => {
    expect(
      geminiAgyAdvice({ ...agy, state: 'unpatched', patched: false })
    ).toEqual({
      tone: 'warning',
      message: expect.stringMatching(/尚未应用资格补丁.*修复安装/),
      targets: [],
    })
  })

  it('warns about strict digest rejection and offers supported versions in default-first order', () => {
    expect(
      geminiAgyAdvice({
        ...agy,
        version: null,
        state: 'unsupported',
        patched: null,
        supported: false,
        default: false,
      })
    ).toEqual({
      tone: 'warning',
      message: expect.stringMatching(
        /1\.5\.20 \/ 1\.5\.27.*内核按摘要严格匹配，推理时会被拒绝.*请切换到受支持版本/
      ),
      targets: ['1.5.27', '1.5.20'],
    })
    expect(agy.supported_versions).toEqual(['1.5.20', '1.5.27'])
  })

  it('takes the supported list and default from the snapshot so a newly supported version needs no UI change', () => {
    const advice = geminiAgyAdvice({
      ...agy,
      version: null,
      state: 'unsupported',
      patched: null,
      supported: false,
      default: false,
      supported_versions: ['1.5.28', '1.5.27', '1.5.20'],
      default_version: '1.5.28',
    })
    expect(advice?.message).toContain('1.5.28 / 1.5.27 / 1.5.20')
    expect(advice?.targets).toEqual(['1.5.28', '1.5.27', '1.5.20'])
  })

  it.each([
    ['missing', '缺少'],
    ['not_executable', '不可执行'],
  ] as const)('shows a repair-only hard-stop notice for %s', (state, issue) => {
    expect(
      geminiAgyAdvice({
        ...agy,
        version: null,
        state,
        patched: null,
        supported: false,
        default: false,
      })
    ).toEqual({
      tone: 'danger',
      message: expect.stringMatching(new RegExp(`${issue}.*修复安装`)),
      targets: [],
    })
  })

  it('labels the version check and all agy codes', () => {
    expect(geminiCheckLabels.agy_version).toBe('Antigravity CLI 版本')
    expect(geminiMaintenanceCodeLabel('gemini_agy_missing')).toContain(
      '修复安装'
    )
    expect(
      geminiMaintenanceCodeLabel('gemini_maintenance_agy_missing')
    ).toContain('修复安装')
    expect(
      geminiMaintenanceCodeLabel('gemini_maintenance_agy_unsupported')
    ).toContain('内核按摘要严格匹配，推理时会被拒绝')
    expect(
      geminiMaintenanceCodeLabel('gemini_maintenance_agy_nondefault')
    ).toContain('固定的默认版本')
    // The supported set is data-driven, so static labels must not hard-code version numbers.
    for (const code of [
      'gemini_maintenance_agy_unsupported',
      'gemini_maintenance_agy_nondefault',
    ]) {
      expect(geminiMaintenanceCodeLabel(code)).not.toMatch(/\d+\.\d+\.\d+/)
    }
    expect(
      geminiMaintenanceCodeLabel('gemini_maintenance_invalid_cli_version')
    ).toContain('版本不受支持')
  })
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
