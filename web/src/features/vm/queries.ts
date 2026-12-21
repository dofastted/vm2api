import { useEffect, useRef } from 'react'
import { queryOptions } from '@tanstack/react-query'
import type {
  OfficialCcBootstrapPayload,
  TestModelsPayload,
  VmCreateOptions,
  Vm,
  VmCredentialResponse,
  VmDetailPayload,
  VmSeedSettings,
  VmsListResponse,
} from '@/types/panel-vm'
import type { VmKernelSwitchJob } from '@/lib/api'
import { ApiError, api, getVmCragLicense, getVmKernelSwitch } from '@/lib/api'

/** 创建表单默认规格 + 本机 KVM 能力。ACL 与 POST /vms/create 相同，租户可读。 */
export function vmCreateOptionsQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'vms', 'create-options'] as const,
    queryFn: () => api<VmCreateOptions>('/api/panel/vms/create-options'),
    staleTime: 30_000,
    refetchOnWindowFocus: false,
    retry: false,
  })
}

export function vmsListQueryOptions(refetchInterval?: number) {
  return queryOptions({
    queryKey: ['panel', 'vms'] as const,
    queryFn: async ({ signal }) => {
      const data = await api<VmsListResponse>('/api/panel/vms', { signal })
      return {
        items: data.items || [],
        pool_queue: data.pool_queue,
        main_pools: data.main_pools,
        viewer_usage: data.viewer_usage ?? null,
      }
    },
    ...(refetchInterval
      ? { refetchInterval, refetchOnWindowFocus: false }
      : {}),
  })
}

export function vmQueryOptions(id: string) {
  return queryOptions({
    queryKey: ['panel', 'vm', id] as const,
    queryFn: () =>
      api<VmDetailPayload>(`/api/panel/vms/${encodeURIComponent(id)}`),
  })
}

export type CragRuntimeVm = {
  state: 'running' | 'not_running' | 'unknown'
  ready: boolean
  quota_blocked?: true
  scope: 'host' | 'independent' | 'unknown'
  version: string | null
  active_requests: number | null
  queued: number | null
  ready_slots: number | null
}

export type CragRuntime = {
  running_vms: number
  ready_vms: number
  unknown_vms: number
  host_running_vms: number
  host_unknown_vms: number
  host_runtime_available: number | 'unlimited' | null
  host_over_limit: boolean | null
  checked_at: string
  vms: Record<string, CragRuntimeVm>
}

export type CragHostStatus = {
  ready: boolean
  target_probe_failed?: true
  /** 64 位十六进制宿主机唯一标识（CRAG 订阅与云端历史订单的唯一主身份）。 */
  host_id?: string
  /** 本机的设备标识，面板展示用。授权协议里走的仍是它派生出的 64 位 host id；
   * 这个 UUID 是同一标识的可读形式，供运维复制、报障时引用。
   *
   * 缺失表示这台机器的原始标识来源已不在（见 crag-subscription.mjs 的
   * `storedUuid`），此时不编一个出来 —— 编出来的 UUID 推不回本机 host id。 */
  device_uuid?: string
  /** 标识取自哪里：已保存的绑定、环境覆盖、网卡、挂载或 machine-id。
   * 标识类故障只有带上来源才诊断得动。 */
  identity_source?: 'saved' | 'override' | 'mac' | 'mount' | 'machine-id'
  /** The Authority rejected this host's credential and the automatic recovery
   * did not clear it. Unlike an outage, this needs the operator: most often
   * `host_id_collision`, where another machine -- typically a VPS cloned from
   * the same image, keeping its machine-id -- holds the same host id. */
  credential_recovery?: 'host_id_collision' | 'failed' | 'not_activated'
  state: 'unavailable' | 'unredeemed' | 'active' | 'expired' | 'sync_pending'
  slot_limit?: number | 'unlimited'
  expires_at?: number
  revision?: number
  sku?: string
  months?: number
  used_slots?: number
  vm_count?: number
  total_slots?: number
  enabled_slots?: number
  activated_slots?: Array<{
    vm_id: string
    scope: 'host' | 'device' | 'kernel'
    expires_at: number
  }>
  available_slots?: number | null
  available_seats?: number | 'unlimited' | null
  /** The purchased windows behind the aggregate, soonest expiry first. Each
   * voucher runs its own term and its seats add to the total, so a host holds
   * one entry per redemption plus, on an H1 host, an unlabelled baseline with
   * no `code_id`.
   *
   * Only present when it reconciles with the signed aggregate (see
   * `quotaGrants` in crag-subscription.mjs), and absent once the subscription
   * has lapsed. Note `expires_at` on the subscription is where the *soonest*
   * window ends, i.e. when the entitlement is re-signed -- not when access
   * stops: the remaining windows stay valid, the seat total just drops. */
  quota_grants?: Array<{
    code_id?: string
    expires_at: number
    /** Absent means this window is unlimited. */
    slot_limit?: number
  }>
  reclaim_pending_count?: number
  /** Running local KVM slots whose guest is not confirmed on the current host grant: the
   * guest may still hold the old grant behind a `sync-pending` fence, where the kernel
   * refuses requests. Retried every 15 s until a delivery is confirmed. */
  kvm_sync_pending?: Array<{
    vm_id: string
    state: 'unverified' | 'failed' | 'blocked'
    code: string
  }>
  reclaim_supported?: boolean
  upgrade_available?: boolean
  runtime?: CragRuntime
}

export type CragCloudOrder = {
  order_id: string
  product: string
  sku: string
  order_kind: 'purchase' | 'renewal' | 'access_pass'
  slot_limit: number | 'unlimited'
  months: number
  amount_minor: number
  subtotal_minor: number
  discount_minor: number
  access_pass_amount_minor?: number
  renewable?: boolean
  renewal_amount_minor?: number
  payment_method: string
  gateway_trade_no?: string | null
  code_id?: string | null
  renewed_from_order_id?: string | null
  original_host_id: string
  current_host_id: string
  status?: string
  active?: boolean
  paid_at: number
  granted_at?: number
  grant_expires_at?: number
  expires_at: number
  created_at: number
}

export type CragCloudVoucher = {
  code_id: string
  label?: string | null
  sku?: string | null
  slot_limit: number | 'unlimited'
  months?: number | null
  duration_days?: number | null
  redeemed_at?: number | null
  expires_at?: number | null
  revoked_at?: number | null
  order_id?: string | null
  status?: string
  active?: boolean
}

export type CragCloudOrdersResponse = {
  host_id: string
  product: string
  orders: CragCloudOrder[]
  vouchers: CragCloudVoucher[]
  total: number
  limit: number
  offset: number
}

export function cragHostStatusQueryOptions() {
  return queryOptions({
    queryKey: ['crag-host-subscription'] as const,
    queryFn: ({ signal }) =>
      api<CragHostStatus>('/api/panel/crag-subscription', { signal }),
    retry: false,
  })
}

export function cragHostOrdersQueryOptions(limit = 50, offset = 0) {
  return queryOptions({
    queryKey: ['crag-host-subscription', 'orders', limit, offset] as const,
    queryFn: ({ signal }) =>
      api<CragCloudOrdersResponse>(
        `/api/panel/crag-subscription/orders?limit=${limit}&offset=${offset}`,
        { signal }
      ),
    retry: false,
  })
}

export type GeminiHostStatus = {
  configured: boolean
  active: boolean
  product: string
  host_id: string | null
  sync_pending: boolean
  issuer_public_key_id?: string | null
  payload_key_id?: string | null
  version: number | null
  revision: number | null
  issued_at: number | null
  expires_at: number | null
  slot_limit: number | 'unlimited'
  used_slots: number | null
  available_slots: number | null
  reclaim_supported: boolean
  reclaim_pending_count?: number
  quota_grants?: Array<{
    code_id?: string
    expires_at: number
    slot_limit?: number | null
  }>
  credential_recovery?: 'host_id_collision' | 'failed' | 'not_activated'
}

export function geminiCragSubscriptionQueryOptions(sync = false) {
  return queryOptions({
    queryKey: [
      'panel',
      'gemini-environments',
      'crag-subscription',
      ...(sync ? (['sync'] as const) : ([] as const)),
    ] as const,
    queryFn: ({ signal }) =>
      api<GeminiHostStatus>(
        `/api/panel/gemini/crag-subscription${sync ? '?sync=1' : ''}`,
        { signal }
      ),
    retry: false,
  })
}

export function geminiCragOrdersQueryOptions(limit = 50, offset = 0) {
  return queryOptions({
    queryKey: [
      'panel',
      'gemini-environments',
      'crag-orders',
      limit,
      offset,
    ] as const,
    queryFn: ({ signal }) =>
      api<CragCloudOrdersResponse>(
        `/api/panel/gemini/crag-subscription/orders?limit=${limit}&offset=${offset}`,
        { signal }
      ),
    retry: false,
  })
}

export function vmCragLicenseQueryOptions(id: string) {
  return queryOptions({
    queryKey: ['panel', 'vm', id, 'crag-license'] as const,
    queryFn: () => getVmCragLicense(id),
    staleTime: 0,
    retry: false,
  })
}

export function vmKernelSwitchQueryOptions(id: string) {
  const queryKey = ['panel', 'vm-kernel-switch', id] as const
  return queryOptions({
    queryKey,
    queryFn: async ({ client, queryKey, signal }) => {
      const previous = client.getQueryData<VmKernelSwitchJob | null>(queryKey)
      const job = await getVmKernelSwitch(id, signal)
      if (!job && previous?.status === 'running') {
        throw new ApiError(
          '切换任务记录已丢失，操作可能已中断（控制面可能已重启）。请核对 VM 实际状态。',
          0,
          'kernel_switch_interrupted'
        )
      }
      return job
    },
    refetchInterval: (query) =>
      query.state.status !== 'error' && query.state.data?.status === 'running'
        ? 2000
        : false,
    refetchOnMount: 'always',
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    retry: false,
  })
}

export function vmSeedQueryOptions(id: string) {
  return queryOptions({
    queryKey: ['panel', 'vm', id, 'seed'] as const,
    queryFn: () =>
      api<VmSeedSettings>(
        `/api/panel/vms/${encodeURIComponent(id)}/seed-settings`
      ),
    refetchInterval: false,
  })
}

/** Upload audit lines only — does not share the seed form query key. */
export function vmSeedUploadLogQueryOptions(id: string) {
  return queryOptions({
    queryKey: ['panel', 'vm', id, 'seed-upload-log'] as const,
    queryFn: async () => {
      const data = await api<VmSeedSettings>(
        `/api/panel/vms/${encodeURIComponent(id)}/seed-settings?debug=1`
      )
      if (data.telemetry_log_error) {
        throw new Error('所在 VM 的原生计数记录暂不可读取')
      }
      const lines = data.telemetry_log
      return Array.isArray(lines)
        ? lines.filter(
            (line): line is string => typeof line === 'string' && line !== ''
          )
        : []
    },
    refetchInterval: false,
  })
}

export type SlotAccount = {
  id: string
  uuid?: string
  credential?: string
  key: string
}

// 轮询可暂缺账号字段。保留同槽最后一次看到的稳定标识，避免缺值丢稿或掩盖换号。
export function slotAccount(vm: Vm, previous?: SlotAccount): SlotAccount {
  const id = vm.id
  const uuid = vm.account_uuid || undefined
  const credential = vm.credential_lifecycle?.credential_key || undefined
  const newAccount = () => ({
    id,
    uuid,
    credential,
    key: JSON.stringify([id, uuid, credential]),
  })
  if (!previous || previous.id !== id) return newAccount()
  if (uuid && previous.uuid && uuid !== previous.uuid) return newAccount()
  if (credential && previous.credential && credential !== previous.credential)
    return newAccount()
  // Gemini 库存可在首次加载后才补齐凭据键。同一环境的首次补齐不代表换号。
  if (
    !vm.gemini &&
    !previous.uuid &&
    !previous.credential &&
    (uuid || credential)
  )
    return newAccount()
  if ((!uuid || previous.uuid) && (!credential || previous.credential))
    return previous
  return {
    ...previous,
    uuid: uuid ?? previous.uuid,
    credential: credential ?? previous.credential,
  }
}

export function useSlotAccount(vm: Vm | null, initial?: SlotAccount) {
  const previous = useRef(initial)
  const account = slotAccount(vm ?? { id: '' }, previous.current)
  useEffect(() => {
    previous.current = account
  }, [account])
  return account
}

export function receiptId(result: unknown, fallback: string) {
  const receipt = result as {
    vm_id?: string
    vm?: { id?: string }
    id?: string
  }
  return receipt?.vm_id || receipt?.vm?.id || receipt?.id || fallback
}

export function vmCredentialQueryOptions(
  id: string,
  enabled = true,
  account?: string
) {
  return queryOptions({
    queryKey: [
      'panel',
      'vm',
      id,
      'credential',
      ...(account ? [account] : []),
    ] as const,
    queryFn: () =>
      api<VmCredentialResponse>(
        `/api/panel/vms/${encodeURIComponent(id)}/oauth/credential`
      ),
    enabled,
    gcTime: 0,
    staleTime: 0,
  })
}

export function testModelsQueryOptions(vmId: string) {
  return queryOptions({
    queryKey: ['panel', 'test-models', vmId || ''] as const,
    queryFn: () => {
      const q = vmId ? `?vm_id=${encodeURIComponent(vmId)}` : ''
      return api<TestModelsPayload>(`/api/panel/test-models${q}`)
    },
    enabled: !!vmId,
  })
}

export function officialCcBootstrapQueryOptions(id: string, enabled = true) {
  return queryOptions({
    queryKey: ['panel', 'vm', id, 'official-cc'] as const,
    queryFn: ({ signal }) =>
      api<OfficialCcBootstrapPayload>(
        `/api/panel/vms/${encodeURIComponent(id)}/official-cc-bootstrap`,
        { signal }
      ),
    enabled,
    refetchInterval: (query) =>
      query.state.data?.status?.status === 'running' ? 2500 : false,
  })
}
