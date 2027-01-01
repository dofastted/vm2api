import type { QueryClient } from '@tanstack/react-query'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import { api, ApiError, isApiError } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { VM_REGION_AUTO } from '@/features/vm/create-options'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import {
  batchProxyDisplayLabel,
  formatCreateProxyError,
  NO_RANDOM_PROXY_MESSAGE,
  verifyProxy,
} from './batch-proxy'

export type BatchSpec = { locale?: string; region?: string }

type Selection = {
  spec?: BatchSpec
  vmId?: string
  proxyId: string | null
  proxyLabel: string
  proxyChanged?: boolean
}
type Update = (next: {
  spec?: BatchSpec
  creating?: boolean
  vmId?: string
  proxyLabel?: string
  message?: string
}) => void

export async function verifySlot(
  vmId: string,
  expected: string | null,
  update?: Update
) {
  const { vm } = await api<{ vm?: Vm }>(
    `/api/panel/vms/${encodeURIComponent(vmId)}?refresh=1`
  )
  if (!vm || (vm.id && vm.id !== vmId))
    throw new Error('槽位信息不匹配，请重新核对')
  const id = vm?.proxy_id || vm?.proxy?.id
  update?.({
    proxyLabel: id ? batchProxyDisplayLabel(vm?.proxy, id) : '未绑定代理',
  })
  verifyProxy(expected, id)
  if (vm?.proxy?.id) verifyProxy(expected, vm.proxy.id)
  return vm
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
  const locale = row.spec?.locale || default_locale
  const region = row.spec?.region || default_region
  update({ spec: { locale, region }, creating: true })
  const created = await api<{
    vm: { id: string }
    allocated_proxy?: VmProxySnap
    proxy_error?: string
  }>('/api/panel/vms/create', {
    method: 'POST',
    body: JSON.stringify({
      locale,
      region: region === VM_REGION_AUTO ? undefined : region,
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
    if (error.status >= 400 && error.status < 500) update({ creating: false })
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
    creating: false,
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
