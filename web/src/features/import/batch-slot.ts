import type { QueryClient } from '@tanstack/react-query'
import type { VmProxySnap } from '@/types/panel-vm'
import { toast } from 'sonner'
import { useAuthStore } from '@/stores/auth-store'
import { api, ApiError, isApiError } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { LS_BASE } from '@/lib/session'
import { VM_REGION_AUTO } from '@/features/vm/create-options'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import {
  batchProxyDisplayLabel,
  formatCreateProxyError,
  NO_RANDOM_PROXY_MESSAGE,
  verifyProxy,
} from './batch-proxy'

type Selection = {
  vmId?: string
  proxyId: string | null
  proxyLabel: string
  proxyChanged?: boolean
}
type Update = (next: {
  vmId?: string
  proxyLabel?: string
  message?: string
}) => void

type PendingLogin = {
  vmId: string
  proxyId: string
  sessionId: string
  state: string
  expiresAt: number
  source: 'manual' | 'random' | 'existing'
}

export function pendingLogins(kind: 'codex' | 'siwc') {
  const key = `vm2api.import.${kind}.pending`
  const owner = () => {
    const { token, user } = useAuthStore.getState()
    return token && user ? [localStorage.getItem(LS_BASE), user] : null
  }
  function load(): PendingLogin[] {
    try {
      if (typeof sessionStorage === 'undefined' || !owner()) return []
      const saved = JSON.parse(sessionStorage.getItem(key) || 'null')
      if (
        !Array.isArray(saved?.links) ||
        JSON.stringify(saved.owner) !== JSON.stringify(owner())
      )
        return []
      return saved.links.filter(
        (l: PendingLogin) =>
          l &&
          l.expiresAt > Date.now() &&
          [l.vmId, l.proxyId, l.sessionId, l.state].every(
            (v) => typeof v === 'string' && v.length > 0
          ) &&
          ['manual', 'random', 'existing'].includes(l.source)
      )
    } catch {
      toast.warning('无法恢复本标签页的待登录槽位，请重新生成授权链接')
      return []
    }
  }
  function save(links: PendingLogin[]) {
    try {
      if (typeof sessionStorage === 'undefined') return
      const user = owner()
      if (!user || !links.length) sessionStorage.removeItem(key)
      else
        sessionStorage.setItem(
          key,
          JSON.stringify({
            owner: user,
            links: links.map(
              ({ vmId, proxyId, sessionId, state, expiresAt, source }) => ({
                vmId,
                proxyId,
                sessionId,
                state,
                expiresAt,
                source,
              })
            ),
          })
        )
    } catch {
      toast.warning('浏览器无法保存登录进度，请在刷新前完成授权', { id: key })
    }
  }
  return { load, save }
}

export async function verifySlot(
  vmId: string,
  expected: string | null,
  update?: Update
) {
  const { vm } = await api<{ vm?: { proxy_id?: string; proxy?: VmProxySnap } }>(
    `/api/panel/vms/${encodeURIComponent(vmId)}?refresh=1`
  )
  const id = vm?.proxy_id || vm?.proxy?.id
  update?.({
    proxyLabel: id ? batchProxyDisplayLabel(vm?.proxy, id) : '未绑定代理',
  })
  verifyProxy(expected, id)
  if (vm?.proxy?.id) verifyProxy(expected, vm.proxy.id)
}

export async function ensureBatchSlot(
  client: QueryClient,
  row: Selection | undefined,
  update: Update
) {
  if (!row?.proxyId) throw new Error(NO_RANDOM_PROXY_MESSAGE)
  const proxyId = row.proxyId
  if (row.vmId) {
    if (row.proxyChanged) throw new Error('请先清理空槽，再改选代理重试。')
    await verifySlot(row.vmId, proxyId, update)
    return { vmId: row.vmId, proxyId }
  }
  update({ message: '建槽' })
  const options = await client.fetchQuery(vmCreateOptionsQueryOptions())
  const { default_locale, default_region } = normalizeVmConfig(options.vm)
  const created = await api<{
    vm: { id: string }
    allocated_proxy?: VmProxySnap
    proxy_error?: string
  }>('/api/panel/vms/create', {
    method: 'POST',
    body: JSON.stringify({
      locale: default_locale,
      region: default_region === VM_REGION_AUTO ? undefined : default_region,
      start: false,
      auto_allocate_proxy: false,
      require_proxy: true,
      activate: false,
      platform: 'openai',
      family: 'codex',
      runtime_type: 'host',
      proxy_id: proxyId,
    }),
  }).catch((error: unknown) => {
    if (!isApiError(error)) throw error
    throw new ApiError(
      formatCreateProxyError(
        row.proxyLabel,
        error.code,
        importErrorMessage(error)
      ),
      error.status,
      { code: error.code }
    )
  })
  const vmId = created.vm.id
  const bound = created.allocated_proxy
  update({
    vmId,
    proxyLabel: bound?.id
      ? batchProxyDisplayLabel(bound, bound.id)
      : '未绑定代理',
  })
  if (!bound?.id)
    throw new Error(
      formatCreateProxyError(
        row.proxyLabel,
        created.proxy_error,
        '没有分配到出口，请检查代理池'
      )
    )
  verifyProxy(proxyId, bound.id)
  return { vmId, proxyId }
}
