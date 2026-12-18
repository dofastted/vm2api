import { lazy, Suspense, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  RefusalDeviceBlock,
  RefusalGuardConfig,
  RefusalSessionBlock,
} from '@/types/panel-routing'
import type {
  UsageLogRow,
  UsageLogsBatchResult,
} from '@/types/panel-usage-logs'
import { Fingerprint, Search, ShieldBan, ShieldOff, X } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  COARSE_TARGET_CLASS,
  CopyIconButton,
  EmptyNotice,
  Group,
  handleRovingRadioKeyDown,
  LoadError,
  LoadingPulse,
  RISK_TAB_TRIGGER_CLASS,
  ToggleItem,
  ToggleList,
  TrashButton,
} from './blocks'
import { refusalGuardsQueryOptions } from './queries'
import { formatBanReasonLabel, formatDurationMinutes } from './upstream-400'

const LazyRiskPolicyForm = lazy(() =>
  import('./risk-policy-form').then((m) => ({ default: m.RiskPolicyForm }))
)

type GuardConfirm = {
  title: string
  desc: string
  confirmText: string
  path: string
  body?: Record<string, unknown>
  toastText: string
}

function matchesNeedle(
  values: Array<string | null | undefined>,
  needle: string
) {
  return (
    !needle ||
    values.some((v) =>
      String(v || '')
        .toLowerCase()
        .includes(needle)
    )
  )
}

const SIMILARITY_CHOICES = [80, 85, 90, 95] as const

function shortFp(fp: string) {
  const s = String(fp || '')
  if (s.length <= 16) return s
  return `${s.slice(0, 10)}…${s.slice(-6)}`
}

export function RefusalSettings({
  section,
  onDirtyChange,
}: {
  section: 'preflight' | 'jev'
  onDirtyChange: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(refusalGuardsQueryOptions())
  const similarityGroupRef = useRef<HTMLDivElement>(null)
  const focusSimilarity = (val: number) => {
    const idx = SIMILARITY_CHOICES.indexOf(
      val as (typeof SIMILARITY_CHOICES)[number]
    )
    if (idx < 0) return
    similarityGroupRef.current
      ?.querySelectorAll<HTMLButtonElement>('[role="radio"]')
      ?.[idx]?.focus()
  }

  const save = useMutation({
    mutationFn: (patch: Partial<RefusalGuardConfig>) =>
      api<RefusalGuardConfig>('/api/panel/refusal-guards', {
        method: 'PUT',
        body: JSON.stringify(patch),
      }),
    onSuccess: async (data) => {
      toast.success(section === 'jev' ? '已保存降级策略' : '已保存前置策略')
      qc.setQueryData(refusalGuardsQueryOptions().queryKey, data)
    },
    onError: (error: Error, patch) => {
      toast.error(error.message)
      if (
        patch.similarity != null &&
        similarityGroupRef.current?.contains(document.activeElement)
      ) {
        const reverted = q.data?.similarity ?? 90
        queueMicrotask(() => focusSimilarity(reverted))
      }
    },
  })

  if (q.error) return <LoadError error={q.error} />
  if (!q.data) return <LoadingPulse />
  const data = q.data
  const similarity = data.similarity ?? 90
  const activeSimilarity =
    save.isPending && save.variables?.similarity != null
      ? save.variables.similarity
      : similarity
  const sessionBlockLabel = formatDurationMinutes(
    data.risk_audit?.session_block_minutes
  )

  return (
    <div className='space-y-8 p-4'>
      {section === 'preflight' && (
        <Group
          title='何时拦截'
          hint='上游策略拒答回填为指纹。重复命中返回不可重试的 400；相似匹配只比较用户正文。开关立即生效。'
        >
          <ToggleList>
            {(
              [
                [
                  '封锁拒答会话',
                  `同时控制上游拒答永久封锁、上游 400 ${sessionBlockLabel}封锁与 JEV 会话封锁；关闭后不再拦截已封锁会话，不受下面拒答缓存总开关影响。`,
                  data.session_block_enabled !== false,
                  false,
                  (session_block_enabled: boolean) =>
                    save.mutate({ session_block_enabled }),
                ],
                [
                  'Google 429 会话封禁',
                  `默认关闭（不拦截 Google 请求）。开启后 Google/Gemini 上游 429 触发止损并封锁该会话 ${sessionBlockLabel}。`,
                  data.gemini_429_block_enabled === true,
                  data.session_block_enabled === false,
                  (gemini_429_block_enabled: boolean) =>
                    save.mutate({ gemini_429_block_enabled }),
                ],
                [
                  '拦截重复拒答',
                  'REFUSAL_GUARD=0 时不使用拒答缓存',
                  data.enabled,
                  false,
                  (enabled: boolean) => save.mutate({ enabled }),
                ],
                [
                  '近似拦截',
                  '不含共享 system',
                  data.similarity_enabled !== false,
                  !data.enabled,
                  (similarity_enabled: boolean) =>
                    save.mutate({ similarity_enabled }),
                ],
                [
                  '启用分级封禁',
                  '设备／机器按违规次数升级；违规会话永久阻止。',
                  data.device_block_enabled !== false,
                  !data.enabled,
                  (device_block_enabled: boolean) =>
                    save.mutate({ device_block_enabled }),
                ],
              ] as const
            ).map(([label, desc, checked, extraDisabled, onChange]) => (
              <ToggleItem key={label} label={label} desc={desc}>
                <Switch
                  checked={checked}
                  disabled={save.isPending || extraDisabled}
                  onCheckedChange={onChange}
                />
              </ToggleItem>
            ))}
            <ToggleItem label='相似度' desc='越高越不容易误伤'>
              <div
                ref={similarityGroupRef}
                role='radiogroup'
                aria-label='相似度'
                aria-busy={
                  save.isPending && save.variables?.similarity != null
                    ? true
                    : undefined
                }
                className='flex rounded-lg bg-muted p-0.5'
              >
                {SIMILARITY_CHOICES.map((choice, index) => (
                  <button
                    key={choice}
                    type='button'
                    role='radio'
                    aria-checked={activeSimilarity === choice}
                    aria-disabled={save.isPending || undefined}
                    tabIndex={activeSimilarity === choice ? 0 : -1}
                    disabled={
                      !data.enabled || data.similarity_enabled === false
                    }
                    onClick={() => {
                      if (!save.isPending) save.mutate({ similarity: choice })
                    }}
                    onKeyDown={(e) =>
                      handleRovingRadioKeyDown(
                        e,
                        SIMILARITY_CHOICES.length,
                        index,
                        (next) => {
                          if (!save.isPending) {
                            save.mutate({
                              similarity: SIMILARITY_CHOICES[next],
                            })
                          }
                        }
                      )
                    }
                    className={cn(
                      'min-h-6 cursor-pointer rounded-md px-2 py-1 text-xs text-muted-foreground tabular-nums transition-colors duration-200 hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-not-allowed disabled:opacity-50 aria-checked:bg-background aria-checked:text-foreground aria-checked:shadow-sm',
                      COARSE_TARGET_CLASS
                    )}
                  >
                    {choice}%
                  </button>
                ))}
              </div>
            </ToggleItem>
          </ToggleList>
        </Group>
      )}
      <Suspense fallback={<LoadingPulse />}>
        <LazyRiskPolicyForm
          key={JSON.stringify(data.risk_audit)}
          section={section}
          value={data.risk_audit}
          pending={save.isPending}
          onDirtyChange={onDirtyChange}
          onSave={(risk_audit) => save.mutate({ risk_audit })}
        />
      </Suspense>
    </div>
  )
}

export function RefusalRecords({
  onOpen,
}: {
  onOpen: (row: UsageLogRow) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(refusalGuardsQueryOptions())
  const [tab, setTab] = useState<'devices' | 'sessions' | 'fingerprints'>(
    'devices'
  )
  const [query, setQuery] = useState('')
  const [activeOnly, setActiveOnly] = useState(false)
  const [confirm, setConfirm] = useState<GuardConfirm | null>(null)

  const source = useMutation({
    mutationFn: async (
      item: Pick<
        RefusalDeviceBlock | RefusalSessionBlock,
        'source_request_id' | 'session_id'
      >
    ) => {
      const params = new URLSearchParams({
        request_id: item.source_request_id || '',
        include_muted: '1',
        limit: '1',
      })
      if (item.session_id) params.set('session_id', item.session_id)
      const result = await api<UsageLogsBatchResult>(
        `/api/panel/usage-logs?${params}`
      )
      if (!result.logs[0]) throw new Error('原始请求日志已过保留期或未保存。')
      return result.logs[0]
    },
    onSuccess: onOpen,
    onError: (error: Error) => toast.error(error.message),
  })

  const guardAction = useMutation({
    mutationFn: (action: GuardConfirm) =>
      api<RefusalGuardConfig>(action.path, {
        method: 'DELETE',
        body: action.body ? JSON.stringify(action.body) : undefined,
      }),
    onSuccess: async (_, action) => {
      toast.success(action.toastText)
      setConfirm(null)
      await qc.invalidateQueries({
        queryKey: refusalGuardsQueryOptions().queryKey,
      })
    },
    onError: (error: Error) => toast.error(error.message),
  })

  if (q.error) return <LoadError error={q.error} />
  if (!q.data) return <LoadingPulse />
  const data = q.data
  const devices = data.devices ?? []
  const deviceCount = data.device_count ?? devices.length
  const sessions = data.sessions ?? []
  const sessionCount = data.session_count ?? sessions.length
  const nowMs = Date.now()
  const needle = query.trim().toLowerCase()
  const isDeviceActive = (item: RefusalDeviceBlock) =>
    !item.expires_at || Date.parse(item.expires_at) > nowMs
  const activeDeviceCount = devices.filter(isDeviceActive).length
  const filteredDevices = devices.filter(
    (item) =>
      (!activeOnly || isDeviceActive(item)) &&
      matchesNeedle(
        [item.identity_value, item.device_id, item.session_id, item.reason],
        needle
      )
  )
  const filteredSessions = sessions.filter((item) =>
    matchesNeedle(
      [item.session_id, item.reason, item.preview, item.model],
      needle
    )
  )
  const filteredItems = data.items.filter((item) =>
    matchesNeedle(
      [item.fingerprint, item.preview, item.error_message, item.model],
      needle
    )
  )

  const recordTabs = [
    {
      id: 'devices' as const,
      label: '设备与会话封禁',
      count: deviceCount,
      icon: ShieldBan,
    },
    {
      id: 'sessions' as const,
      label: '根会话封锁',
      count: sessionCount,
      icon: ShieldOff,
    },
    {
      id: 'fingerprints' as const,
      label: '拒答指纹',
      count: data.count,
      icon: Fingerprint,
    },
  ]

  return (
    <Tabs
      value={tab}
      onValueChange={(next) =>
        setTab(next as 'devices' | 'sessions' | 'fingerprints')
      }
      className='space-y-4 p-4'
    >
      <div className='flex flex-wrap items-center justify-between gap-3'>
        <TabsList
          aria-label='封禁与拒答分类'
          className='h-auto flex-wrap justify-start gap-1 rounded-lg border bg-muted/40 p-1'
        >
          {recordTabs.map(({ id, label, count, icon: Icon }) => (
            <TabsTrigger key={id} value={id} className={RISK_TAB_TRIGGER_CLASS}>
              <Icon className='size-3.5 shrink-0' aria-hidden='true' />
              <span>{label}</span>
              <span className='py-0.2 rounded bg-muted px-1.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
                {count}
              </span>
            </TabsTrigger>
          ))}
        </TabsList>

        <div className='flex flex-wrap items-center gap-2'>
          <search className='relative w-56 sm:w-64'>
            <Search
              aria-hidden='true'
              className='pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground'
            />
            <Input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder='搜索设备、会话、原因或正文…'
              aria-label='搜索封禁与拒答记录'
              className='h-8 pr-8 pl-8 text-xs'
            />
            {query ? (
              <Tooltip>
                <TooltipTrigger asChild>
                  <button
                    type='button'
                    aria-label='清空搜索'
                    onClick={() => setQuery('')}
                    className={cn(
                      'absolute top-1/2 right-1.5 inline-flex size-6 -translate-y-1/2 cursor-pointer items-center justify-center rounded text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                      COARSE_TARGET_CLASS
                    )}
                  >
                    <X className='size-3.5' aria-hidden='true' />
                  </button>
                </TooltipTrigger>
                <TooltipContent>清空搜索</TooltipContent>
              </Tooltip>
            ) : null}
          </search>
          {tab === 'devices' ? (
            <>
              <button
                type='button'
                aria-pressed={activeOnly}
                onClick={() => setActiveOnly((v) => !v)}
                className={cn(
                  'inline-flex h-8 cursor-pointer items-center gap-1.5 rounded-md border px-2.5 text-xs transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
                  activeOnly
                    ? 'border-select-border bg-select-surface font-medium text-foreground'
                    : 'border-border bg-card text-muted-foreground hover:text-foreground'
                )}
              >
                仅看生效中
                <span className='font-mono text-[11px] tabular-nums opacity-75'>
                  {activeDeviceCount}
                </span>
              </button>
              <Button
                size='sm'
                variant='destructive-outline'
                className='h-8 cursor-pointer text-xs'
                disabled={!deviceCount || guardAction.isPending}
                onClick={() =>
                  setConfirm({
                    title: '解除全部设备与会话封禁',
                    desc: '将同时清空全部设备与根会话封禁，解除后对应设备和会话可以再次请求。拒答指纹仍在，相同或近似正文仍会被拦。',
                    confirmText: '解除全部封禁',
                    path: '/api/panel/refusal-device-blocks',
                    body: { confirm: true },
                    toastText: '已清空全部设备与根会话封禁',
                  })
                }
              >
                <ShieldOff aria-hidden='true' />
                解除全部封禁
              </Button>
            </>
          ) : null}
          {tab === 'sessions' ? (
            <Button
              size='sm'
              variant='destructive-outline'
              className='h-8 cursor-pointer text-xs'
              disabled={!sessionCount || guardAction.isPending}
              onClick={() =>
                setConfirm({
                  title: '解除全部根会话封禁',
                  desc: '解除后所有被永久封锁的会话可以再次转发。',
                  confirmText: '解除全部会话',
                  path: '/api/panel/refusal-session-blocks',
                  body: { confirm: true },
                  toastText: '已清空根会话封禁',
                })
              }
            >
              <ShieldOff aria-hidden='true' />
              解除全部会话
            </Button>
          ) : null}
          {tab === 'fingerprints' ? (
            <TrashButton
              className='h-8 text-xs'
              disabled={!data.count || guardAction.isPending}
              onClick={() =>
                setConfirm({
                  title: '清空拒答缓存',
                  desc: '清空后同样请求会再次转发到上游。已封禁的设备与会话不会一起解除。',
                  confirmText: '清空全部指纹',
                  path: '/api/panel/refusal-guards',
                  body: { confirm: true },
                  toastText: '已清空拒答缓存',
                })
              }
            >
              清空全部指纹
            </TrashButton>
          ) : null}
        </div>
      </div>

      <TabsContent value='devices' className='mt-0'>
        {filteredDevices.length ? (
          <ul className='max-h-96 divide-y divide-[var(--hairline)] overflow-y-auto rounded-xl border'>
            {filteredDevices.map((item) => {
              const expired =
                !!item.expires_at && Date.parse(item.expires_at) <= nowMs
              const permanent = !item.expires_at
              const displayId = item.identity_value || item.device_id
              return (
                <li
                  key={item.device_id}
                  className={cn(
                    'flex flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 transition-colors duration-150 hover:bg-muted/35',
                    expired && 'opacity-65'
                  )}
                >
                  <div className='min-w-0 flex-1 space-y-1'>
                    <div className='flex flex-wrap items-center gap-1.5 text-xs'>
                      <span
                        className={cn(
                          'rounded px-1.5 py-0.5 text-[11px] font-medium whitespace-nowrap',
                          permanent
                            ? 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]'
                            : expired
                              ? 'bg-[var(--status-none-bg)] text-[var(--status-none)]'
                              : 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]'
                        )}
                      >
                        {permanent ? '永久封禁' : expired ? '已到期' : '冷却中'}
                      </span>
                      <span className='text-muted-foreground'>
                        {item.subject_kind === 'session' ? '会话' : '设备'}
                      </span>
                      <code className='font-mono break-all text-foreground'>
                        {displayId}
                      </code>
                      <CopyIconButton
                        value={displayId}
                        label={
                          item.subject_kind === 'session'
                            ? '会话 ID'
                            : '设备 ID'
                        }
                      />
                    </div>
                    <p className='text-xs text-muted-foreground tabular-nums'>
                      {formatBanReasonLabel(item.reason)} · 第 {item.violations}{' '}
                      次违规 · 命中 {item.hit_count} 次 ·{' '}
                      {item.expires_at
                        ? `${expired ? '已于' : '封禁至'} ${fmtExpiresAt(item.expires_at)}`
                        : '永久有效'}
                    </p>
                    {item.subject_kind !== 'session' && item.session_id ? (
                      <p className='text-[11px] break-all text-[var(--text-tertiary)]'>
                        触发会话：
                        <code className='font-mono text-muted-foreground'>
                          {item.session_id}
                        </code>
                      </p>
                    ) : null}
                  </div>
                  <RecordActions
                    hasSource={Boolean(item.source_request_id)}
                    sourceDisabled={source.isPending}
                    unblockLabel={`解除 ${displayId} 封禁`}
                    onSource={() => source.mutate(item)}
                    onUnblock={() =>
                      setConfirm({
                        title:
                          item.subject_kind === 'session'
                            ? '解除这个会话封禁'
                            : '解除这个设备封禁',
                        desc: `解除后 ${displayId} 的新请求不再因此封禁记录被拦。`,
                        confirmText: '解除封禁',
                        path: '/api/panel/refusal-device-blocks',
                        body: { device_id: item.device_id },
                        toastText:
                          item.subject_kind === 'session'
                            ? '已解除会话封禁'
                            : '已解除设备封禁',
                      })
                    }
                  />
                </li>
              )
            })}
          </ul>
        ) : (
          <EmptyBox
            icon={ShieldBan}
            message={
              query || activeOnly
                ? '没有符合当前筛选条件的设备或会话封禁记录。'
                : '当前没有设备或会话封禁记录。'
            }
          />
        )}
      </TabsContent>

      <TabsContent value='sessions' className='mt-0'>
        {filteredSessions.length ? (
          <ul className='max-h-96 divide-y divide-[var(--hairline)] overflow-y-auto rounded-xl border'>
            {filteredSessions.map((item) => (
              <li
                key={item.session_id}
                className='flex flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 transition-colors duration-150 hover:bg-muted/35'
              >
                <div className='min-w-0 flex-1 space-y-1'>
                  <div className='flex flex-wrap items-center gap-1.5 text-xs'>
                    <span className='rounded bg-[var(--status-bad-bg)] px-1.5 py-0.5 text-[11px] font-medium whitespace-nowrap text-[var(--status-bad)]'>
                      永久封锁
                    </span>
                    <code className='font-mono break-all text-foreground'>
                      {item.session_id}
                    </code>
                    <CopyIconButton value={item.session_id} label='会话 ID' />
                  </div>
                  {item.preview ? (
                    <p
                      className='line-clamp-2 text-xs text-muted-foreground'
                      title={item.preview}
                    >
                      {item.preview}
                    </p>
                  ) : null}
                  <p className='text-xs text-muted-foreground tabular-nums'>
                    {formatBanReasonLabel(item.reason || 'upstream_refusal')}
                    {item.model ? ` · ${item.model}` : ''} · 命中{' '}
                    {item.hit_count} 次 · {fmtExpiresAt(item.last_seen_at)}
                  </p>
                </div>
                <RecordActions
                  hasSource={Boolean(item.source_request_id)}
                  sourceDisabled={source.isPending}
                  unblockLabel={`解除会话 ${item.session_id} 封禁`}
                  onSource={() => source.mutate(item)}
                  onUnblock={() =>
                    setConfirm({
                      title: '解除这个根会话封禁',
                      desc: `解除后会话 ${item.session_id}（及其子 Agent）可再次转发。`,
                      confirmText: '解除封禁',
                      path: '/api/panel/refusal-session-blocks',
                      body: { session_id: item.session_id },
                      toastText: '已解除会话封禁',
                    })
                  }
                />
              </li>
            ))}
          </ul>
        ) : (
          <EmptyBox
            icon={ShieldOff}
            message={
              query
                ? '没有匹配该关键字的封禁会话。'
                : '当前没有被永久封锁的根会话。'
            }
          />
        )}
      </TabsContent>

      <TabsContent value='fingerprints' className='mt-0'>
        {filteredItems.length ? (
          <ul className='max-h-96 divide-y divide-[var(--hairline)] overflow-y-auto rounded-xl border'>
            {filteredItems.map((item) => (
              <li
                key={item.fingerprint}
                className='flex items-center justify-between gap-2 px-3.5 py-2.5 transition-colors duration-150 hover:bg-muted/35'
              >
                <div className='min-w-0 flex-1 space-y-1'>
                  <p
                    className='line-clamp-2 text-sm break-words'
                    title={item.preview || undefined}
                  >
                    {item.preview || '（无预览）'}
                  </p>
                  {item.error_message ? (
                    <p
                      className='line-clamp-2 text-xs break-words text-muted-foreground'
                      title={item.error_message}
                    >
                      {item.error_message}
                    </p>
                  ) : null}
                  <p className='truncate font-mono text-xs text-[var(--text-tertiary)] tabular-nums'>
                    {item.model || '—'} · {shortFp(item.fingerprint)} · 命中{' '}
                    {item.hit_count} 次 · {fmtExpiresAt(item.last_seen_at)}
                  </p>
                </div>
                <TrashButton
                  className='h-7 shrink-0 px-2.5 text-xs'
                  aria-label={`删除指纹 ${shortFp(item.fingerprint)}`}
                  onClick={() =>
                    setConfirm({
                      title: '删除这条指纹',
                      desc: `删除后「${item.preview || shortFp(item.fingerprint)}」会再次打上游。`,
                      confirmText: '删除指纹',
                      path: `/api/panel/refusal-guards/${item.fingerprint}`,
                      toastText: '已删除指纹',
                    })
                  }
                >
                  删除指纹
                </TrashButton>
              </li>
            ))}
          </ul>
        ) : (
          <EmptyBox
            icon={Fingerprint}
            message={
              query ? '没有匹配的拒答指纹。' : '还没有上游拒答指纹记录。'
            }
          />
        )}
      </TabsContent>
      <ConfirmDialog
        open={confirm !== null}
        onOpenChange={(open) => {
          if (!open && !guardAction.isPending) setConfirm(null)
        }}
        title={confirm?.title || ''}
        desc={confirm?.desc || ''}
        confirmText={confirm?.confirmText || '确认'}
        cancelBtnText='取消'
        destructive
        isLoading={guardAction.isPending}
        handleConfirm={() => {
          if (confirm) guardAction.mutate(confirm)
        }}
      />
    </Tabs>
  )
}

function EmptyBox({
  icon,
  message,
}: {
  icon: typeof ShieldBan
  message: string
}) {
  return (
    <div className='rounded-xl border'>
      <EmptyNotice icon={icon} message={message} />
    </div>
  )
}

function RecordActions({
  hasSource,
  sourceDisabled,
  unblockLabel,
  onSource,
  onUnblock,
}: {
  hasSource: boolean
  sourceDisabled: boolean
  unblockLabel: string
  onSource: () => void
  onUnblock: () => void
}) {
  return (
    <div className='flex shrink-0 items-center gap-1.5'>
      {hasSource ? (
        <Button
          size='sm'
          variant='outline'
          className='h-7 cursor-pointer px-2.5 text-xs'
          disabled={sourceDisabled}
          onClick={onSource}
        >
          原始日志
        </Button>
      ) : null}
      <Button
        size='sm'
        variant='destructive-outline'
        className='h-7 cursor-pointer px-2.5 text-xs'
        aria-label={unblockLabel}
        onClick={onUnblock}
      >
        <ShieldOff aria-hidden='true' />
        解除封禁
      </Button>
    </div>
  )
}
