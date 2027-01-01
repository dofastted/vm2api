import type { QueryClient } from '@tanstack/react-query'
import { create } from 'zustand'
import { useAuthStore } from '@/stores/auth-store'
import { api } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { vmDeletePath } from '@/features/vm/delete-vm'
import { vmsListQueryOptions } from '@/features/vm/queries'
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
  batchProgress,
  checkProgress,
  liveSession,
  needsLink,
  checkRows,
  restoreRow,
  saveNewRow,
  type Progress,
} from './batch-progress'
import {
  extractBatchProxyPool,
  NO_RANDOM_PROXY_MESSAGE,
  PROXY_RANDOM,
  resolveBatchProxies,
  verifyProxy,
  type BatchProxyChoice,
} from './batch-proxy'
import { ensureBatchSlot, verifySlot, type BatchSpec } from './batch-slot'
import { trackVmWrite } from './gemini-operations'

export const SIWC_BATCH_MAX = 50
const CONCURRENCY = 3

export type SiwcNewSlotRow = Progress & {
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

type ExistingRow = SiwcRow &
  Progress & {
    waiting?: boolean
    proxyId?: string
    proxyLabel?: string
    message?: string
  }

type SiwcBatchState = {
  newRows: SiwcNewSlotRow[]
  existingRows: Record<string, ExistingRow>
}

const progress = batchProgress('siwc')
let nextSiwcKey = 0
export const useSiwcBatch = create<SiwcBatchState>()(() => {
  const restored: SiwcBatchState = { newRows: [], existingRows: {} }
  for (const row of progress.load()) {
    if (row.source === 'existing') {
      if (row.vmId)
        restored.existingRows[row.vmId] = {
          proxyId: row.proxyId ?? undefined,
          resume: liveSession(row),
          recovery: 'check',
          wasComplete: row.complete,
          wasFailed: row.failed,
          message: '正在核对原槽位',
        }
      continue
    }
    const draft = restoreRow(row)
    restored.newRows.push({
      ...draft,
      status: draft.status === 'skipped' ? 'failed' : draft.status,
      key: `siwc-${++nextSiwcKey}`,
      label: `新建槽位 ${nextSiwcKey}`,
      proxyChoice:
        row.source === 'random' ? PROXY_RANDOM : (row.proxyId ?? PROXY_RANDOM),
      proxySource: row.source,
    })
  }
  return restored
})
useSiwcBatch.subscribe(({ newRows, existingRows }) => {
  progress.save([
    ...newRows.map(saveNewRow),
    ...Object.entries(existingRows).map(([vmId, row]) => ({
      vmId,
      ...liveSession(
        row.busy || row.error ? row.resume : (row.link ?? row.resume)
      ),
      proxyId: row.proxyId ?? row.link?.proxyId ?? null,
      source: 'existing' as const,
      complete: row.done || row.wasComplete,
      failed: !!row.error || row.recovery === 'blocked' || row.wasFailed,
    })),
  ])
})

export async function reconcileSiwcBatch(key?: string) {
  const state = useSiwcBatch.getState()
  const rows = state.newRows.filter((r) =>
    key ? r.key === key && r.recovery === 'blocked' : r.recovery === 'check'
  )
  const existing = Object.entries(state.existingRows).filter(([id, r]) =>
    key ? id === key && r.recovery === 'blocked' : r.recovery === 'check'
  )
  if (!rows.length && !existing.length) return
  const keys = new Set(rows.map((r) => r.key))
  const checking = existing.map(([id, r]) => [
    id,
    { ...r, busy: true, recovery: undefined, wasComplete: undefined },
  ])
  useSiwcBatch.setState({
    newRows: state.newRows.map((r) =>
      keys.has(r.key)
        ? {
            ...r,
            status: 'running',
            recovery: undefined,
            wasComplete: undefined,
            message: '正在核对原槽位',
          }
        : r
    ),
    existingRows: { ...state.existingRows, ...Object.fromEntries(checking) },
  })
  await checkRows([
    ...rows.map((row) => async () => {
      if (!row.vmId || !newRowOf(row.key)) return
      const result = await checkProgress('siwc', row.vmId, row.proxyId, {
        failed: row.wasFailed,
      })
      const resume =
        result.status === 'waiting' ? liveSession(row.resume) : undefined
      patchNewRow(row.key, {
        ...result,
        resume: undefined,
        wasFailed: undefined,
        link: resume
          ? { ...resume, vmId: row.vmId, proxyId: row.proxyId!, authUrl: '' }
          : undefined,
        message: resume
          ? '已核对原槽位，可直接粘贴旧回调或重新生成链接'
          : result.message,
      })
    }),
    ...existing.map(([id, row]) => async () => {
      const current = useSiwcBatch.getState().existingRows[id]
      if (!current) return
      const result = await checkProgress('siwc', id, row.proxyId ?? null, {
        failed: row.wasFailed,
      })
      if (useSiwcBatch.getState().existingRows[id] !== current) return
      const resume =
        result.status === 'waiting' ? liveSession(row.resume) : undefined
      patchExistingSiwcRow(id, {
        waiting: result.status === 'waiting',
        error: result.status === 'failed' ? result.message : undefined,
        link: resume
          ? { ...resume, vmId: id, proxyId: row.proxyId, authUrl: '' }
          : undefined,
        proxyId: row.proxyId,
        proxyLabel: result.proxyLabel,
        done: result.status === 'done',
        recovery: result.recovery,
        message: resume
          ? '已核对原槽位，可直接粘贴旧回调或重新生成链接'
          : result.message,
      })
    }),
  ])
}

useAuthStore.subscribe((auth, prev) => {
  if (
    !auth.token ||
    (prev.token && (auth.token !== prev.token || auth.user !== prev.user))
  ) {
    useSiwcBatch.setState({ newRows: [], existingRows: {} })
  }
})

function newRowOf(key: string): SiwcNewSlotRow | undefined {
  return useSiwcBatch.getState().newRows.find((r) => r.key === key)
}

function patchNewRow(key: string, next: Partial<SiwcNewSlotRow>) {
  useSiwcBatch.setState((state) => ({
    newRows: state.newRows.map((r) => (r.key === key ? { ...r, ...next } : r)),
  }))
}

export function patchExistingSiwcRow(vmId: string, row: ExistingRow) {
  useSiwcBatch.setState((state) => ({
    existingRows: { ...state.existingRows, [vmId]: row },
  }))
}

export function setSiwcRowProxyChoice(key: string, choice: BatchProxyChoice) {
  const row = newRowOf(key)
  if (!row || row.recovery || row.vmId || row.status !== 'failed') return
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

async function runCreateAndLink(
  client: QueryClient,
  key: string,
  agentName: string
) {
  patchNewRow(key, { status: 'running', message: '', link: undefined })
  try {
    await trackVmWrite(client, async () => {
      const { vmId, proxyId } = await ensureBatchSlot(
        client,
        newRowOf(key),
        (next) => patchNewRow(key, next)
      )
      patchNewRow(key, { message: '生成授权链接' })
      const link = await generateSiwcLink(vmId, agentName, proxyId)
      verifyProxy(proxyId, link.proxyId)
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
      recovery: newRowOf(key)?.creating ? 'unknown' : undefined,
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

export async function startSiwcCreateBatch(
  client: QueryClient,
  agentName: string,
  proxyChoices: readonly BatchProxyChoice[],
  spec?: BatchSpec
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

  const offset = useSiwcBatch.getState().newRows.length
  const added: SiwcNewSlotRow[] = proxyChoices.map((choice, i) => {
    const res = resolved.get(String(i))!
    return {
      key: `siwc-${(nextSiwcKey += 1)}`,
      label: `新建槽位 ${offset + i + 1}`,
      spec,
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

export async function retrySiwcNewRow(
  client: QueryClient,
  row: SiwcNewSlotRow,
  agentName: string
) {
  const current = newRowOf(row.key)
  if (
    !current ||
    current.recovery ||
    current.status === 'done' ||
    current.status === 'running'
  )
    return
  if (!current.vmId) {
    patchNewRow(current.key, { status: 'running' })
    const pool = await fetchFreshProxyPool(client).catch((error: unknown) => {
      patchNewRow(current.key, {
        status: 'failed',
        message: importErrorMessage(error),
      })
    })
    if (!pool) return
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

export async function generateForExistingSlot(
  client: QueryClient,
  vmId: string,
  agentName: string,
  proxyId?: string
) {
  const cur = useSiwcBatch.getState().existingRows[vmId]
  if (cur?.busy || cur?.recovery || cur?.done) return
  const expected = cur?.proxyId ?? cur?.link?.proxyId ?? proxyId
  const working = { proxyId: expected, busy: true }
  patchExistingSiwcRow(vmId, working)
  try {
    if (!expected) throw new Error('未绑定代理')
    await verifySlot(vmId, expected)
    if (useSiwcBatch.getState().existingRows[vmId] !== working) return
    const link = await generateSiwcLink(vmId, agentName, expected)
    verifyProxy(expected, link.proxyId)
    if (useSiwcBatch.getState().existingRows[vmId] === working)
      patchExistingSiwcRow(vmId, { link, proxyId: expected })
  } catch (error) {
    if (isSiwcTermsRequiredError(error)) {
      void client.invalidateQueries({
        queryKey: siwcTermsQueryOptions().queryKey,
      })
    }
    if (useSiwcBatch.getState().existingRows[vmId] === working)
      patchExistingSiwcRow(vmId, { proxyId: expected, error: errorText(error) })
  }
}

export async function regenerateSiwcLinks(
  client: QueryClient,
  agentName: string
) {
  const { newRows, existingRows } = useSiwcBatch.getState()
  const now = Date.now()
  const jobs: (() => Promise<void>)[] = []
  for (const row of newRows) {
    if (
      !row.vmId ||
      row.recovery ||
      !needsLink(row.status, row.link?.authUrl, row.link?.expiresAt, now)
    )
      continue
    jobs.push(async () => {
      if (newRowOf(row.key) !== row) return
      await runCreateAndLink(client, row.key, agentName)
    })
  }
  for (const [id, row] of Object.entries(existingRows)) {
    if (
      row.busy ||
      row.done ||
      row.error ||
      row.recovery ||
      !(row.waiting || row.link) ||
      !needsLink('waiting', row.link?.authUrl, row.link?.expiresAt, now)
    )
      continue
    jobs.push(async () => {
      if (useSiwcBatch.getState().existingRows[id] !== row) return
      await generateForExistingSlot(
        client,
        id,
        agentName,
        row.proxyId ?? row.link?.proxyId
      )
    })
  }
  await checkRows(jobs)
  await refreshLists(client)
}

export function allSiwcLinks(state: SiwcBatchState): SiwcLink[] {
  const fromNew = state.newRows.flatMap((r) =>
    r.status === 'waiting' && r.link ? [r.link] : []
  )
  const fromExisting = Object.values(state.existingRows).flatMap((r) =>
    !r.busy && !r.done && r.link ? [r.link] : []
  )
  return [...fromNew, ...fromExisting]
}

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

  const results = await submitSiwcCallbacks(
    ready,
    (vmId, row) => {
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
        if (useSiwcBatch.getState().existingRows[vmId])
          patchExistingSiwcRow(vmId, {
            ...row,
            proxyId: state.existingRows[vmId]?.link?.proxyId,
          })
      }
    },
    async (link) => {
      const key = newRowByVmId.get(link.vmId)
      if (link.proxyId)
        await verifySlot(
          link.vmId,
          link.proxyId,
          key ? (next) => patchNewRow(key, next) : undefined
        )
    }
  )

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
    (r) =>
      Boolean(r.vmId) &&
      !r.recovery &&
      r.status !== 'done' &&
      r.status !== 'running'
  )
}

export function forgetUnknownSiwcRow(key: string) {
  useSiwcBatch.setState(({ newRows }) => ({
    newRows: newRows.filter(
      (row) => row.key !== key || row.recovery !== 'unknown' || !!row.vmId
    ),
  }))
}

export async function resetSiwcProxy(client: QueryClient, key: string) {
  const row = newRowOf(key)
  if (!row?.vmId || row.status !== 'failed' || row.recovery === 'unknown')
    return
  patchNewRow(key, {
    status: 'running',
    link: undefined,
    message: '正在核对空槽',
  })
  try {
    if (await removeEmptyNewSlot(key, true))
      patchNewRow(key, {
        status: 'failed',
        recovery: undefined,
        proxyId: null,
        proxyLabel: '未分配',
        proxyChoice: PROXY_RANDOM,
        proxyChanged: true,
        proxySource: 'random',
        message: '已清理本行空槽，请选择代理后重试',
      })
  } catch (error) {
    patchNewRow(key, {
      status: 'failed',
      message: `未清理槽位：${importErrorMessage(error)}`,
    })
  }
  await refreshLists(client)
}

async function removeEmptyNewSlot(
  key: string,
  single = false
): Promise<boolean> {
  const vmId = newRowOf(key)?.vmId
  if (!vmId) return true
  const { vm } = await api<{
    vm?: {
      id?: string
      has_token?: boolean
      has_refresh?: boolean
      siwc?: { email?: string }
    }
  }>(`/api/panel/vms/${encodeURIComponent(vmId)}?refresh=1`)
  if (!vm || newRowOf(key)?.vmId !== vmId || (single && vm.id !== vmId))
    throw new Error('无法确认原槽位，已停止删除')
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
