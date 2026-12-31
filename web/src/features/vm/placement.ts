import type { PreflightCheck, PreflightCheckId } from '@/types/panel-cluster'
import { isApiError } from '@/lib/api'

export const PREFLIGHT_CHECK_LABEL: Record<PreflightCheckId, string> = {
  ssh: 'SSH',
  docker: 'Docker',
  arch: '架构',
  memory: '内存',
  disk: '磁盘',
  sudo: 'sudo',
  swap: 'Swap',
  image: '镜像',
  hostd: 'hostd',
  relay: '中继',
  kvm: 'KVM',
  runtime: '运行方式',
  macos: 'macOS',
  launchd: 'launchd',
  sleep: '休眠',
  socket_path: '套接字',
  payload: '产物',
}

export type PreflightMark = 'ok' | 'fail' | 'warn'

export function preflightMark(check: Pick<PreflightCheck, 'ok' | 'level'>) {
  if (check.ok) return 'ok' as const
  return check.level === 'warn' ? ('warn' as const) : ('fail' as const)
}

export function preflightChecksFromError(error: unknown): PreflightCheck[] {
  if (!isApiError(error) || !Array.isArray(error.checks)) return []
  return error.checks.filter(
    (c): c is PreflightCheck =>
      !!c &&
      typeof c === 'object' &&
      typeof (c as PreflightCheck).id === 'string' &&
      typeof (c as PreflightCheck).ok === 'boolean' &&
      ((c as PreflightCheck).level === 'error' ||
        (c as PreflightCheck).level === 'warn')
  )
}

export function logTail(log: string | null | undefined, lines = 20): string {
  const rows = String(log || '')
    .replace(/\r\n?/g, '\n')
    .replace(/\n+$/, '')
    .split('\n')
  return rows.slice(-lines).join('\n')
}
