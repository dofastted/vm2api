import type { QueryClient } from '@tanstack/react-query'
import { create } from 'zustand'
import { useAuthStore } from '@/stores/auth-store'
import { api, isApiError } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { VM_REGION_AUTO } from '@/features/vm/create-options'
import { vmDeletePath } from '@/features/vm/delete-vm'
import { bootOutcome } from '@/features/vm/detail-today'
import { normalizeVmConfig } from '@/features/vm/machine-spec'
import {
  vmCreateOptionsQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import { trackVmWrite } from './gemini-operations'

export const CODEX_BATCH_MAX = 200
/** 同时处理的账号数：建槽、换票、开机都算在内。 */
const CONCURRENCY = 3
/** 与后端预检的请求体上限（8 MiB）留出 JSON 转义的余量。 */
const MAX_TEXT_BYTES = 6 * 1024 * 1024

export type CodexSource = { name: string; text: string }

/** 后端预检的一条结果。`pointer` 指回来源文本里的账号，响应里没有令牌。 */
export type CodexPreviewItem = {
  source: number
  pointer: string
  status: 'ready' | 'exists' | 'duplicate' | 'invalid'
  message?: string
  email?: string | null
}

export type CodexPreview = { sources: CodexSource[]; items: CodexPreviewItem[] }

type BatchMethod = 'oauth' | 'file'

export type BatchRow = {
  key: string
  method: BatchMethod
  label: string
  status: 'running' | 'waiting' | 'done' | 'skipped' | 'failed'
  message: string
  vmId?: string
  /** 凭据已写入这个槽：重试只需开机，清理空槽时不能删。 */
  credentialed?: boolean
  proxyId: string | null
  /** 账号文件里的单个账号，写入成功后立即丢弃。 */
  auth?: unknown
  link?: { sessionId: string; state: string; url: string; expiresAt: number }
}

type BatchState = { rows: BatchRow[] }

export const useCodexBatch = create<BatchState>()(() => ({ rows: [] }))

// 退出登录后不把账号数据留给下一个登录的人。
useAuthStore.subscribe((auth) => {
  if (!auth.token) useCodexBatch.setState({ rows: [] })
})

let nextKey = 0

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

const vmPath = (id: string, action: string) =>
  `/api/panel/vms/${encodeURIComponent(id)}${action}`

const post = <T>(path: string, body?: unknown) =>
  api<T>(path, {
    method: 'POST',
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  })

// ------------------------------------------------------------------ 预检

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

/** 按 JSON Pointer 从来源文本里取出单个账号；路径只含固定键名和数组下标。 */
function accountAt(source: CodexSource, pointer: string): unknown {
  let node: unknown = JSON.parse(source.text.trim())
  for (const key of pointer.split('/').slice(1)) {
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

/** 容量不够就整批不开始，避免建到一半失败。 */
async function assertCapacity(count: number, proxyId: string | null) {
  const query = proxyId ? `?proxy_id=${encodeURIComponent(proxyId)}` : ''
  const room = await api<{ max: number; available: number; message: string }>(
    `/api/panel/codex/batch/capacity${query}`
  )
  if (count > room.max) throw new Error(`单次最多 ${room.max} 个账号`)
  if (count > room.available) {
    throw new Error(
      `容量不够：需要 ${count} 个，只能再上 ${room.available} 个（${room.message}）`
    )
  }
}

// ------------------------------------------------------------------ 单个账号

async function ensureSlot(client: QueryClient, key: string): Promise<string> {
  const row = rowOf(key)
  if (row?.vmId) return row.vmId
  patch(key, { message: '建槽' })
  const options = await client.fetchQuery(vmCreateOptionsQueryOptions())
  const { default_locale, default_region } = normalizeVmConfig(options.vm)
  const created = await post<{
    vm: { id: string }
    allocated_proxy?: unknown
    proxy_error?: string
  }>('/api/panel/vms/create', {
    locale: default_locale,
    region: default_region === VM_REGION_AUTO ? undefined : default_region,
    start: false,
    auto_allocate_proxy: true,
    activate: false,
    platform: 'openai',
    family: 'codex',
    runtime_type: 'host',
    ...(row?.proxyId ? { proxy_id: row.proxyId } : {}),
  })
  const vmId = created.vm.id
  patch(key, { vmId })
  if (!created.allocated_proxy) {
    // 没有出口的槽换不了票，留着也只能删。
    await removeEmptySlot(key)
    throw new Error('没有分配到出口，请检查代理池')
  }
  return vmId
}

/**
 * 删掉本批建出来、还没写入账号的槽。上一次写入可能已经成功、只是响应丢了，
 * 所以先读一次记录，有凭据就保留。
 */
async function removeEmptySlot(key: string): Promise<boolean> {
  const vmId = rowOf(key)?.vmId
  if (!vmId) return true
  const { vm } = await api<{
    vm?: { has_token?: boolean; has_refresh?: boolean; siwc?: object }
  }>(vmPath(vmId, '?refresh=1'))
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

/** 凭据写入后的公共收尾：记下账号，丢弃令牌，开机。第三种上号方式同样从这里收尾。 */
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
  const boot = bootOutcome(await post(vmPath(vmId, '/start')))
  if (!boot.ok) throw new Error(boot.message)
  patch(key, { status: 'done', message: '已上线' })
  // 额度只用于展示，查不到不影响上号。
  void post(vmPath(vmId, '/openai-quota/refresh')).catch(() => undefined)
}

const STEPS = {
  /** 建槽并生成授权链接，等主人登录。 */
  link: async (client: QueryClient, key: string) => {
    const vmId = await ensureSlot(client, key)
    patch(key, { message: '生成链接' })
    const link = await post<{
      auth_url: string
      session_id: string
      state: string
      expires_at: number
    }>(vmPath(vmId, '/oauth/generate-auth-url'), {
      flavor: 'codex',
      batch: true,
    })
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
    const vmId = await ensureSlot(client, key)
    patch(key, { message: '写入凭据' })
    const committed = await post<object>('/api/panel/vms/import', {
      vm_id: vmId,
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

/** 跑一个账号的一步，失败只落在这一行。 */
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
    patch(key, { status: 'failed', message })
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

// ------------------------------------------------------------------ 批量操作

/** 导入预检结果：可导入的逐个上号，其余直接列出原因。容量不够时抛错且什么都不建。 */
export async function startFileBatch(
  client: QueryClient,
  preview: CodexPreview,
  proxyId: string | null
) {
  await assertCapacity(
    preview.items.filter((item) => item.status === 'ready').length,
    proxyId
  )
  const keys = addRows(
    preview.items.map((item) => {
      const ready = item.status === 'ready'
      return {
        method: 'file' as const,
        label: previewItemLabel(preview, item),
        status: ready
          ? ('running' as const)
          : item.status === 'invalid'
            ? ('failed' as const)
            : ('skipped' as const),
        message: ready ? '排队' : (item.message ?? ''),
        proxyId,
        ...(ready
          ? { auth: accountAt(preview.sources[item.source], item.pointer) }
          : {}),
      }
    })
  )
  void runAll(
    client,
    keys
      .filter((_, i) => preview.items[i].status === 'ready')
      .map((key) => ({ key, step: STEPS.file }))
  )
}

export async function startOauthBatch(
  client: QueryClient,
  count: number,
  proxyId: string | null
) {
  await assertCapacity(count, proxyId)
  const keys = addRows(
    Array.from({ length: count }, (_, i) => ({
      method: 'oauth' as const,
      label: `账号 ${i + 1}`,
      status: 'running' as const,
      message: '排队',
      proxyId,
    }))
  )
  void runAll(
    client,
    keys.map((key) => ({ key, step: STEPS.link }))
  )
}

/**
 * 一行一条回调地址，按 `state` 找到各自的槽。返回没用上的行；说明里只写行号，
 * 不回显授权码。
 */
export function submitCallbacks(client: QueryClient, text: string): string[] {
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
          : !params.get('code')
            ? `${row.label} 没有完成授权，可用原链接重新登录`
            : ''
    if (problem || !row) {
      problems.push(`第 ${i + 1} 行：${problem}`)
      return
    }
    patch(row.key, { status: 'running', message: '排队' })
    jobs.push({
      key: row.key,
      step: async (_client, key) => {
        const { vmId, link } = rowOf(key) ?? {}
        if (!vmId || !link) return
        // 授权码只能用一次，失败后要换新链接。
        patch(key, { message: '换票', link: undefined })
        const committed = await post<object>(
          vmPath(vmId, '/oauth/exchange-code'),
          {
            session_id: link.sessionId,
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
  return problems
}

/** 失败行的重试从断开的那一步继续，沿用已经建好的槽。 */
export function retryRow(client: QueryClient, row: BatchRow) {
  const step = row.credentialed
    ? STEPS.start
    : row.method === 'oauth'
      ? STEPS.link
      : STEPS.file
  return runAll(client, [{ key: row.key, step }])
}

/** 预检没通过的行没有可用账号，换一个文件再试。 */
export async function retryRowWithFile(
  client: QueryClient,
  row: BatchRow,
  source: CodexSource
) {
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

/** 建了槽但没上好号的行。 */
export function leftoverRows(rows: BatchRow[]): BatchRow[] {
  return rows.filter(
    (row) => row.vmId && !row.credentialed && row.status !== 'running'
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
