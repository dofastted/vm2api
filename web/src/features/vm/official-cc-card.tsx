import { useEffect, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { OfficialCcStatus } from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { StatusMark } from '@/components/status-mark'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  officialCcBootstrapQueryOptions,
  vmQueryOptions,
} from '@/features/vm/queries'

const STEP_LABELS: Record<string, string> = {
  queued: '排队中',
  wipe: '清空旧状态',
  refresh: '刷新过期凭证',
  login: '写入官方登录凭证',
  hello: '首次对话 hello',
  usage: '查询 /usage 额度',
  profile: '读取账号等级与模型',
  seed: '初装后覆写配置',
  telemetry: '写入遥测策略',
  resident: 'hello 后保持常驻',
  done: '完成',
}

export function officialCcStepLabel(step?: string): string {
  return STEP_LABELS[String(step || '')] || step || '准备'
}

export function officialCcErrorHint(err?: string | null): string {
  const s = String(err || '')
  if (!s) return ''
  if (/invalid_grant|refresh token not found|could not be refreshed/i.test(s))
    return '刷新凭证已失效，请重新授权；若已更换新凭证，可再点击一次「执行官方初装」。'
  if (/not logged in|please run \/login/i.test(s))
    return '官方 CLI 尚未完成登录，请确认凭证已写入后再次执行官方初装。'
  if (/timed out|timeout/i.test(s))
    return '首次对话超时，可在本页重新执行一次官方初装。'
  if (/\/usage|usage probe|official-cc-usage/i.test(s))
    return '实例内 /usage 探测重试 2 次仍失败，请检查实例 SOCKS5 代理是否可用后再试。'
  if (/no live oauth|no_credential|credential/i.test(s))
    return '当前实例尚无可用 OAuth 凭证，请先完成授权导入后再执行官方初装。'
  if (/already_running/i.test(s))
    return '官方初装正在进行中，请稍候或刷新查看进度。'
  if (/disabled/i.test(s))
    return '当前已关闭“授权后自动初装”，可在本页手动触发执行。'
  if (/bridge/i.test(s))
    return '实例 SOCKS5 本地代理桥接启动失败，请检查代理配置后重试。'
  return '可在本页再次执行官方初装。'
}

const TRACK: [string, string][] = [
  ['queued', '排队'],
  ['wipe', '清空'],
  ['login', '写入'],
  ['hello', 'hello'],
  ['stats', '额度'],
  ['seed', '覆写配置'],
  ['done', '完成'],
]

function trackIndex(step?: string): number {
  const map: Record<string, number> = {
    queued: 0,
    wipe: 1,
    refresh: 1,
    login: 2,
    hello: 3,
    usage: 4,
    profile: 4,
    seed: 5,
    telemetry: 5,
    resident: 6,
    done: 6,
  }
  const n = map[String(step || '')]
  return n == null ? -1 : n
}

export function OfficialCcTrack({ cc }: { cc: OfficialCcStatus | null }) {
  const st = cc?.status || ''
  const idx = st === 'ok' ? TRACK.length - 1 : trackIndex(cc?.step)
  return (
    <ol className='flex flex-wrap items-center gap-2' aria-label='初装进度'>
      {TRACK.map(([key, label], i) => {
        const on = idx > 0 && i < idx
        const cur =
          st === 'ok' ? i === TRACK.length - 1 : i === Math.max(idx, 0)
        const bad = st === 'error' && cur
        const color = bad
          ? 'var(--status-bad)'
          : on
            ? 'var(--status-ok)'
            : cur
              ? 'var(--status-caution)'
              : 'var(--status-none)'
        return (
          <li key={key} className='inline-flex items-center gap-1 text-[11px]'>
            <span
              aria-hidden='true'
              className='inline-block size-2 rounded-full'
              style={{ background: color }}
            />
            <span
              className={
                cur || on || bad ? 'text-foreground' : 'text-muted-foreground'
              }
            >
              {label}
            </span>
          </li>
        )
      })}
    </ol>
  )
}

export function OfficialCcFacts({ cc }: { cc: OfficialCcStatus | null }) {
  if (!cc) {
    return (
      <p className='text-xs text-muted-foreground'>
        使用当前实例凭证运行一次官方初装，成功后按配置写入设备身份与遥测策略。
      </p>
    )
  }
  const quota =
    cc.hello_ok && (cc.usage_ok || cc.stats_ok)
      ? '额度已探测'
      : cc.hello_ok
        ? 'hello'
        : ''
  const resident = cc.resident_ok ? '常驻中' : cc.resident ? '常驻未拉起' : ''
  const tel =
    cc.telemetry_enabled && cc.telemetry_official
      ? '遥测已对齐'
      : cc.telemetry_enabled
        ? '遥测已写'
        : ''
  const bits = [cc.subscription_type, quota, resident, tel].filter(Boolean)
  return (
    <p className='text-xs text-muted-foreground'>
      {bits.length ? bits.join(' · ') : '初装尚未产出探测结果。'}
    </p>
  )
}

function toneOf(status?: string): StatusTone {
  if (status === 'ok') return { key: 'ok', text: '已完成', cls: 'ok' }
  if (status === 'running') return { key: 'warn', text: '进行中', cls: 'warn' }
  if (status === 'error') return { key: 'bad', text: '失败', cls: 'bad' }
  return { key: 'none', text: '未初装', cls: 'none' }
}

/** `blockedReason` 非空时禁用「执行官方初装」并在按钮旁给出原因（如远端节点）。 */
export function OfficialCcCard({
  vmId,
  enabled = true,
  blockedReason = '',
}: {
  vmId: string
  enabled?: boolean
  blockedReason?: string
}) {
  const qc = useQueryClient()
  const [tracking, setTracking] = useState(false)
  const [awaitingStart, setAwaitingStart] = useState(false)
  const awaitingStartRef = useRef(false)
  const trackingRef = useRef(false)
  const vmIdRef = useRef(vmId)
  vmIdRef.current = vmId
  trackingRef.current = tracking
  const updateTracking = (next: boolean) => {
    trackingRef.current = next
    setTracking(next)
  }
  const updateAwaitingStart = (next: boolean) => {
    awaitingStartRef.current = next
    setAwaitingStart(next)
  }
  const queryEnabled = enabled || awaitingStart || tracking
  const baseQueryOptions = officialCcBootstrapQueryOptions(vmId, queryEnabled)
  const q = useQuery({
    ...baseQueryOptions,
    refetchInterval: (query) => {
      const base =
        typeof baseQueryOptions.refetchInterval === 'function'
          ? baseQueryOptions.refetchInterval(query)
          : false
      return base || (trackingRef.current ? 2500 : false)
    },
  })

  const cc = q.data?.status || null
  const running = cc?.status === 'running'

  // The poll stopping is the only signal a background job finished — say so.
  const seen = useRef<string>('')
  const mountedRef = useRef(true)
  useEffect(() => {
    mountedRef.current = true
    return () => {
      mountedRef.current = false
    }
  }, [])

  useEffect(() => {
    seen.current = ''
    updateTracking(false)
    updateAwaitingStart(false)
  }, [vmId])

  useEffect(() => {
    if (awaitingStart) return
    const st = cc?.status
    if (q.isError) {
      // 状态读取失败（如短暂 503）不代表后台任务结束，保留在途任务的轮询与跨页签跟踪。
      if (st === 'running') {
        seen.current = 'running'
        if (!tracking) updateTracking(true)
      }
      return
    }
    if (!st || st === 'running') {
      if (st === 'running') {
        seen.current = 'running'
        if (!tracking) updateTracking(true)
      } else if (tracking && !q.isFetching) {
        updateTracking(false)
      }
      return
    }
    if (tracking) updateTracking(false)
    if (seen.current !== 'running') return
    seen.current = st
    if (st === 'ok') {
      toast.success(
        '官方初装完成' +
          (cc?.subscription_type ? ` · ${cc.subscription_type}` : '') +
          (cc?.telemetry_official ? ' · 遥测已对齐' : '')
      )
    } else if (st === 'error') {
      const hint = officialCcErrorHint(cc?.error)
      toast.error((cc?.error || '官方初装失败') + (hint ? `。${hint}` : ''))
    }
    qc.invalidateQueries({
      queryKey: vmQueryOptions(vmId).queryKey,
      exact: true,
    })
    qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey })
  }, [awaitingStart, cc, q.isError, q.isFetching, qc, tracking, vmId])

  const run = useMutation({
    mutationFn: (targetVmId: string) =>
      api(
        `/api/panel/vms/${encodeURIComponent(targetVmId)}/official-cc-bootstrap`,
        {
          method: 'POST',
          body: JSON.stringify({ force: true, manual: true }),
        }
      ),
    onMutate: async (targetVmId) => {
      updateAwaitingStart(true)
      seen.current = ''
      await qc.cancelQueries({
        queryKey: officialCcBootstrapQueryOptions(targetVmId).queryKey,
        exact: true,
      })
    },
    onSuccess: async (r, targetVmId) => {
      if (!mountedRef.current || vmIdRef.current !== targetVmId) return
      const d = (r as { scheduled?: boolean; reason?: string }) || {}
      const shouldTrack =
        d.scheduled !== false || d.reason === 'already_running'
      if (d.scheduled === false && d.reason === 'already_initialized') {
        toast.success('当前实例已初装过，未再跑官方 CLI')
      } else if (d.scheduled === false && d.reason === 'disabled') {
        toast.info('设置里关闭了授权后自动初装，本次为手动执行')
      } else if (
        d.scheduled === false &&
        d.reason === 'credential_mode_unsupported'
      ) {
        // 与「刷新凭证」的同名 400 语义不同：这里是初装不适用，不是凭证坏了
        toast.info('官方初装只支持完整 OAuth 凭证，当前实例不适用')
      } else if (d.scheduled === false && d.reason) {
        toast.info(`官方初装未排队 · ${d.reason}`)
      } else {
        toast.success('已排入官方初装，正在跟踪进度')
      }
      const targetKey = officialCcBootstrapQueryOptions(targetVmId).queryKey
      if (!shouldTrack) {
        updateAwaitingStart(false)
        void qc.invalidateQueries({ queryKey: targetKey, exact: true })
        return
      }
      updateTracking(true)
      try {
        // 取消提交前或提交期间可能残留的在途 GET，确保读取的是 POST 之后的状态。
        await qc.cancelQueries({ queryKey: targetKey, exact: true })
        if (!mountedRef.current || vmIdRef.current !== targetVmId) return
        const fresh = await qc.fetchQuery({
          ...officialCcBootstrapQueryOptions(targetVmId, true),
          staleTime: 0,
        })
        if (!mountedRef.current || vmIdRef.current !== targetVmId) return
        const nextStatus = fresh?.status?.status
        if (
          nextStatus === 'running' ||
          nextStatus === 'ok' ||
          nextStatus === 'error'
        ) {
          // 若后台在首次 GET 返回前已完成，仍保留 running 标记以触发一次终态提示与详情刷新。
          seen.current = 'running'
        } else {
          updateTracking(false)
        }
      } catch {
        if (!mountedRef.current || vmIdRef.current !== targetVmId) return
        // 已排入后台任务但首次读取失败，保留跟踪状态等待后续轮询恢复。
        seen.current = 'running'
      } finally {
        if (mountedRef.current && vmIdRef.current === targetVmId) {
          updateAwaitingStart(false)
        }
      }
    },
    onError: (e: Error, targetVmId) => {
      if (!mountedRef.current || vmIdRef.current !== targetVmId) return
      updateAwaitingStart(false)
      toast.error(e.message || '官方初装失败')
      void qc.invalidateQueries({
        queryKey: officialCcBootstrapQueryOptions(targetVmId).queryKey,
        exact: true,
      })
    },
  })

  const tone = toneOf(cc?.status)
  const hint = cc?.status === 'error' ? officialCcErrorHint(cc.error) : ''
  const runLabel = running
    ? '初装进行中…'
    : cc?.status === 'error'
      ? '再次执行官方初装'
      : cc?.status === 'ok'
        ? '重新执行官方初装'
        : '执行官方初装'

  return (
    <Card>
      <CardHeader className='pb-2'>
        <CardTitle className='flex items-center gap-2 text-sm'>
          官方 Claude Code 初装
          <StatusMark tone={tone} variant='pill' />
          {running ? (
            <span className='text-xs font-normal text-muted-foreground'>
              {officialCcStepLabel(cc?.step)}
            </span>
          ) : null}
        </CardTitle>
      </CardHeader>
      <CardContent className='space-y-3'>
        <OfficialCcTrack cc={cc || null} />
        <div className='flex flex-wrap gap-x-3 gap-y-1 text-xs text-muted-foreground'>
          {cc?.subscription_type ? <span>{cc.subscription_type}</span> : null}
          {cc?.available_models?.length ? (
            <span title={cc.available_models.join('\n')}>
              {cc.available_models.length} 个可用模型
            </span>
          ) : null}
          {cc?.hello_ok && (cc?.usage_ok || cc?.stats_ok) ? (
            <span>额度已探测</span>
          ) : cc?.hello_ok ? (
            <span>hello 已完成</span>
          ) : null}
          {cc?.resident_ok ? (
            <span>
              常驻中{cc.resident_pid ? ` · pid ${cc.resident_pid}` : ''}
            </span>
          ) : cc?.resident ? (
            <StatusMark
              tone={{ key: 'warn', text: '常驻未拉起', cls: 'warn' }}
            />
          ) : null}
          {cc?.telemetry_enabled && cc?.telemetry_official ? (
            <span>遥测已对齐</span>
          ) : cc?.telemetry_enabled ? (
            <span>遥测已写</span>
          ) : null}
          {!cc ? (
            <span>
              用当前实例凭证跑一次官方初装。成功后按设置写入官方身份并开遥测。
            </span>
          ) : null}
        </div>

        {q.isError ? (
          <div
            role='alert'
            className='space-y-1 rounded-md border border-destructive/40 bg-destructive/5 p-2 text-xs'
          >
            <div>
              <span className='font-medium'>状态读取失败</span> ·{' '}
              <span className='break-all'>
                {q.error instanceof Error ? q.error.message : '请求失败'}
              </span>
            </div>
            <div className='text-muted-foreground'>
              {running || tracking
                ? '后台初装可能仍在执行，将自动重试或可点击「刷新进度」。'
                : '请点击「刷新进度」重新读取当前状态。'}
            </div>
          </div>
        ) : null}

        {cc?.error ? (
          <div className='space-y-1 rounded-md border border-destructive/40 bg-destructive/5 p-2 text-xs'>
            <div>
              <span className='font-medium'>错误</span> ·{' '}
              <span className='font-mono break-all'>{cc.error}</span>
            </div>
            {hint ? <div className='text-muted-foreground'>{hint}</div> : null}
          </div>
        ) : null}

        <div className='flex flex-wrap items-center gap-2'>
          <Button
            size='sm'
            variant={cc?.status === 'error' ? 'default' : 'outline'}
            disabled={
              running ||
              awaitingStart ||
              tracking ||
              run.isPending ||
              !!blockedReason
            }
            onClick={() => {
              if (
                running ||
                awaitingStartRef.current ||
                trackingRef.current ||
                run.isPending ||
                blockedReason
              ) {
                return
              }
              run.mutate(vmId)
            }}
          >
            {run.isPending
              ? '提交中…'
              : awaitingStart
                ? '确认状态中…'
                : runLabel}
          </Button>
          <Button
            size='sm'
            variant='ghost'
            disabled={awaitingStart || (running && !q.isError) || q.isFetching}
            onClick={() => q.refetch()}
          >
            {q.isError
              ? q.isFetching
                ? '读取中…'
                : '刷新进度'
              : running
                ? '每 2.5s 自动刷新'
                : q.isFetching
                  ? '读取中…'
                  : '刷新进度'}
          </Button>
          {blockedReason ? (
            <span className='text-xs text-muted-foreground'>
              {blockedReason}
            </span>
          ) : null}
        </div>
      </CardContent>
    </Card>
  )
}
