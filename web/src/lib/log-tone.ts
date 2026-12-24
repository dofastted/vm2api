import type { StatusTone } from '@/types/status'

export const ERROR_CLASS_TONE: Record<string, string> = {
  auth: 'caution',
  request: 'caution',
  signature: 'caution',
  rate_limit: 'caution',
  quota: 'warn',
  overloaded: 'bad',
  unavailable: 'warn',
  timeout: 'bad',
  credential: 'caution',
  proxy: 'bad',
  upstream: 'bad',
  other: 'bad',
  distill: 'caution',
  refusal: 'bad',
  gateway_protocol: 'caution',
}

export function errorClassTone(
  item: Record<string, unknown>
): StatusTone | null {
  const cls = item.error_class == null ? '' : String(item.error_class)
  const label =
    item.error_label == null || item.error_label === ''
      ? cls
      : String(item.error_label)
  if (!cls && !label) return null
  return {
    key: cls || label,
    text: label,
    cls: (cls && ERROR_CLASS_TONE[cls]) || 'bad',
    label,
  }
}
