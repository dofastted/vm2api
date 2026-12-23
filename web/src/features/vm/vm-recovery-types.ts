export type CheckStatus = 'ok' | 'warn' | 'error' | 'skip'

export type CheckId =
  | 'record'
  | 'credential'
  | 'node_link'
  | 'relay'
  | 'egress'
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
  // Rust SlotRuntime may return only { ok } here. Detailed checks come from
  // GET /diagnose and must not be replaced with this compact result.
  diagnosis: Pick<Diagnosis, 'ok'> & Partial<Omit<Diagnosis, 'ok'>>
}

export function hasDiagnosisChecks(
  diagnosis: RecoverReport['diagnosis'] | null | undefined
): diagnosis is Diagnosis {
  return !!diagnosis && Array.isArray(diagnosis.checks)
}

export function firstFailingCheck(diagnosis: Diagnosis): DiagnosisCheck | null {
  if (diagnosis.ok) return null
  return (
    diagnosis.checks.find((c) => c.id === diagnosis.first_failure) ??
    diagnosis.checks.find((c) => c.status === 'error' || c.status === 'warn') ??
    null
  )
}

export function firstRecoverFailure(report: RecoverReport): {
  code: string | null
  message: string
} {
  const step = report.steps.find((s) => !s.ok)
  if (step) return { code: step.code, message: step.message }
  const check = hasDiagnosisChecks(report.diagnosis)
    ? firstFailingCheck(report.diagnosis)
    : null
  if (check) return { code: check.code, message: check.message }
  return { code: null, message: '恢复未完成' }
}
