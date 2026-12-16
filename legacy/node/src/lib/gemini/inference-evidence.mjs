import { isPlanLimitMessage } from '../pool/quota-window.mjs'
import crypto from 'node:crypto'

// One bounded record per environment, with no request bodies, credentials or tool arguments.
export const INFERENCE_EVIDENCE_TTL_MS = 24 * 60 * 60 * 1000
const PREFIX = 'gemini_inference_evidence:'
const ID = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/
const DIGEST = /^[a-f0-9]{64}$/

export function inferenceEvidenceBinding(environment, proxyUrl) {
  if (!DIGEST.test(environment?.inference_binding || '') || !proxyUrl) return null
  return crypto
    .createHash('sha256')
    .update(
      JSON.stringify([environment.id, environment.owner_user_id ?? null, environment.inference_binding, proxyUrl]),
    )
    .digest('hex')
}

export function completedInferenceEvidence(
  result,
  { localToolDrain = false, cancelled = false, protocolComplete = true } = {},
) {
  if (!protocolComplete) return false
  if (!result || localToolDrain || cancelled || result.error || result.sawFinish !== true) return false
  if (isPlanLimitMessage(result.text || '')) return false
  if (
    ['MAX_TOKENS', 'SAFETY', 'RECITATION', 'OTHER', 'MALFORMED_FUNCTION_CALL'].includes(
      String(result.finishReason || '').toUpperCase(),
    )
  )
    return false
  if (!['stop', 'tool', 'stop_sequence'].includes(result.stopReason)) return false
  if (result.providerResult?.provider_complete === false || result.providerResult?.visible_output === false)
    return false
  // Collector output has already passed the protocol/tool contract checks. Usage alone is not evidence.
  return Boolean(result.text?.trim() || result.toolCalls?.length || result.images?.length)
}

export function createGeminiInferenceEvidence({ settingsRepo = null, now = Date.now } = {}) {
  const memory = new Map()
  const read = (id) => (settingsRepo?.get ? settingsRepo.get(PREFIX + id, null) : memory.get(id))
  return {
    record(id, binding, { model, source = 'business', finishedAt = now() } = {}) {
      if (!ID.test(id || '') || !DIGEST.test(binding || '') || !ID.test(model || '') || source !== 'business') return
      if (!Number.isFinite(finishedAt)) return
      // Telemetry failure must never change a completed business response into a retry.
      try {
        const previous = read(id)
        if (previous?.binding === binding && Date.parse(previous.finished_at) > finishedAt) return
        const record = { binding, model, source, finished_at: new Date(finishedAt).toISOString() }
        if (settingsRepo?.set) settingsRepo.set(PREFIX + id, record)
        else memory.set(id, record)
      } catch {}
    },
    view(id, binding) {
      if (!ID.test(id || '') || !binding) return null
      try {
        const record = read(id)
        if (!record || record.binding !== binding || !ID.test(record.model || '') || record.source !== 'business')
          return null
        const at = Date.parse(record.finished_at)
        if (!Number.isFinite(at) || at > now()) return null
        return {
          model: record.model,
          source: 'business',
          finished_at: record.finished_at,
          valid: record.binding === binding && now() - at < INFERENCE_EVIDENCE_TTL_MS,
          expires_at: new Date(at + INFERENCE_EVIDENCE_TTL_MS).toISOString(),
        }
      } catch {
        return null
      }
    },
  }
}
