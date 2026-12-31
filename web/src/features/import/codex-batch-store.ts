import type { QueryClient } from '@tanstack/react-query'
import { create } from 'zustand'
import { useAuthStore } from '@/stores/auth-store'
import { ApiError, api, isApiError } from '@/lib/api'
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
import {
  extractBatchProxyPool,
  formatCreateProxyError,
  NO_RANDOM_PROXY_MESSAGE,
  PROXY_RANDOM,
  resolveBatchProxies,
  type BatchProxyChoice,
} from './batch-proxy'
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
  /** 用户选择的代理项（PROXY_RANDOM 或指定 proxy_id）。 */
  proxyChoice: BatchProxyChoice
  /** 实际解析出的代理 ID；重试时若用户未改选则沿用同一个。 */
  proxyId: string | null
  /** 实际解析出的代理展示名（结果表展示用）。 */
  proxyLabel: string
  /** 该行代理是随机分配还是手动指定。 */
  proxySource: 'random' | 'manual'
  /** 用户在结果行里改选了代理，重试时按新选项解析而非沿用旧 proxyId。 */
  proxyChanged?: boolean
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

export function previewItemKey(
  item: Pick<CodexPreviewItem, 'source' | 'pointer'>
): string {
  return `${item.source}:${item.pointer}`
}

/** 修改失败行的代理选择，供单行重试使用。 */
export function setRowProxyChoice(key: string, choice: BatchProxyChoice) {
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

// ------------------------------------------------------------------ 预检与提取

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

/** 解析空白/换行分隔的多段 JSON 文档（NDJSON），与后端 `parse_preview_documents` 一致。 */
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
      // Primitive token separated by whitespace
      while (i < n && !/\s/.test(s[i])) i += 1
      docs.push(JSON.parse(s.slice(start, i)))
    }
  }
  return docs
}

/** 按 JSON Pointer 从来源文本里取出单个账号；支持普通 JSON 与 `/__ndjson/N` 多段粘贴。 */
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

// ------------------------------------------------------------------ 单个账号

async function ensureSlot(client: QueryClient, key: string): Promise<string> {
  const row = rowOf(key)
  if (row?.vmId) return row.vmId
  if (!row?.proxyId) {
    throw new Error(NO_RANDOM_PROXY_MESSAGE)
  }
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
    auto_allocate_proxy: false,
    require_proxy: true,
    activate: false,
    platform: 'openai',
    family: 'codex',
    runtime_type: 'host',
    proxy_id: row.proxyId,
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
  patch(key, { vmId })
  if (!created.allocated_proxy) {
    await removeEmptySlot(key).catch(() => undefined)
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

/** 凭据写入后的公共收尾：记下账号，丢弃令牌，开机。 */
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

/** 导入预检结果：逐账号解析代理（默认随机分散），某条代理满了或坏了只影响对应账号。 */
export async function startFileBatch(
  client: QueryClient,
  preview: CodexPreview,
  proxyChoices: Record<string, BatchProxyChoice>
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
  proxyChoices: readonly BatchProxyChoice[]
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

  const keys = addRows(
    proxyChoices.map((choice, i) => {
      const res = resolved.get(String(i))!
      return {
        method: 'oauth' as const,
        label: `账号 ${i + 1}`,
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

/** 失败行的重试从断开的那一步继续：已建槽沿用原槽；未建槽默认沿用同一代理，除非用户改选。 */
export async function retryRow(client: QueryClient, row: BatchRow) {
  const current = rowOf(row.key) ?? row
  if (!current.vmId) {
    const pool = await fetchFreshProxyPool(client)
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
