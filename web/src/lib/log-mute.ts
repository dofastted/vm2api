import type { ErrorOwner } from '@/types/panel-logs'

const LS_LOG_MUTE = 'kin_log_muted_classes'

export const ERROR_CLASS_META: Record<
  string,
  { label: string; owner: ErrorOwner }
> = {
  auth: { label: '认证', owner: 'client' },
  request: { label: '请求格式', owner: 'client' },
  signature: { label: '思考签名', owner: 'client' },
  rate_limit: { label: '限流', owner: 'provider' },
  quota: { label: '额度', owner: 'platform' },
  overloaded: { label: '过载排队', owner: 'provider' },
  unavailable: { label: '无可用账号', owner: 'platform' },
  timeout: { label: '超时', owner: 'provider' },
  credential: { label: '凭证', owner: 'platform' },
  proxy: { label: '代理', owner: 'platform' },
  upstream: { label: '上游', owner: 'provider' },
  other: { label: '其它', owner: 'platform' },
  distill: { label: '蒸馏拦截', owner: 'platform' },
  refusal: { label: '拒答拦截', owner: 'provider' },
}

export const ERROR_CLASS_IDS = Object.keys(ERROR_CLASS_META)

export const DEFAULT_MUTED_CLASSES = ['auth']

function normalize(raw: unknown): string[] {
  const list = Array.isArray(raw) ? raw : String(raw ?? '').split(',')
  const seen = new Set<string>()
  for (const item of list) {
    const id = String(item).trim()
    if (id && id in ERROR_CLASS_META) seen.add(id)
  }
  return [...seen]
}

function readLocal(): string[] | null {
  try {
    const raw = localStorage.getItem(LS_LOG_MUTE)
    if (raw == null) return null
    const parsed: unknown = JSON.parse(raw)
    return normalize(parsed)
  } catch {
    return null
  }
}

export function resolveMutedClasses(
  serverValue?: string[] | null | undefined
): string[] {
  const local = readLocal()
  if (local) return local
  if (serverValue != null) return normalize(serverValue)
  return [...DEFAULT_MUTED_CLASSES]
}

export function writeMutedClasses(classes: string[]): void {
  try {
    localStorage.setItem(LS_LOG_MUTE, JSON.stringify(normalize(classes)))
  } catch {
    /* localStorage 不可用时静默降级为纯内存 */
  }
}

export function maskPresentedKey(raw: unknown): string {
  const value = String(raw ?? '').trim()
  if (!value) return '—'
  if (value.length <= 14) return '••••••••'
  return `${value.slice(0, 8)}••••••••${value.slice(-4)}`
}
