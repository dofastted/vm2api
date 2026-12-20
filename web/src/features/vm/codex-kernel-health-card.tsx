import type { VmKernelHealth } from '@/types/panel-vm'
import { Field } from '@/features/vm/detail-section-primitives'

function formatCodexMode(
  health?: Pick<VmKernelHealth, 'mode' | 'abi' | 'registry_state'> | null
): string | null {
  if (!health) return null
  const mode = String(health.mode || '')
    .trim()
    .toLowerCase()
  const abi = typeof health.abi === 'number' ? health.abi : null
  if (!mode && abi == null) return null

  const isShared = mode === 'shared' || abi === 2
  const base = isShared
    ? `共享守护${abi ? ` (ABI ${abi})` : ' (ABI 2)'}`
    : `单槽进程${abi ? ` (ABI ${abi})` : ' (ABI 1)'}`

  const reg = String(health.registry_state || '')
    .trim()
    .toLowerCase()
  if (isShared && reg) {
    const regLabel =
      reg === 'ready'
        ? '已就绪'
        : reg === 'reconciling'
          ? '对账中'
          : reg === 'empty'
            ? '未对账'
            : reg
    return `${base} · ${regLabel}`
  }
  return base
}

function formatAccounts(
  accounts: VmKernelHealth['accounts'] | undefined
): string {
  if (accounts == null) return '—'
  if (typeof accounts === 'number') return String(accounts)
  if (typeof accounts === 'object') {
    const total = typeof accounts.total === 'number' ? accounts.total : null
    const ready = typeof accounts.ready === 'number' ? accounts.ready : null
    const failing =
      typeof accounts.failing === 'number' ? accounts.failing : null
    const parts: string[] = []
    if (total != null) parts.push(`共 ${total}`)
    if (ready != null) parts.push(`就绪 ${ready}`)
    if (failing != null && failing > 0) parts.push(`异常 ${failing}`)
    return parts.length ? parts.join(' · ') : '—'
  }
  return '—'
}

export function CodexKernelHealthFields({
  health,
}: {
  health?:
    | (VmKernelHealth & {
        proxy_ok?: boolean | null
        accounts?:
          number | { total?: number; ready?: number; failing?: number } | null
        vm_id?: string | null
      })
    | null
}) {
  const up = Boolean(health?.reachable)
  const modeLabel = formatCodexMode(health)
  const isSharedAccounts =
    typeof health?.accounts === 'object' && health.accounts !== null
  return (
    <>
      <Field label='Codex 内核' compact>
        {up
          ? '可达'
          : health?.error_code ||
            (health?.reachable === false ? '不可达' : '未知')}
      </Field>
      {modeLabel ? (
        <Field label='运行模式' compact>
          {modeLabel}
        </Field>
      ) : null}
      <Field label='版本' compact>
        {health?.worker_version || health?.version || '—'}
      </Field>
      <Field label='SOCKS' compact>
        {health?.proxy_ok == null ? '—' : health.proxy_ok ? '已配置' : '缺失'}
      </Field>
      <Field label={isSharedAccounts ? '托管账号' : '凭证条数'} compact>
        {formatAccounts(health?.accounts)}
      </Field>
    </>
  )
}
