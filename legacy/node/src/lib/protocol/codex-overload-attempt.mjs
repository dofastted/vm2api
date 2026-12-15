// Only the completed hop knows which credential was used before a retry or account switch.
import { createHash } from 'node:crypto'
import { safeSlotAlias } from '../core/errors.mjs'

const overloadCodes = new Set(['server_is_overloaded', 'overloaded', 'overloaded_error', 'provider_overloaded'])

export function recordCodexOverloadAttempt(
  repo,
  result,
  { requestId, attemptNo, startedAt, ownerId, usageAccountId, slotId, slotLabel, model },
) {
  if (
    !repo ||
    !requestId ||
    !usageAccountId ||
    usageAccountId.startsWith('openai:tok:') ||
    result?.ok !== false ||
    result.transportError
  )
    return
  // A 429/503, a local cooldown, or an unknown send disposition is not evidence of upstream overload.
  const sent = result.upstreamSent ?? result.headers?.['x-kin-upstream-sent']
  if (String(sent) !== '1' || Number(result.status) === 499 || result.terminalState === 'cancelled') return
  const error = result.body?.error ?? result.body?.response?.error
  const code = result.upstreamError?.upstream_code ?? result.upstreamError?.code ?? error?.code ?? error?.type
  if (!overloadCodes.has(code)) return
  // Use the credential owner's namespace at dispatch, not the last slot or today's binding.
  // The resolved identity can include an email; never put its raw value into a notification.
  try {
    const account = createHash('sha256')
      .update(JSON.stringify(['openai', ownerId || null, usageAccountId]))
      .digest('hex')
    repo.record({
      requestId,
      attemptNo,
      vmId: slotId,
      accountId: account,
      model,
      startedAt: new Date(startedAt).toISOString(),
      completedAt: new Date().toISOString(),
      errorScope: 'codex_upstream_overload',
      errorCode: code,
      errorDetails: { slot_label: safeSlotAlias(slotLabel) || safeSlotAlias(slotId) },
      upstreamStatus: result.upstreamStatus ?? result.status,
      downstreamCommitted: result.committed === true,
      terminalState: result.committed ? 'incomplete' : 'failed',
    })
  } catch {
    // Observability must not interrupt inference or failover.
  }
}
