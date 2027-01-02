import type { QueryClient } from '@tanstack/react-query'
import { create } from 'zustand'
import { useAuthStore } from '@/stores/auth-store'
import { api, isApiError } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { vmDeletePath } from '@/features/vm/delete-vm'
import { bootOutcome } from '@/features/vm/lifecycle/start-and-reset'
import { vmsListQueryOptions } from '@/features/vm/queries'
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

export const CODEX_BATCH_MAX = 200
const CONCURRENCY = 3
const MAX_TEXT_BYTES = 6 * 1024 * 1024

export type CodexSource = { name: string; text: string }

export type CodexPreviewItem = {
  source: number
  pointer: string
  status: 'ready' | 'exists' | 'duplicate' | 'invalid'
  message?: string
  email?: string | null
}

export type CodexPreview = { sources: CodexSource[]; items: CodexPreviewItem[] }

type BatchMethod = 'oauth' | 'file'

export type BatchRow = Progress & {
  key: string
  method: BatchMethod
  label: string
  status: 'running' | 'waiting' | 'done' | 'skipped' | 'failed'
  message: string
  vmId?: string
  credentialed?: boolean
  proxyChoice: BatchProxyChoice
  proxyId: string | null
  proxyLabel: string
  proxySource: 'random' | 'manual'
  proxyChanged?: boolean
  auth?: unknown
  link?: { sessionId: string; state: string; url: string; expiresAt: number }
}

type BatchState = { rows: BatchRow[] }

const progress = batchProgress('codex')
let nextKey = 0
export const useCodexBatch = create<BatchState>()(() => ({
  rows: progress.load().map((row, i) => ({
    ...restoreRow(row),
    key: `codex-${++nextKey}`,
    method: row.file ? 'file' : 'oauth',
    label: `账号 ${i + 1}`,
    proxyChoice:
      row.source === 'random' ? PROXY_RANDOM : (row.proxyId ?? PROXY_RANDOM),
    proxySource: row.source === 'random' ? 'random' : 'manual',
  })),
}))
useCodexBatch.subscribe(({ rows }) => {
  progress.save(rows.map(saveNewRow))
})

export async function reconcileCodexBatch(key?: string) {
  const rows = useCodexBatch
    .getState()
    .rows.filter((r) =>
      key ? r.key === key && r.recovery === 'blocked' : r.recovery === 'check'
    )
  if (!rows.length) return
  const keys = new Set(rows.map((r) => r.key))
  useCodexBatch.setState((state) => ({
    rows: state.rows.map((r) =>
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
  }))
  await checkRows(
    rows.map((row) => async () => {
      if (!row.vmId || !rowOf(row.key)) return
      const result = await checkProgress('codex', row.vmId, row.proxyId, {
        file: row.method === 'file',
        failed: row.wasFailed,
      })
      const resume =
        result.status === 'waiting' ? liveSession(row.resume) : undefined
      patch(row.key, {
        ...result,
        resume: undefined,
        wasFailed: undefined,
        link: resume ? { ...resume, url: '' } : undefined,
        message: resume
          ? '已核对原槽位，可直接粘贴旧回调或重新生成链接'
          : result.message,
      })
    })
  )
}

useAuthStore.subscribe((auth, prev) => {
  if (
    !auth.token ||
    (prev.token && (auth.token !== prev.token || auth.user !== prev.user))
  )
    useCodexBatch.setState({ rows: [] })
})

function rowOf(key: string): BatchRow | undefined {
  return useCodexBatch.getState().rows.find((row) => row.key === key)
}

function patch(key: string, next: Partial<BatchRow>) {
  useCodexBatch.setState(({ rows }) => ({
    rows: rows.map((row) => (row.key === key ? { ...row, ...next } : row)),
  }))
}

function addRows(rows: Omit<BatchRow, 'key'>[]): string[] {
  const added = rows.map((row) => ({ ...row, key: `codex-${(nextKey += 1)}` }))
  useCodexBatch.setState((state) => ({ rows: [...state.rows, ...added] }))
  return added.map((row) => row.key)
}

export function previewItemKey(
  item: Pick<CodexPreviewItem, 'source' | 'pointer'>
): string {
  return `${item.source}:${item.pointer}`
}

export function setRowProxyChoice(key: string, choice: BatchProxyChoice) {
  const row = rowOf(key)
  if (!row || row.recovery || row.vmId || row.status !== 'failed') return
  patch(key, {
    proxyChoice: choice,
    proxyChanged: true,
    ...(choice === PROXY_RANDOM
      ? { proxySource: 'random' }
      : { proxySource: 'manual' }),
  })
}

const vmPath = (id: string, action: string) =>
  `/api/panel/vms/${encodeURIComponent(id)}${action}`

const post = <T>(path: string, body?: unknown) =>
  api<T>(path, {
    method: 'POST',
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  })

async function fetchFreshProxyPool(client: QueryClient) {
  const payload = await client.fetchQuery({
    ...proxiesQueryOptions(),
    staleTime: 0,
  })
  return extractBatchProxyPool(payload)
}

export async function previewCodexAccounts(
  sources: CodexSource[]
): Promise<CodexPreview> {
  const bytes = sources.reduce((sum, s) => sum + new Blob([s.text]).size, 0)
  if (bytes > MAX_TEXT_BYTES) throw new Error('内容超过 6 MB，请分批导入')
  const { items } = await post<{ items: CodexPreviewItem[] }>(
    '/api/panel/codex/batch/preview',
    { files: sources }
  )
  return { sources, items }
}

function parseJsonStream(text: string): unknown[] {
  const s = text.trim()
  const docs: unknown[] = []
  let i = 0
  const n = s.length
  while (i < n) {
    while (i < n && /\s/.test(s[i])) i += 1
    if (i >= n) break
    const start = i
    const open = s[i]
    if (open === '{' || open === '[') {
      let depth = 0
      let inStr = false
      let esc = false
      while (i < n) {
        const ch = s[i]
        if (inStr) {
          if (esc) esc = false
          else if (ch === '\\') esc = true
          else if (ch === '"') inStr = false
        } else {
          if (ch === '"') inStr = true
          else if (ch === '{' || ch === '[') depth += 1
          else if (ch === '}' || ch === ']') {
            depth -= 1
            if (depth === 0) {
              i += 1
              break
            }
          }
        }
        i += 1
      }
      docs.push(JSON.parse(s.slice(start, i)))
    } else {
      while (i < n && !/\s/.test(s[i])) i += 1
      docs.push(JSON.parse(s.slice(start, i)))
    }
  }
  return docs
}

export function accountAt(source: CodexSource, pointer: string): unknown {
  const parts = pointer ? pointer.split('/').slice(1) : []
  let node: unknown
  let rest = parts
  if (parts[0] === '__ndjson' && parts.length >= 2) {
    const docs = parseJsonStream(source.text)
    node = docs[Number(parts[1])]
    rest = parts.slice(2)
  } else {
    node = JSON.parse(source.text.trim())
  }
  for (const key of rest) {
    node = (node as Record<string, unknown>)[key]
  }
  return node
}

export function previewItemLabel(
  { sources }: Pick<CodexPreview, 'sources'>,
  item: CodexPreviewItem
): string {
  if (item.email) return item.email
  const at = item.pointer.match(/\d+/)
  const name = sources[item.source]?.name ?? ''
  return at ? `${name} #${Number(at[0]) + 1}` : name
}

export function forgetUnknownCodexRow(key: string) {
  useCodexBatch.setState(({ rows }) => ({
    rows: rows.filter(
      (row) => row.key !== key || row.recovery !== 'unknown' || !!row.vmId
    ),
  }))
}

export async function resetCodexProxy(client: QueryClient, key: string) {
  const row = rowOf(key)
  if (
    !row?.vmId ||
    row.status !== 'failed' ||
    row.recovery === 'unknown' ||
    row.credentialed
  )
    return
  patch(key, { status: 'running', link: undefined, message: '正在核对空槽' })
  try {
    if (await removeEmptySlot(key, true))
      patch(key, {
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
    patch(key, {
      status: 'failed',
      message: `未清理槽位：${importErrorMessage(error)}`,
    })
  }
  await refreshLists(client)
}

async function removeEmptySlot(key: string, single = false): Promise<boolean> {
  const vmId = rowOf(key)?.vmId
  if (!vmId) return true
  const { vm } = await api<{
    vm?: {
      id?: string
      has_token?: boolean
      has_refresh?: boolean
      siwc?: object
    }
  }>(vmPath(vmId, '?refresh=1'))
  if (!vm || rowOf(key)?.vmId !== vmId || (single && vm.id !== vmId))
    throw new Error('无法确认原槽位，已停止删除')
  if (vm?.has_token || vm?.has_refresh || vm?.siwc) {
    patch(key, {
      credentialed: true,
      auth: undefined,
      link: undefined,
      status: 'failed',
      message: '槽里已有凭据，没有删除',
    })
    return false
  }
  await api(vmDeletePath(vmId), { method: 'DELETE' })
  patch(key, { vmId: undefined, link: undefined })
  return true
}

async function bringOnline(
  key: string,
  vmId: string,
  committed?: { vm?: { email?: string | null } }
) {
  const email = committed?.vm?.email
  patch(key, {
    credentialed: true,
    auth: undefined,
    link: undefined,
    message: '开机',
    ...(email ? { label: email } : {}),
  })
  const proxyId = rowOf(key)?.proxyId
  if (!proxyId) throw new Error('无法确认登录代理，已停止开机')
  await verifySlot(vmId, proxyId, (next) => patch(key, next))
  const started = await post<{ allocated_proxy?: { id?: string } }>(
    vmPath(vmId, '/start'),
    { expected_proxy_id: proxyId }
  )
  const boot = bootOutcome(started)
  if (!boot.ok) throw new Error(boot.message)
  verifyProxy(proxyId, started.allocated_proxy?.id)
  patch(key, { status: 'done', message: '已上线' })
  void post(vmPath(vmId, '/openai-quota/refresh')).catch(() => undefined)
}

const STEPS = {
  link: async (client: QueryClient, key: string) => {
    const { vmId, proxyId } = await ensureBatchSlot(
      client,
      rowOf(key),
      (next) => patch(key, next)
    )
    patch(key, { message: '生成链接' })
    const link = await post<{
      auth_url: string
      session_id: string
      state: string
      expires_at: number
      proxy_id: string
    }>(vmPath(vmId, '/oauth/generate-auth-url'), {
      flavor: 'codex',
      batch: true,
      expected_proxy_id: proxyId,
    })
    verifyProxy(proxyId, link.proxy_id)
    patch(key, {
      status: 'waiting',
      message: '',
      link: {
        sessionId: link.session_id,
        state: link.state,
        url: link.auth_url,
        expiresAt: link.expires_at,
      },
    })
  },
  file: async (client: QueryClient, key: string) => {
    const { vmId, proxyId } = await ensureBatchSlot(
      client,
      rowOf(key),
      (next) => patch(key, next)
    )
    patch(key, { message: '写入凭据' })
    const committed = await post<object>('/api/panel/vms/import', {
      vm_id: vmId,
      expected_proxy_id: proxyId,
      type: 'codex',
      mode: 'json',
      auth_json: rowOf(key)?.auth,
      skip_existing: true,
    })
    await bringOnline(key, vmId, committed)
  },
  start: async (_client: QueryClient, key: string) => {
    const vmId = rowOf(key)?.vmId
    if (vmId) await bringOnline(key, vmId)
  },
}

async function runRow(
  client: QueryClient,
  key: string,
  step: (client: QueryClient, key: string) => Promise<void>
) {
  patch(key, { status: 'running', message: '' })
  try {
    await trackVmWrite(client, () => step(client, key))
  } catch (error: unknown) {
    const message = importErrorMessage(error)
    if (isApiError(error) && error.code === 'account_exists') {
      patch(key, { status: 'skipped', message, auth: undefined })
      await removeEmptySlot(key).catch(() =>
        patch(key, { message: `${message}；空槽没删掉，可点“清理空槽”` })
      )
      return
    }
    patch(key, {
      status: 'failed',
      message,
      ...(rowOf(key)?.creating ? { recovery: 'unknown' as const } : {}),
    })
  }
}

async function runAll(
  client: QueryClient,
  jobs: { key: string; step: (typeof STEPS)[keyof typeof STEPS] }[]
) {
  const queue = [...jobs]
  await Promise.all(
    Array.from({ length: Math.min(CONCURRENCY, queue.length) }, async () => {
      for (let job = queue.shift(); job; job = queue.shift()) {
        await runRow(client, job.key, job.step)
      }
    })
  )
  await refreshLists(client)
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

export async function startFileBatch(
  client: QueryClient,
  preview: CodexPreview,
  proxyChoices: Record<string, BatchProxyChoice>,
  spec?: BatchSpec
) {
  const readyItems = preview.items.filter((item) => item.status === 'ready')
  if (readyItems.length > CODEX_BATCH_MAX) {
    throw new Error(`单次最多 ${CODEX_BATCH_MAX} 个账号`)
  }
  const pool = await fetchFreshProxyPool(client)
  const resolved = resolveBatchProxies(
    readyItems.map((item) => {
      const k = previewItemKey(item)
      return { key: k, choice: proxyChoices[k] || PROXY_RANDOM }
    }),
    pool
  )

  const keys = addRows(
    preview.items.map((item) => {
      const ready = item.status === 'ready'
      const k = previewItemKey(item)
      const choice = proxyChoices[k] || PROXY_RANDOM
      const res = ready ? resolved.get(k) : undefined
      const auth = ready
        ? accountAt(preview.sources[item.source], item.pointer)
        : undefined
      if (ready && res?.error) {
        return {
          method: 'file' as const,
          spec,
          label: previewItemLabel(preview, item),
          status: 'failed' as const,
          message: res.error,
          proxyChoice: choice,
          proxyId: null,
          proxyLabel: res.proxyLabel,
          proxySource: res.source,
          auth,
        }
      }
      return {
        method: 'file' as const,
        spec,
        label: previewItemLabel(preview, item),
        status: ready
          ? ('running' as const)
          : item.status === 'invalid'
            ? ('failed' as const)
            : ('skipped' as const),
        message: ready ? '排队' : (item.message ?? ''),
        proxyChoice: choice,
        proxyId: res?.proxyId ?? null,
        proxyLabel: res?.proxyLabel ?? '—',
        proxySource:
          res?.source ?? (choice === PROXY_RANDOM ? 'random' : 'manual'),
        ...(auth !== undefined ? { auth } : {}),
      }
    })
  )

  const jobs = keys
    .map((key, i) => ({ key, item: preview.items[i] }))
    .filter(({ key, item }) => item.status === 'ready' && rowOf(key)?.proxyId)
    .map(({ key }) => ({ key, step: STEPS.file }))
  void runAll(client, jobs)
}

export async function startOauthBatch(
  client: QueryClient,
  proxyChoices: readonly BatchProxyChoice[],
  spec?: BatchSpec
) {
  if (proxyChoices.length > CODEX_BATCH_MAX) {
    throw new Error(`单次最多 ${CODEX_BATCH_MAX} 个账号`)
  }
  const pool = await fetchFreshProxyPool(client)
  const resolved = resolveBatchProxies(
    proxyChoices.map((choice, i) => ({
      key: String(i),
      choice: choice || PROXY_RANDOM,
    })),
    pool
  )

  const offset = useCodexBatch.getState().rows.length
  const keys = addRows(
    proxyChoices.map((choice, i) => {
      const res = resolved.get(String(i))!
      return {
        method: 'oauth' as const,
        spec,
        label: `账号 ${offset + i + 1}`,
        status: res.error ? ('failed' as const) : ('running' as const),
        message: res.error ?? '排队',
        proxyChoice: choice || PROXY_RANDOM,
        proxyId: res.proxyId,
        proxyLabel: res.proxyLabel,
        proxySource: res.source,
      }
    })
  )

  const jobs = keys
    .filter((key) => Boolean(rowOf(key)?.proxyId))
    .map((key) => ({ key, step: STEPS.link }))
  void runAll(client, jobs)
}

export function submitCallbacks(client: QueryClient, text: string): string[] {
  return submitBatchCallbacks(client, text).problems
}

export function submitBatchCallbacks(client: QueryClient, text: string) {
  const remaining: string[] = []
  const problems: string[] = []
  const jobs: Parameters<typeof runAll>[1] = []
  const { rows } = useCodexBatch.getState()
  text.split(/\r?\n/).forEach((raw, i) => {
    const line = raw.trim()
    if (!line) return
    const params = new URLSearchParams(line.slice(line.indexOf('?') + 1))
    const state = params.get('state')
    const row = state && rows.find((r) => r.link?.state === state)
    const problem = !state
      ? '不是完整的回调地址'
      : !row
        ? '找不到对应的授权链接'
        : rowOf(row.key)?.status === 'running'
          ? '重复或正在处理'
          : row.status !== 'waiting' || !liveSession(row.link)
            ? '授权链接已过期，请重新生成'
            : !params.get('code')
              ? `${row.label} 没有完成授权，可用原链接重新登录`
              : ''
    if (problem || !row) {
      remaining.push(raw)
      problems.push(`第 ${i + 1} 行：${problem}`)
      return
    }
    patch(row.key, { status: 'running', message: '排队' })
    jobs.push({
      key: row.key,
      step: async (_client, key) => {
        const { vmId, link, proxyId } = rowOf(key) ?? {}
        if (!vmId || !link || !proxyId || !liveSession(link))
          throw new Error('请重新生成授权链接')
        patch(key, { message: '换票', link: undefined })
        await verifySlot(vmId, proxyId, (next) => patch(key, next))
        const committed = await post<object>(
          vmPath(vmId, '/oauth/exchange-code'),
          {
            session_id: link.sessionId,
            expected_proxy_id: proxyId,
            code: line,
            flavor: 'codex',
            skip_existing: true,
          }
        )
        await bringOnline(key, vmId, committed)
      },
    })
  })
  void runAll(client, jobs)
  return { problems, remainingText: remaining.join('\n') }
}

export async function regenerateCodexLinks(client: QueryClient) {
  const now = Date.now()
  const jobs = useCodexBatch
    .getState()
    .rows.filter(
      (row) =>
        row.method === 'oauth' &&
        row.vmId &&
        !row.recovery &&
        needsLink(row.status, row.link?.url, row.link?.expiresAt, now)
    )
    .map((row) => ({ key: row.key, step: STEPS.link }))
  if (!jobs.length) return
  const keys = new Set(jobs.map((j) => j.key))
  useCodexBatch.setState(({ rows }) => ({
    rows: rows.map((row) =>
      keys.has(row.key)
        ? {
            ...row,
            status: 'running',
            link: undefined,
            message: '排队重新生成',
          }
        : row
    ),
  }))
  await runAll(client, jobs)
}

export async function retryRow(client: QueryClient, row: BatchRow) {
  const current = rowOf(row.key)
  if (
    !current ||
    current.recovery ||
    !['waiting', 'failed'].includes(current.status)
  )
    return
  if (current.method === 'file' && !current.auth && !current.credentialed)
    return
  patch(current.key, { status: 'running', link: undefined })
  if (!current.vmId) {
    const pool = await fetchFreshProxyPool(client).catch((error: unknown) => {
      patch(current.key, {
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
      patch(current.key, {
        status: 'failed',
        message: res?.error ?? NO_RANDOM_PROXY_MESSAGE,
        proxyId: null,
        proxyLabel: res?.proxyLabel ?? '无可用代理',
        proxyChanged: false,
      })
      return
    }
    patch(current.key, {
      proxyId: res.proxyId,
      proxyLabel: res.proxyLabel,
      proxySource: res.source,
      proxyChanged: false,
    })
  }
  const latest = rowOf(current.key) ?? current
  const step = latest.credentialed
    ? STEPS.start
    : latest.method === 'oauth'
      ? STEPS.link
      : STEPS.file
  return runAll(client, [{ key: latest.key, step }])
}

export async function retryRowWithFile(
  client: QueryClient,
  row: BatchRow,
  source: CodexSource
) {
  if (rowOf(row.key)?.recovery) return
  const preview = await previewCodexAccounts([source])
  if (preview.items.length !== 1) throw new Error('请选择只含一个账号的文件')
  const [item] = preview.items
  const label = previewItemLabel(preview, item)
  if (item.status !== 'ready') {
    patch(row.key, {
      label,
      status: item.status === 'invalid' ? 'failed' : 'skipped',
      message: item.message ?? '',
    })
    return
  }
  patch(row.key, { label, auth: accountAt(source, item.pointer) })
  await retryRow(client, row)
}

export function leftoverRows(rows: BatchRow[]): BatchRow[] {
  return rows.filter(
    (row) =>
      row.vmId && !row.recovery && !row.credentialed && row.status !== 'running'
  )
}

export async function removeLeftovers(client: QueryClient) {
  for (const { key, status } of leftoverRows(useCodexBatch.getState().rows)) {
    try {
      if ((await removeEmptySlot(key)) && status === 'waiting') {
        patch(key, { status: 'failed', message: '已取消' })
      }
    } catch (error: unknown) {
      patch(key, { message: `空槽没删掉：${importErrorMessage(error)}` })
    }
  }
  await refreshLists(client)
}
