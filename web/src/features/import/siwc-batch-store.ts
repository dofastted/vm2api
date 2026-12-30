import type { QueryClient } from '@tanstack/react-query'
import { create } from 'zustand'
import { useAuthStore } from '@/stores/auth-store'
import { ApiError, api, isApiError } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { VM_REGION_AUTO } from '@/features/vm/create-options'
import { vmDeletePath } from '@/features/vm/delete-vm'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import {
  vmCreateOptionsQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import {
  errorText,
  generateSiwcLink,
  isSiwcTermsRequiredError,
  matchSiwcCallbacks,
  siwcTermsQueryOptions,
  submitSiwcCallbacks,
  type SiwcLink,
  type SiwcRow,
} from '@/features/vm/siwc'
import {
  extractBatchProxyPool,
  formatCreateProxyError,
  NO_RANDOM_PROXY_MESSAGE,
  PROXY_RANDOM,
  resolveBatchProxies,
  type BatchProxyChoice,
} from './batch-proxy'
import { trackVmWrite } from './gemini-operations'

export const SIWC_BATCH_MAX = 50
const CONCURRENCY = 3

export type SiwcNewSlotRow = {
  key: string
  label: string
  status: 'running' | 'waiting' | 'done' | 'failed'
  message: string
  vmId?: string
  email?: string | null
  proxyChoice: BatchProxyChoice
  proxyId: string | null
  proxyLabel: string
  proxySource: 'random' | 'manual'
  proxyChanged?: boolean
  link?: SiwcLink
}

type SiwcBatchState = {
  newRows: SiwcNewSlotRow[]
  existingRows: Record<string, SiwcRow>
}

export const useSiwcBatch = create<SiwcBatchState>()(() => ({
  newRows: [],
  existingRows: {},
}))

useAuthStore.subscribe((auth) => {
  if (!auth.token) {
    useSiwcBatch.setState({ newRows: [], existingRows: {} })
  }
})

let nextSiwcKey = 0

function newRowOf(key: string): SiwcNewSlotRow | undefined {
  return useSiwcBatch.getState().newRows.find((r) => r.key === key)
}

function patchNewRow(key: string, next: Partial<SiwcNewSlotRow>) {
  useSiwcBatch.setState((state) => ({
    newRows: state.newRows.map((r) => (r.key === key ? { ...r, ...next } : r)),
  }))
}

export function patchExistingSiwcRow(vmId: string, row: SiwcRow) {
  useSiwcBatch.setState((state) => ({
    existingRows: { ...state.existingRows, [vmId]: row },
  }))
}

export function setSiwcRowProxyChoice(key: string, choice: BatchProxyChoice) {
  patchNewRow(key, {
    proxyChoice: choice,
    proxyChanged: true,
    proxySource: choice === PROXY_RANDOM ? 'random' : 'manual',
  })
}

async function fetchFreshProxyPool(client: QueryClient) {
  const payload = await client.fetchQuery({
    ...proxiesQueryOptions(),
    staleTime: 0,
  })
  return extractBatchProxyPool(payload)
}

async function refreshLists(client: QueryClient) {
  await Promise.all(
    [
      vmsListQueryOptions().queryKey,
      dashboardQueryOptions().queryKey,
      proxiesQueryOptions().queryKey,
    ].map((queryKey) => client.invalidateQueries({ queryKey }))
  )
}

async function createSiwcSlot(
  client: QueryClient,
  key: string
): Promise<string> {
  const row = newRowOf(key)
  if (row?.vmId) return row.vmId
  if (!row?.proxyId) throw new Error(NO_RANDOM_PROXY_MESSAGE)
  patchNewRow(key, { message: '建槽' })
  const options = await client.fetchQuery(vmCreateOptionsQueryOptions())
  const { default_locale, default_region } = normalizeVmConfig(options.vm)
  const created = await api<{
    vm: { id: string }
    allocated_proxy?: unknown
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
      proxy_id: row.proxyId,
    }),
  }).catch((error: unknown) => {
    if (isApiError(error)) {
      throw new ApiError(
        formatCreateProxyError(
          row.proxyLabel,
          error.code,
          importErrorMessage(error)
        ),
        error.status,
        { code: error.code }
      )
    }
    throw error
  })
  const vmId = created.vm.id
  patchNewRow(key, { vmId })
  if (!created.allocated_proxy) {
    await removeEmptyNewSlot(key).catch(() => undefined)
    throw new Error(
      formatCreateProxyError(
        row.proxyLabel,
        created.proxy_error,
        '没有分配到出口，请检查代理池'
      )
    )
  }
  return vmId
}

async function runCreateAndLink(
  client: QueryClient,
  key: string,
  agentName: string
) {
  patchNewRow(key, { status: 'running', message: '' })
  try {
    await trackVmWrite(client, async () => {
      const vmId = await createSiwcSlot(client, key)
      patchNewRow(key, { message: '生成授权链接' })
      const link = await generateSiwcLink(vmId, agentName)
      patchNewRow(key, { status: 'waiting', message: '', link })
    })
  } catch (error: unknown) {
    if (isSiwcTermsRequiredError(error)) {
      void client.invalidateQueries({
        queryKey: siwcTermsQueryOptions().queryKey,
      })
    }
    patchNewRow(key, {
      status: 'failed',
      message: importErrorMessage(error),
    })
  }
}

async function runNewQueue(
  client: QueryClient,
  keys: string[],
  agentName: string
) {
  const queue = [...keys]
  await Promise.all(
    Array.from({ length: Math.min(CONCURRENCY, queue.length) }, async () => {
      for (let key = queue.shift(); key; key = queue.shift()) {
        await runCreateAndLink(client, key, agentName)
      }
    })
  )
  await refreshLists(client)
}

/** 从零新建多台 GPT 槽并逐台生成 SIWC 授权链接，每台独立选代理，失败互不影响。 */
export async function startSiwcCreateBatch(
  client: QueryClient,
  agentName: string,
  proxyChoices: readonly BatchProxyChoice[]
) {
  if (proxyChoices.length > SIWC_BATCH_MAX) {
    throw new Error(`单次最多新建 ${SIWC_BATCH_MAX} 台槽`)
  }
  const pool = await fetchFreshProxyPool(client)
  const resolved = resolveBatchProxies(
    proxyChoices.map((choice, i) => ({
      key: String(i),
      choice: choice || PROXY_RANDOM,
    })),
    pool
  )

  const added: SiwcNewSlotRow[] = proxyChoices.map((choice, i) => {
    const res = resolved.get(String(i))!
    return {
      key: `siwc-${(nextSiwcKey += 1)}`,
      label: `新建槽位 ${i + 1}`,
      status: res.error ? 'failed' : 'running',
      message: res.error ?? '排队',
      proxyChoice: choice || PROXY_RANDOM,
      proxyId: res.proxyId,
      proxyLabel: res.proxyLabel,
      proxySource: res.source,
    }
  })

  useSiwcBatch.setState((state) => ({
    newRows: [...state.newRows, ...added],
  }))

  const runnable = added.filter((r) => Boolean(r.proxyId)).map((r) => r.key)
  void runNewQueue(client, runnable, agentName)
}

/** 重试新建槽：已建槽不重复建槽、只重生成链接；未建槽沿用原代理，除非用户改选。 */
export async function retrySiwcNewRow(
  client: QueryClient,
  row: SiwcNewSlotRow,
  agentName: string
) {
  const current = newRowOf(row.key) ?? row
  if (current.status === 'done') return
  if (!current.vmId) {
    const pool = await fetchFreshProxyPool(client)
    const stickyProxyId = current.proxyChanged ? null : current.proxyId
    const res = resolveBatchProxies(
      [{ key: current.key, choice: current.proxyChoice, stickyProxyId }],
      pool
    ).get(current.key)
    if (!res || res.error || !res.proxyId) {
      patchNewRow(current.key, {
        status: 'failed',
        message: res?.error ?? NO_RANDOM_PROXY_MESSAGE,
        proxyId: null,
        proxyLabel: res?.proxyLabel ?? '无可用代理',
        proxyChanged: false,
      })
      return
    }
    patchNewRow(current.key, {
      proxyId: res.proxyId,
      proxyLabel: res.proxyLabel,
      proxySource: res.source,
      proxyChanged: false,
    })
  }
  await runNewQueue(client, [current.key], agentName)
}

/** 已有空槽单独生成或重新生成 SIWC 链接。 */
export async function generateForExistingSlot(
  client: QueryClient,
  vmId: string,
  agentName: string
) {
  const cur = useSiwcBatch.getState().existingRows[vmId]
  patchExistingSiwcRow(vmId, { ...cur, busy: true })
  try {
    patchExistingSiwcRow(vmId, {
      link: await generateSiwcLink(vmId, agentName),
    })
  } catch (error) {
    if (isSiwcTermsRequiredError(error)) {
      void client.invalidateQueries({
        queryKey: siwcTermsQueryOptions().queryKey,
      })
    }
    patchExistingSiwcRow(vmId, { error: errorText(error) })
  }
}

/** 收集所有待回调的链接（新建槽 + 已有空槽）。 */
export function allSiwcLinks(state: SiwcBatchState): SiwcLink[] {
  const fromNew = state.newRows.flatMap((r) => (r.link ? [r.link] : []))
  const fromExisting = Object.values(state.existingRows).flatMap((r) =>
    r.link ? [r.link] : []
  )
  return [...fromNew, ...fromExisting]
}

/** 统一提交回调地址（覆盖新建槽与已有空槽）；仅 siwc_unavailable 保留回调供原样重试。 */
export async function submitAllSiwcCallbacks(
  client: QueryClient,
  text: string,
  now: number
): Promise<{
  done: number
  failed: number
  remainingText: string
}> {
  const state = useSiwcBatch.getState()
  const links = allSiwcLinks(state)
  const lines = matchSiwcCallbacks(text, links, now)
  const ready = lines.flatMap((line) => (line.link ? [line] : []))
  if (!ready.length) {
    return { done: 0, failed: 0, remainingText: text }
  }
  const newRowByVmId = new Map<string, string>()
  for (const r of state.newRows) {
    if (r.vmId) newRowByVmId.set(r.vmId, r.key)
  }

  let sawTermsRequired = false
  const results = await submitSiwcCallbacks(ready, (vmId, row) => {
    if (row.termsRequired) sawTermsRequired = true
    const newKey = newRowByVmId.get(vmId)
    if (newKey) {
      if (row.busy) {
        patchNewRow(newKey, { status: 'running', message: '完成授权' })
      } else if (row.done) {
        patchNewRow(newKey, {
          status: 'done',
          message: '已上号',
          link: undefined,
        })
      } else {
        patchNewRow(newKey, {
          status: row.link ? 'waiting' : 'failed',
          message: row.error ?? '授权失败',
          link: row.link,
        })
      }
    } else {
      patchExistingSiwcRow(vmId, row)
    }
  })

  if (sawTermsRequired) {
    void client.invalidateQueries({
      queryKey: siwcTermsQueryOptions().queryKey,
    })
  }

  const spent = new Set(results.filter((r) => !r.link).map((r) => r.text))
  const remainingText = text
    .split(/\s+/)
    .filter((line) => line && !spent.has(line))
    .join('\n')

  await refreshLists(client)

  const done = results.filter((r) => r.done).length
  return { done, failed: results.length - done, remainingText }
}

export function siwcLeftoverRows(
  rows: readonly SiwcNewSlotRow[]
): SiwcNewSlotRow[] {
  return rows.filter(
    (r) => Boolean(r.vmId) && r.status !== 'done' && r.status !== 'running'
  )
}

async function removeEmptyNewSlot(key: string): Promise<boolean> {
  const vmId = newRowOf(key)?.vmId
  if (!vmId) return true
  const { vm } = await api<{
    vm?: {
      has_token?: boolean
      has_refresh?: boolean
      siwc?: { email?: string }
    }
  }>(`/api/panel/vms/${encodeURIComponent(vmId)}?refresh=1`)
  if (vm?.has_token || vm?.has_refresh || vm?.siwc) {
    patchNewRow(key, {
      status: 'done',
      message: '槽里已有凭据，没有删除',
      link: undefined,
      email: vm.siwc?.email ?? null,
    })
    return false
  }
  await api(vmDeletePath(vmId), { method: 'DELETE' })
  patchNewRow(key, { vmId: undefined, link: undefined })
  return true
}

export async function removeSiwcLeftovers(client: QueryClient) {
  for (const row of siwcLeftoverRows(useSiwcBatch.getState().newRows)) {
    try {
      if ((await removeEmptyNewSlot(row.key)) && row.status === 'waiting') {
        patchNewRow(row.key, { status: 'failed', message: '已取消' })
      }
    } catch (error: unknown) {
      patchNewRow(row.key, {
        message: `空槽没删掉：${importErrorMessage(error)}`,
      })
    }
  }
  await refreshLists(client)
}
