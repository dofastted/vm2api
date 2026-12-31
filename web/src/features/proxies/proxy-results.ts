export type Outcome = {
  level: 'success' | 'warning' | 'info' | 'error'
  text: string
}

type SlotResult = { ok?: boolean; error?: unknown } | null | undefined

function reasonOf(value: unknown): string {
  if (!value) return ''
  if (typeof value === 'string') return value
  if (typeof value === 'object') {
    const rec = value as Record<string, unknown>
    const nested = rec.error
    if (nested && nested !== value) return reasonOf(nested)
    return String(rec.message || rec.code || '')
  }
  return String(value)
}

/** 绑定后网关会停调度并重载槽位；重载失败时槽位保持停调度，不能报成功。 */
export function bindOutcome(done: string, worker: SlotResult): Outcome {
  if (worker && worker.ok === false) {
    const reason = reasonOf(worker.error)
    return {
      level: 'warning',
      text: `${done}，但槽位重载失败${reason ? `（${reason}）` : ''}，该槽已停止调度，修好后需手动恢复调度`,
    }
  }
  return { level: 'success', text: done }
}

export type ProxyEditResult = {
  workers?: { vm_id: string; ok: boolean; error?: string | null }[]
  egress?: { ok?: boolean; error?: string | null } | null
}

export function editOutcome(data: ProxyEditResult): Outcome {
  const problems: string[] = []
  const failed = (data.workers || []).filter((w) => !w.ok)
  if (failed.length) {
    problems.push(
      `${failed.length} 台槽位重载失败：${failed.map((w) => w.vm_id).join('、')}`
    )
  }
  if (data.egress && data.egress.ok === false) {
    const reason = reasonOf(data.egress.error)
    problems.push(`出口转发重启失败${reason ? `（${reason}）` : ''}`)
  }
  if (!problems.length) return { level: 'success', text: '已保存' }
  return { level: 'warning', text: `已保存，但${problems.join('；')}` }
}

export type ProbeAllResult = {
  ok?: boolean
  error?: string
  total?: number
  results?: { ok?: boolean }[]
}

export function probeAllOutcome(data: ProbeAllResult): Outcome {
  if (data.ok === false) {
    if (data.error === 'probe_in_progress') {
      return { level: 'info', text: '上一轮探测还没结束，稍后刷新看结果' }
    }
    return { level: 'error', text: data.error || '探测失败' }
  }
  const rows = data.results || []
  const ok = rows.filter((r) => r.ok).length
  return {
    level: 'success',
    text: `代理探测完成 ${ok}/${data.total ?? rows.length}`,
  }
}

export function disableConfirmText(bound: number): string {
  return bound
    ? `禁用将影响 ${bound} 个账号。保留原绑定，重新启用或换绑前无法使用此出口。`
    : '禁用后这条代理不再接受新绑定。确认禁用？'
}

export function deleteConfirmText(bound: number): string {
  return bound
    ? `删除将影响 ${bound} 个账号。原出口将不可用，需重新绑定代理才能恢复。`
    : '删除这条代理？'
}
