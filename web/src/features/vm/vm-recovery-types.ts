export type CheckStatus = 'ok' | 'warn' | 'error' | 'skip'

export type CheckId =
  | 'record'
  | 'credential'
  | 'node_link'
  | 'relay'
  | 'egress'
  | 'identity'
  | 'container'
  | 'kernel'
  | 'watchdog'
  | 'schedule'

export type DiagnosisCheck = {
  id: CheckId
  label: string
  status: CheckStatus
  code: string | null
  message: string
  detail?: Record<string, unknown>
}

export type Diagnosis = {
  vm_id: string
  checked_at: string
  ok: boolean
  engine: string | null
  placement: 'local' | 'node'
  first_failure: CheckId | null
  checks: DiagnosisCheck[]
}

export type RecoverStep = {
  id: 'node_link' | 'relay' | 'stop' | 'start' | 'watchdog_reset'
  label: string
  ok: boolean
  code: string | null
  message: string
  ms: number
}

export type RecoverReport = {
  vm_id: string
  ok: boolean
  duration_ms: number
  steps: RecoverStep[]
  diagnosis: Diagnosis
}

export function hasDiagnosisChecks(
  diagnosis: Diagnosis | null | undefined
): diagnosis is Diagnosis {
  return Boolean(diagnosis && Array.isArray(diagnosis.checks))
}

export function firstFailingCheck(
  diagnosis: Diagnosis | null | undefined
): DiagnosisCheck | null {
  if (!diagnosis || diagnosis.ok) return null
  const checks = Array.isArray(diagnosis.checks) ? diagnosis.checks : []
  return (
    checks.find((c) => c.id === diagnosis.first_failure) ??
    checks.find((c) => c.status === 'error' || c.status === 'warn') ??
    null
  )
}

export function firstRecoverFailure(report: RecoverReport): {
  code: string | null
  message: string
} {
  const steps = Array.isArray(report.steps) ? report.steps : []
  const step = steps.find((s) => !s.ok)
  if (step) return { code: step.code, message: step.message }
  const check = firstFailingCheck(report.diagnosis)
  if (check) return { code: check.code, message: check.message }
  if (report.diagnosis?.first_failure) {
    return { code: report.diagnosis.first_failure, message: '恢复未完成' }
  }
  return { code: null, message: '恢复未完成' }
}
