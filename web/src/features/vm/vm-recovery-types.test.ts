import { describe, expect, it } from 'vitest'
import {
  firstFailingCheck,
  firstRecoverFailure,
  hasDiagnosisChecks,
  type Diagnosis,
  type RecoverReport,
} from './vm-recovery-types'

describe('vm-recovery-types', () => {
  it('detects whether diagnosis includes a checks array', () => {
    expect(hasDiagnosisChecks(null)).toBe(false)
    expect(
      hasDiagnosisChecks({
        ok: true,
        first_failure: null,
      } as unknown as Diagnosis)
    ).toBe(false)
    expect(
      hasDiagnosisChecks({
        vm_id: 'vm-01',
        checked_at: '2026-12-23T00:00:00.000Z',
        ok: true,
        engine: 'codex',
        placement: 'local',
        first_failure: null,
        checks: [],
      })
    ).toBe(true)
  })

  it('does not throw when failing diagnosis omits checks', () => {
    const partial = {
      ok: false,
      first_failure: 'kernel',
    } as unknown as Diagnosis
    expect(firstFailingCheck(partial)).toBeNull()
    expect(
      firstRecoverFailure({
        vm_id: 'vm-01',
        ok: false,
        duration_ms: 420,
        steps: [
          {
            id: 'stop',
            label: '关机',
            ok: true,
            code: null,
            message: '已关机',
            ms: 10,
          },
        ],
        diagnosis: partial,
      })
    ).toEqual({ code: 'kernel', message: '恢复未完成' })
  })

  it('returns the failing step or failing check when present', () => {
    const stepFail: RecoverReport = {
      vm_id: 'vm-01',
      ok: false,
      duration_ms: 85,
      steps: [
        {
          id: 'start',
          label: '开机',
          ok: false,
          code: 'proxy_unavailable',
          message: '出口代理不可用',
          ms: 85,
        },
      ],
      diagnosis: {
        vm_id: 'vm-01',
        checked_at: '2026-12-23T00:00:00.000Z',
        ok: false,
        engine: 'codex',
        placement: 'local',
        first_failure: 'egress',
        checks: [
          {
            id: 'egress',
            label: '出口代理 / 出口桥',
            status: 'error',
            code: 'proxy_blocked',
            message: '出口被策略禁用',
          },
        ],
      },
    }
    expect(firstRecoverFailure(stepFail)).toEqual({
      code: 'proxy_unavailable',
      message: '出口代理不可用',
    })

    const diagFail: RecoverReport = {
      ...stepFail,
      steps: [
        {
          id: 'start',
          label: '开机',
          ok: true,
          code: null,
          message: '已开机',
          ms: 85,
        },
      ],
    }
    expect(firstRecoverFailure(diagFail)).toEqual({
      code: 'proxy_blocked',
      message: '出口被策略禁用',
    })
  })
})
