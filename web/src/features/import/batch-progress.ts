import { toast } from 'sonner'
import { useAuthStore } from '@/stores/auth-store'
import { importErrorMessage } from '@/lib/import-errors'
import { LS_BASE } from '@/lib/session'
import { VM_LOCALES, VM_REGIONS } from '@/features/vm/create-options'
import { PROXY_RANDOM } from './batch-proxy'
import { verifySlot, type BatchSpec } from './batch-slot'

type Resume = { sessionId: string; state: string; expiresAt: number }

export function liveSession(value?: Partial<Resume>): Resume | undefined {
  if (!value) return
  const { sessionId, state, expiresAt } = value
  if (
    typeof sessionId === 'string' &&
    sessionId &&
    typeof state === 'string' &&
    state &&
    typeof expiresAt === 'number' &&
    Number.isFinite(expiresAt) &&
    expiresAt > Date.now()
  )
    return { sessionId, state, expiresAt }
}

export function needsLink(
  status: string,
  url: string | undefined,
  expiresAt: number | undefined,
  now: number
) {
  return status === 'waiting' && (!url || !expiresAt || expiresAt <= now)
}

export type Progress = {
  resume?: Resume
  wasComplete?: boolean
  wasFailed?: boolean
  spec?: BatchSpec
  creating?: boolean
  recovery?: 'check' | 'blocked' | 'unknown'
}

type Snapshot = Partial<Resume> & {
  vmId?: string
  proxyId: string | null
  source: 'random' | 'manual' | 'existing'
  file?: boolean
  creating?: boolean
  skipped?: boolean
  complete?: boolean
  failed?: boolean
  spec?: BatchSpec
}

function snapshot(row: Snapshot): Snapshot {
  return {
    ...(!row.failed &&
    !row.complete &&
    !row.file &&
    !row.skipped &&
    row.vmId &&
    row.proxyId
      ? liveSession(row)
      : undefined),
    vmId: row.vmId,
    proxyId: row.proxyId,
    source: row.source,
    file: row.file === true || undefined,
    creating: row.creating === true || undefined,
    complete: row.complete === true || undefined,
    failed: row.failed === true || undefined,
    skipped: row.skipped === true || undefined,
    spec: row.spec
      ? {
          locale: VM_LOCALES.find(([v]) => v === row.spec?.locale)?.[0],
          region: VM_REGIONS.find(([v]) => v === row.spec?.region)?.[0],
        }
      : undefined,
  }
}

export function saveNewRow(
  row: Progress & {
    vmId?: string
    proxyId: string | null
    proxyChanged?: boolean
    proxyChoice: string
    proxySource: 'manual' | 'random'
    status: string
    method?: 'file' | 'oauth'
    link?: Resume
  }
): Snapshot {
  const choice = row.proxyChoice === PROXY_RANDOM ? null : row.proxyChoice
  return {
    vmId: row.vmId,
    ...liveSession(row.status === 'waiting' ? row.link : row.resume),
    proxyId: row.proxyChanged ? choice : (row.proxyId ?? choice),
    source: row.proxySource,
    creating: row.creating,
    file: row.method === 'file',
    skipped: row.status === 'skipped',
    complete: row.status === 'done' || row.wasComplete,
    failed: row.status === 'failed' || row.wasFailed,
    spec: row.spec,
  }
}

export function batchProgress(kind: 'codex' | 'siwc') {
  const key = `vm2api.import.${kind}.pending`
  const owner = () => {
    const { token, user } = useAuthStore.getState()
    return token && user ? [localStorage.getItem(LS_BASE), user] : null
  }
  function save(rows: Snapshot[]) {
    try {
      if (typeof sessionStorage === 'undefined') return
      const user = owner()
      if (!user || !rows.length) sessionStorage.removeItem(key)
      else
        sessionStorage.setItem(
          key,
          JSON.stringify({ owner: user, rows: rows.map(snapshot) })
        )
    } catch {
      toast.warning('浏览器无法保存进度，请在刷新前完成本批操作', { id: key })
    }
  }
  function load(): Snapshot[] {
    try {
      if (typeof sessionStorage === 'undefined') return []
      const saved = JSON.parse(sessionStorage.getItem(key) || 'null')
      if (!saved) return []
      const user = owner()
      const rows = saved.rows ?? saved.links
      if (
        !user ||
        JSON.stringify(saved.owner) !== JSON.stringify(user) ||
        !Array.isArray(rows)
      ) {
        sessionStorage.removeItem(key)
        return []
      }
      const valid = rows
        .filter(
          (row: Snapshot) =>
            row &&
            (row.vmId === undefined ||
              (typeof row.vmId === 'string' && !!row.vmId)) &&
            (row.proxyId === null || typeof row.proxyId === 'string') &&
            (row.source === 'manual' ||
              row.source === 'random' ||
              (kind === 'siwc' && row.source === 'existing' && !!row.vmId))
        )
        .map(snapshot)
      save(valid)
      return valid
    } catch {
      toast.warning('无法恢复本标签页的导入进度，请先核对已有槽位', { id: key })
      return []
    }
  }
  return { load, save }
}

export function restoreRow(row: Snapshot) {
  const { vmId, proxyId, creating, spec } = row
  const status = vmId ? 'running' : row.skipped ? 'skipped' : 'failed'
  return {
    vmId,
    proxyId,
    creating,
    spec,
    status,
    resume: liveSession(row),
    wasComplete: row.complete,
    wasFailed: row.failed,
    recovery: vmId ? 'check' : creating ? 'unknown' : undefined,
    message: vmId
      ? '正在核对原槽位'
      : creating
        ? '建槽结果未知，请到虚拟机列表核对，避免重复创建'
        : row.skipped
          ? '已跳过'
          : row.file
            ? '请重新选择账号文件'
            : '未建槽，请重试',
    proxyLabel: proxyId || '未分配',
  } as const
}

export async function checkProgress(
  kind: 'codex' | 'siwc',
  vmId: string,
  proxyId: string | null,
  { file = false, failed = false }: { file?: boolean; failed?: boolean } = {}
) {
  let proxyLabel = '正在核对'
  try {
    const vm = await verifySlot(vmId, proxyId, (next) => {
      if (next.proxyLabel) proxyLabel = next.proxyLabel
    })
    if (vm.id !== vmId) throw new Error('未能确认原槽位，请重新核对')
    const credentialed = Boolean(vm.has_token || vm.has_refresh)
    const siwc = kind === 'siwc'
    if (siwc && vm.siwc?.refresh_error === 'reauth_required')
      throw new Error('授权已失效，请到虚拟机列表重新授权')
    if (siwc ? vm.siwc : credentialed && !vm.siwc) {
      const online = siwc || vm.status === 'running'
      return {
        proxyLabel,
        credentialed: true,
        recovery: undefined,
        status: online ? 'done' : 'failed',
        message: siwc ? '已上号' : online ? '已上线' : '凭据已写入，请重试开机',
      } as const
    }
    if (vm.siwc || credentialed)
      throw new Error('槽位已有其他类型的账号，请到虚拟机列表核对')
    return {
      proxyLabel,
      recovery: undefined,
      status: file || failed ? 'failed' : 'waiting',
      message: file
        ? '请重新选择账号文件'
        : failed
          ? '已核对原槽位，上次未完成，请重试'
          : '已核对原槽位，请重新生成链接',
    } as const
  } catch (error) {
    return {
      proxyLabel,
      status: 'failed',
      recovery: 'blocked',
      message: importErrorMessage(error),
    } as const
  }
}

export async function checkRows(jobs: (() => Promise<void>)[]) {
  await Promise.all(
    Array.from({ length: Math.min(3, jobs.length) }, async () => {
      for (let job = jobs.shift(); job; job = jobs.shift()) await job()
    })
  )
}
