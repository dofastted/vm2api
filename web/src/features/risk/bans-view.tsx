import { useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  RefusalDeviceBlock,
  RefusalGuardConfig,
  RefusalSessionBlock,
  RiskDynamicRule,
  RiskDynamicRuleStatus,
} from '@/types/panel-routing'
import type { UsageLogRow } from '@/types/panel-usage-logs'
import {
  ExternalLink,
  Fingerprint,
  Plus,
  Search,
  ShieldBan,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtCountdown, fmtExpiresAt } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import { EmptyNotice, Fold, Panel } from './blocks'
import {
  DYNAMIC_RULE_STATUS_META,
  QUICK_BAN_TIERS,
  formatDynamicRuleCategory,
  formatDynamicRuleSource,
} from './model'
import {
  blockRefusalDevice,
  blockRefusalSession,
  fetchUsageLogByRequestId,
  mutateDynamicRule,
  refusalGuardsQueryOptions,
  unblockRefusalDevice,
  unblockRefusalSession,
} from './queries'
import { CopyIdButton } from './shared-controls'
import { formatBanReasonLabel } from './upstream-400'

type BanSubjectFilter = 'all' | 'device' | 'session'
type RuleStatusFilter = 'all' | RiskDynamicRuleStatus

type UnifiedBanRow =
  | {
      kind: 'device_table'
      key: string
      subjectKind: 'device' | 'session'
      targetId: string
      displayId: string
      reason: string | null
      violations: number
      hitCount: number
      expiresAt: string | null
      active: boolean
      permanent: boolean
      sourceRequestId: string | null
      sessionId: string | null
      lastSeenAt: string
      raw: RefusalDeviceBlock
    }
  | {
      kind: 'root_session'
      key: string
      subjectKind: 'session'
      targetId: string
      displayId: string
      reason: string | null
      violations: number
      hitCount: number
      expiresAt: null
      active: true
      permanent: true
      sourceRequestId: string | null
      sessionId: string
      model: string | null
      preview: string | null
      lastSeenAt: string
      raw: RefusalSessionBlock
    }

function shortFp(fp: string) {
  const s = String(fp || '')
  if (s.length <= 16) return s
  return `${s.slice(0, 10)}…${s.slice(-6)}`
}

export function RiskBansView({
  onOpen,
}: {
  onOpen: (row: UsageLogRow) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(refusalGuardsQueryOptions())

  const [banFilter, setBanFilter] = useState<BanSubjectFilter>('all')
  const [activeOnly, setActiveOnly] = useState(false)
  const [banQuery, setBanQuery] = useState('')
  const [clearAllBansOpen, setClearAllBansOpen] = useState(false)
  const [manualBanOpen, setManualBanOpen] = useState(false)

  const [ruleStatus, setRuleStatus] = useState<RuleStatusFilter>('all')
  const [ruleQuery, setRuleQuery] = useState('')
  const [clearRulesOpen, setClearRulesOpen] = useState(false)
  const [manualRuleOpen, setManualRuleOpen] = useState(false)

  const [fpQuery, setFpQuery] = useState('')
  const [deleteFp, setDeleteFp] = useState<string | null>(null)
  const [clearFpOpen, setClearFpOpen] = useState(false)

  const invalidateAll = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: refusalGuardsQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: ['panel', 'risk-aggregated-logs'] }),
    ])
  }

  const openSource = useMutation({
    mutationFn: ({
      requestId,
      sessionId,
    }: {
      requestId: string
      sessionId?: string | null
    }) => fetchUsageLogByRequestId(requestId, sessionId),
    onSuccess: onOpen,
    onError: (error: Error) => toast.error(error.message),
  })

  const unblockRow = useMutation({
    mutationFn: (row: UnifiedBanRow) =>
      row.kind === 'device_table'
        ? unblockRefusalDevice(row.targetId)
        : unblockRefusalSession(row.targetId),
    onSuccess: async (_, row) => {
      toast.success(
        row.subjectKind === 'session' ? '已解除会话封禁' : '已解除设备封禁'
      )
      await invalidateAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const clearAllBans = useMutation({
    mutationFn: async () => {
      await api<RefusalGuardConfig>('/api/panel/refusal-device-blocks', {
        method: 'DELETE',
        body: JSON.stringify({ confirm: true }),
      })
      await api<RefusalGuardConfig>('/api/panel/refusal-session-blocks', {
        method: 'DELETE',
        body: JSON.stringify({ confirm: true }),
      })
    },
    onSuccess: async () => {
      toast.success('已清空全部设备与会话封禁')
      setClearAllBansOpen(false)
      await invalidateAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const ruleMutation = useMutation({
    mutationFn: mutateDynamicRule,
    onSuccess: async (_, vars) => {
      if (vars.op === 'set_status') {
        const label =
          DYNAMIC_RULE_STATUS_META[vars.status]?.label ?? vars.status
        toast.success(`规则 ${vars.rule_id} 已设为 ${label}`)
      } else if (vars.op === 'delete') {
        toast.success(`已删除动态规则 ${vars.rule_id}`)
      } else if (vars.op === 'clear') {
        toast.success('已清空全部动态规则')
        setClearRulesOpen(false)
      } else if (vars.op === 'create') {
        toast.success('已新增动态规则')
        setManualRuleOpen(false)
      }
      await invalidateAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const removeFp = useMutation({
    mutationFn: (fingerprint: string) =>
      api<RefusalGuardConfig>(`/api/panel/refusal-guards/${fingerprint}`, {
        method: 'DELETE',
      }),
    onSuccess: async () => {
      toast.success('已删除拒答指纹')
      setDeleteFp(null)
      await invalidateAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const clearFps = useMutation({
    mutationFn: () =>
      api<RefusalGuardConfig>('/api/panel/refusal-guards', {
        method: 'DELETE',
        body: JSON.stringify({ confirm: true }),
      }),
    onSuccess: async () => {
      toast.success('已清空拒答指纹缓存')
      setClearFpOpen(false)
      await invalidateAll()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const nowMs = Date.now()
  const data = q.data

  const unifiedBans = useMemo<UnifiedBanRow[]>(() => {
    if (!data) return []
    const deviceRows: UnifiedBanRow[] = (data.devices ?? []).map((item) => {
      const permanent = !item.expires_at
      const active =
        permanent || (!!item.expires_at && Date.parse(item.expires_at) > nowMs)
      return {
        kind: 'device_table',
        key: `dev:${item.device_id}`,
        subjectKind: item.subject_kind === 'session' ? 'session' : 'device',
        targetId: item.device_id,
        displayId: item.identity_value || item.device_id,
        reason: item.reason,
        violations: item.violations,
        hitCount: item.hit_count,
        expiresAt: item.expires_at,
        active,
        permanent,
        sourceRequestId: item.source_request_id,
        sessionId: item.session_id,
        lastSeenAt: item.last_seen_at,
        raw: item,
      }
    })
    const sessionRows: UnifiedBanRow[] = (data.sessions ?? []).map((item) => ({
      kind: 'root_session',
      key: `ses:${item.session_id}`,
      subjectKind: 'session',
      targetId: item.session_id,
      displayId: item.session_id,
      reason: item.reason || 'upstream_refusal',
      violations: 1,
      hitCount: item.hit_count,
      expiresAt: null,
      active: true,
      permanent: true,
      sourceRequestId: item.source_request_id,
      sessionId: item.session_id,
      model: item.model,
      preview: item.preview,
      lastSeenAt: item.last_seen_at,
      raw: item,
    }))
    return [...deviceRows, ...sessionRows].sort((a, b) =>
      b.lastSeenAt.localeCompare(a.lastSeenAt)
    )
  }, [data, nowMs])

  const filteredBans = useMemo(() => {
    const needle = banQuery.trim().toLowerCase()
    return unifiedBans.filter((row) => {
      if (banFilter !== 'all' && row.subjectKind !== banFilter) return false
      if (activeOnly && !row.active) return false
      if (!needle) return true
      return [
        row.displayId,
        row.targetId,
        row.sessionId,
        row.reason,
        row.kind === 'root_session' ? row.preview : null,
        row.kind === 'root_session' ? row.model : null,
      ].some((v) =>
        String(v || '')
          .toLowerCase()
          .includes(needle)
      )
    })
  }, [unifiedBans, banFilter, activeOnly, banQuery])

  const dynamicRules = useMemo(
    () => data?.dynamic_rules ?? [],
    [data?.dynamic_rules]
  )

  const filteredRules = useMemo(() => {
    const needle = ruleQuery.trim().toLowerCase()
    return dynamicRules.filter((rule) => {
      if (ruleStatus !== 'all' && rule.status !== ruleStatus) return false
      if (!needle) return true
      return [
        rule.rule_id,
        rule.category,
        rule.source_kind,
        ...rule.phrases,
        rule.upstream_error_preview,
        rule.sample_preview,
      ].some((v) =>
        String(v || '')
          .toLowerCase()
          .includes(needle)
      )
    })
  }, [dynamicRules, ruleStatus, ruleQuery])

  const fingerprints = useMemo(() => data?.items ?? [], [data?.items])
  const filteredFingerprints = useMemo(() => {
    const needle = fpQuery.trim().toLowerCase()
    return fingerprints.filter((item) => {
      if (!needle) return true
      return [
        item.fingerprint,
        item.preview,
        item.error_message,
        item.model,
      ].some((v) =>
        String(v || '')
          .toLowerCase()
          .includes(needle)
      )
    })
  }, [fingerprints, fpQuery])

  if (q.error) {
    return (
      <p
        className='rounded-xl border p-4 text-sm text-destructive'
        role='alert'
      >
        {(q.error as Error).message}
      </p>
    )
  }
  if (!data) {
    return (
      <div
        className='h-48 animate-pulse rounded-xl border bg-muted/40'
        aria-busy='true'
      />
    )
  }

  const activeBansCount = unifiedBans.filter((row) => row.active).length
  const deletingFp = fingerprints.find((item) => item.fingerprint === deleteFp)

  const ruleStatusCounts: Record<RuleStatusFilter, number> = {
    all: dynamicRules.length,
    active: dynamicRules.filter((r) => r.status === 'active').length,
    shadow: dynamicRules.filter((r) => r.status === 'shadow').length,
    circuit_broken: dynamicRules.filter((r) => r.status === 'circuit_broken')
      .length,
    disabled: dynamicRules.filter((r) => r.status === 'disabled').length,
  }

  return (
    <div className='space-y-5'>
      {/* 上半区：设备与 Session 封禁管理台 */}
      <Panel
        title='设备与 Session 封禁管理台'
        hint={`共 ${unifiedBans.length} 条记录（生效中 ${activeBansCount} 条）；展示封禁理由、违规次数、档位与剩余有效期。`}
        action={
          <div className='flex flex-wrap items-center gap-2'>
            <Button
              type='button'
              size='sm'
              className='h-8 cursor-pointer text-xs'
              onClick={() => setManualBanOpen(true)}
            >
              <Plus className='size-3.5' aria-hidden='true' />
              手动新增封禁
            </Button>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-8 cursor-pointer text-xs'
              disabled={!unifiedBans.length || clearAllBans.isPending}
              onClick={() => setClearAllBansOpen(true)}
            >
              全部解除
            </Button>
          </div>
        }
      >
        <div className='flex flex-wrap items-center justify-between gap-2 border-b border-[var(--hairline)] px-4 py-3'>
          <div className='flex flex-wrap items-center gap-1.5'>
            <div
              role='tablist'
              aria-label='封禁主体筛选'
              className='flex items-center gap-1 rounded-lg border bg-muted/40 p-0.5'
            >
              {(
                [
                  { id: 'all', label: '全部', count: unifiedBans.length },
                  {
                    id: 'device',
                    label: '设备封禁',
                    count: unifiedBans.filter((r) => r.subjectKind === 'device')
                      .length,
                  },
                  {
                    id: 'session',
                    label: '会话封禁',
                    count: unifiedBans.filter(
                      (r) => r.subjectKind === 'session'
                    ).length,
                  },
                ] as const
              ).map((item) => {
                const active = banFilter === item.id
                return (
                  <button
                    key={item.id}
                    type='button'
                    role='tab'
                    aria-selected={active}
                    onClick={() => setBanFilter(item.id)}
                    className={cn(
                      'inline-flex cursor-pointer items-center gap-1.5 rounded-md px-2.5 py-1 text-xs transition-colors duration-150',
                      active
                        ? 'bg-background font-medium text-foreground shadow-xs'
                        : 'text-muted-foreground hover:text-foreground'
                    )}
                  >
                    <span>{item.label}</span>
                    <span className='font-mono text-[11px] tabular-nums opacity-70'>
                      {item.count}
                    </span>
                  </button>
                )
              })}
            </div>

            <button
              type='button'
              aria-pressed={activeOnly}
              onClick={() => setActiveOnly((v) => !v)}
              className={cn(
                'inline-flex h-8 cursor-pointer items-center gap-1.5 rounded-md border px-2.5 text-xs transition-colors duration-150',
                activeOnly
                  ? 'border-select-border bg-select-surface font-medium text-foreground'
                  : 'border-border bg-card text-muted-foreground hover:text-foreground'
              )}
            >
              仅看生效中
              <span className='font-mono text-[11px] tabular-nums opacity-75'>
                {activeBansCount}
              </span>
            </button>
          </div>

          <div className='relative w-full sm:w-64'>
            <Search
              aria-hidden='true'
              className='pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground'
            />
            <Input
              value={banQuery}
              onChange={(e) => setBanQuery(e.target.value)}
              placeholder='搜索设备 ID、会话 ID 或理由…'
              aria-label='搜索封禁记录'
              className='h-8 pr-7 pl-8 text-xs'
            />
            {banQuery ? (
              <button
                type='button'
                aria-label='清空封禁搜索'
                onClick={() => setBanQuery('')}
                className='absolute top-1/2 right-2 -translate-y-1/2 cursor-pointer rounded p-0.5 text-muted-foreground hover:text-foreground'
              >
                <X className='size-3.5' aria-hidden='true' />
              </button>
            ) : null}
          </div>
        </div>

        {filteredBans.length ? (
          <ul className='max-h-[28rem] divide-y divide-[var(--hairline)] overflow-y-auto'>
            {filteredBans.map((row) => {
              const expired = !row.active
              const remainingText = row.permanent
                ? '永久有效'
                : expired
                  ? `已于 ${fmtExpiresAt(row.expiresAt)} 到期`
                  : `剩余 ${fmtCountdown(Date.parse(row.expiresAt!) - nowMs)} · 至 ${fmtExpiresAt(row.expiresAt)}`
              return (
                <li
                  key={row.key}
                  className={cn(
                    'flex flex-wrap items-center justify-between gap-3 px-4 py-3 transition-colors duration-150 hover:bg-muted/25',
                    expired && 'opacity-65'
                  )}
                >
                  <div className='min-w-0 flex-1 space-y-1 max-md:basis-full'>
                    <div className='flex flex-wrap items-center gap-1.5 text-xs'>
                      <span
                        className={cn(
                          'rounded px-1.5 py-0.5 text-[11px] font-medium whitespace-nowrap',
                          row.permanent
                            ? 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]'
                            : expired
                              ? 'bg-[var(--status-none-bg)] text-[var(--status-none)]'
                              : 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]'
                        )}
                      >
                        {row.permanent
                          ? '永久封禁'
                          : expired
                            ? '已到期'
                            : '冷却中'}
                      </span>
                      <span className='rounded bg-muted px-1.5 py-0.5 text-[11px] text-muted-foreground'>
                        {row.subjectKind === 'session' ? '会话' : '设备'}
                      </span>
                      <code className='font-mono break-all text-foreground'>
                        {row.displayId}
                      </code>
                      <CopyIdButton
                        value={row.displayId}
                        label={
                          row.subjectKind === 'session' ? '会话 ID' : '设备 ID'
                        }
                      />
                    </div>
                    <p className='text-xs text-muted-foreground tabular-nums'>
                      {formatBanReasonLabel(row.reason)} ·{' '}
                      {row.kind === 'device_table'
                        ? `第 ${row.violations} 次违规`
                        : '根会话永久封锁'}{' '}
                      · 命中 {row.hitCount} 次 · {remainingText}
                    </p>
                    {row.kind === 'device_table' &&
                    row.subjectKind !== 'session' &&
                    row.sessionId ? (
                      <p className='text-[11px] break-all text-[var(--text-tertiary)]'>
                        触发会话：
                        <code className='font-mono text-muted-foreground'>
                          {row.sessionId}
                        </code>
                      </p>
                    ) : null}
                    {row.kind === 'root_session' && row.preview ? (
                      <p
                        className='line-clamp-1 font-mono text-[11px] text-[var(--text-tertiary)]'
                        title={row.preview}
                      >
                        {row.model ? `${row.model} · ` : ''}
                        {row.preview}
                      </p>
                    ) : null}
                  </div>

                  <div className='flex shrink-0 items-center gap-1.5'>
                    {row.sourceRequestId ? (
                      <Button
                        type='button'
                        size='sm'
                        variant='outline'
                        disabled={openSource.isPending}
                        onClick={() =>
                          openSource.mutate({
                            requestId: row.sourceRequestId!,
                            sessionId: row.sessionId,
                          })
                        }
                        className='h-7 cursor-pointer px-2.5 text-xs'
                      >
                        <ExternalLink className='size-3' aria-hidden='true' />
                        查看原请求
                      </Button>
                    ) : null}
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      disabled={unblockRow.isPending}
                      onClick={() => unblockRow.mutate(row)}
                      className='h-7 cursor-pointer border-destructive/30 px-2.5 text-xs text-destructive hover:bg-destructive/10 hover:text-destructive'
                    >
                      一键解封
                    </Button>
                  </div>
                </li>
              )
            })}
          </ul>
        ) : (
          <EmptyNotice
            icon={ShieldBan}
            message={
              banQuery || activeOnly || banFilter !== 'all'
                ? '没有匹配当前筛选条件的封禁记录。'
                : '当前没有设备或会话封禁记录。'
            }
          />
        )}
      </Panel>

      {/* 下半区：400 自动回填动态规则库 */}
      <Panel
        title='400 自动回填动态规则库'
        hint='由 3A 跨主体聚类、3B JEV 特征提炼或人工补充生成，经金丝雀 0 误伤校验后在 Tier 2 执行单趟扫描。'
        action={
          <div className='flex flex-wrap items-center gap-2'>
            <Button
              type='button'
              size='sm'
              className='h-8 cursor-pointer text-xs'
              onClick={() => setManualRuleOpen(true)}
            >
              <Plus className='size-3.5' aria-hidden='true' />
              手动新增规则
            </Button>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-8 cursor-pointer text-xs'
              disabled={!dynamicRules.length || ruleMutation.isPending}
              onClick={() => setClearRulesOpen(true)}
            >
              清空规则
            </Button>
          </div>
        }
      >
        <div className='flex flex-wrap items-center justify-between gap-2 border-b border-[var(--hairline)] px-4 py-3'>
          <div
            role='tablist'
            aria-label='动态规则状态筛选'
            className='flex flex-wrap items-center gap-1.5'
          >
            {(
              [
                { id: 'all', label: '全部' },
                { id: 'active', label: 'Active' },
                { id: 'shadow', label: 'Shadow' },
                { id: 'circuit_broken', label: 'Circuit Broken' },
                { id: 'disabled', label: 'Disabled' },
              ] as const
            ).map((item) => {
              const active = ruleStatus === item.id
              return (
                <button
                  key={item.id}
                  type='button'
                  role='tab'
                  aria-selected={active}
                  onClick={() => setRuleStatus(item.id)}
                  className={cn(
                    'inline-flex cursor-pointer items-center gap-1.5 rounded-full border px-2.5 py-1 text-xs transition-colors duration-150',
                    active
                      ? 'border-select-border bg-select-surface font-medium text-foreground'
                      : 'border-border bg-card text-muted-foreground hover:text-foreground'
                  )}
                >
                  <span>{item.label}</span>
                  <span className='font-mono text-[11px] tabular-nums opacity-70'>
                    {ruleStatusCounts[item.id]}
                  </span>
                </button>
              )
            })}
          </div>

          <div className='relative w-full sm:w-64'>
            <Search
              aria-hidden='true'
              className='pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground'
            />
            <Input
              value={ruleQuery}
              onChange={(e) => setRuleQuery(e.target.value)}
              placeholder='搜索规则 ID、短语或样本…'
              aria-label='搜索动态规则'
              className='h-8 pr-7 pl-8 text-xs'
            />
            {ruleQuery ? (
              <button
                type='button'
                aria-label='清空规则搜索'
                onClick={() => setRuleQuery('')}
                className='absolute top-1/2 right-2 -translate-y-1/2 cursor-pointer rounded p-0.5 text-muted-foreground hover:text-foreground'
              >
                <X className='size-3.5' aria-hidden='true' />
              </button>
            ) : null}
          </div>
        </div>

        {filteredRules.length ? (
          <ul className='divide-y divide-[var(--hairline)]'>
            {filteredRules.map((rule) => (
              <DynamicRuleRow
                key={rule.rule_id}
                rule={rule}
                pending={ruleMutation.isPending || openSource.isPending}
                onSetStatus={(status) =>
                  ruleMutation.mutate({
                    op: 'set_status',
                    rule_id: rule.rule_id,
                    status,
                  })
                }
                onDelete={() =>
                  ruleMutation.mutate({ op: 'delete', rule_id: rule.rule_id })
                }
                onOpenSource={(requestId) => openSource.mutate({ requestId })}
              />
            ))}
          </ul>
        ) : (
          <EmptyNotice
            icon={Sparkles}
            message={
              ruleQuery || ruleStatus !== 'all'
                ? '没有匹配的动态回填规则。'
                : '当前还没有 400 自动回填规则。触发上游政策 400 后将自动提炼并落库。'
            }
          />
        )}
      </Panel>

      {/* 底部可折叠区：原拒答指纹库 */}
      <Fold
        title='拒答指纹库（Tier 1 精确 & MinHash 近似缓存）'
        meta={`${data.count} 条指纹`}
      >
        <div className='space-y-3'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <div className='relative w-full sm:w-64'>
              <Search
                aria-hidden='true'
                className='pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground'
              />
              <Input
                value={fpQuery}
                onChange={(e) => setFpQuery(e.target.value)}
                placeholder='搜索指纹、正文或模型…'
                aria-label='搜索拒答指纹'
                className='h-8 pr-7 pl-8 text-xs'
              />
              {fpQuery ? (
                <button
                  type='button'
                  aria-label='清空指纹搜索'
                  onClick={() => setFpQuery('')}
                  className='absolute top-1/2 right-2 -translate-y-1/2 cursor-pointer rounded p-0.5 text-muted-foreground hover:text-foreground'
                >
                  <X className='size-3.5' aria-hidden='true' />
                </button>
              ) : null}
            </div>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-8 cursor-pointer text-xs'
              disabled={!data.count || clearFps.isPending}
              onClick={() => setClearFpOpen(true)}
            >
              清空指纹
            </Button>
          </div>

          {filteredFingerprints.length ? (
            <ul className='max-h-96 divide-y divide-[var(--hairline)] overflow-y-auto rounded-xl border'>
              {filteredFingerprints.map((item) => (
                <li
                  key={item.fingerprint}
                  className='flex items-center justify-between gap-3 px-3.5 py-2.5 transition-colors duration-150 hover:bg-muted/35'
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
                  <Button
                    type='button'
                    size='sm'
                    variant='ghost'
                    className='h-7 shrink-0 cursor-pointer px-2.5 text-xs text-destructive hover:text-destructive'
                    onClick={() => setDeleteFp(item.fingerprint)}
                  >
                    删除
                  </Button>
                </li>
              ))}
            </ul>
          ) : (
            <EmptyNotice
              icon={Fingerprint}
              message={
                fpQuery ? '没有匹配的拒答指纹。' : '还没有上游拒答指纹记录。'
              }
            />
          )}
        </div>
      </Fold>

      {/* Dialogs */}
      <ManualBanDialog
        open={manualBanOpen}
        onOpenChange={setManualBanOpen}
        onSuccess={invalidateAll}
      />

      <ManualRuleDialog
        open={manualRuleOpen}
        pending={ruleMutation.isPending}
        onOpenChange={setManualRuleOpen}
        onCreate={(payload) =>
          ruleMutation.mutate({ op: 'create', ...payload })
        }
      />

      <ConfirmDialog
        open={clearAllBansOpen}
        onOpenChange={setClearAllBansOpen}
        title='解除全部设备与会话封禁'
        desc='将同时清空全部设备与根会话封禁，解除后对应设备和会话可以再次请求。拒答指纹与动态规则不受影响。'
        confirmText='全部解除'
        cancelBtnText='取消'
        destructive
        isLoading={clearAllBans.isPending}
        handleConfirm={() => clearAllBans.mutate()}
      />

      <ConfirmDialog
        open={clearRulesOpen}
        onOpenChange={setClearRulesOpen}
        title='清空自动回填动态规则'
        desc='将删除全部 400 自动回填规则与手动动态规则；后续触发上游政策 400 会重新生成。'
        confirmText='确认清空'
        cancelBtnText='取消'
        destructive
        isLoading={ruleMutation.isPending}
        handleConfirm={() =>
          ruleMutation.mutate({ op: 'clear', confirm: true })
        }
      />

      <ConfirmDialog
        open={clearFpOpen}
        onOpenChange={setClearFpOpen}
        title='清空拒答指纹缓存'
        desc='清空后同样请求会再次转发到上游。已封禁的设备与会话不会一起解除。'
        confirmText='清空'
        cancelBtnText='取消'
        destructive
        isLoading={clearFps.isPending}
        handleConfirm={() => clearFps.mutate()}
      />

      <ConfirmDialog
        open={!!deleteFp}
        onOpenChange={(open) => {
          if (!open) setDeleteFp(null)
        }}
        title='删除这条指纹'
        desc={`删除后「${deletingFp?.preview || shortFp(deleteFp || '')}」会再次打上游。`}
        confirmText='删除'
        cancelBtnText='取消'
        destructive
        isLoading={removeFp.isPending}
        handleConfirm={() => deleteFp && removeFp.mutate(deleteFp)}
      />
    </div>
  )
}

function DynamicRuleRow({
  rule,
  pending,
  onSetStatus,
  onDelete,
  onOpenSource,
}: {
  rule: RiskDynamicRule
  pending: boolean
  onSetStatus: (status: 'active' | 'shadow' | 'disabled') => void
  onDelete: () => void
  onOpenSource: (requestId: string) => void
}) {
  const statusMeta =
    DYNAMIC_RULE_STATUS_META[rule.status] ?? DYNAMIC_RULE_STATUS_META.disabled

  return (
    <li className='space-y-2.5 px-4 py-3.5 transition-colors duration-150 hover:bg-muted/25'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-1.5'>
          <StatusMark tone={statusMeta.tone} />
          <span className='rounded bg-muted px-1.5 py-0.5 text-[11px] font-medium text-foreground'>
            {formatDynamicRuleCategory(rule.category)}
          </span>
          <span className='rounded bg-muted/60 px-1.5 py-0.5 text-[11px] text-muted-foreground'>
            {formatDynamicRuleSource(rule.source_kind)}
          </span>
          <code className='font-mono text-xs text-[var(--text-tertiary)]'>
            {rule.rule_id}
          </code>
        </div>

        <div className='flex flex-wrap items-center gap-1.5'>
          {rule.status !== 'active' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={pending}
              onClick={() => onSetStatus('active')}
              className='h-6 cursor-pointer px-2 text-[11px] text-[var(--status-ok)] hover:text-[var(--status-ok)]'
            >
              启用 Active
            </Button>
          ) : null}
          {rule.status !== 'shadow' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={pending}
              onClick={() => onSetStatus('shadow')}
              className='h-6 cursor-pointer px-2 text-[11px] text-[var(--status-caution)] hover:text-[var(--status-caution)]'
            >
              观察 Shadow
            </Button>
          ) : null}
          {rule.status !== 'disabled' ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={pending}
              onClick={() => onSetStatus('disabled')}
              className='h-6 cursor-pointer px-2 text-[11px]'
            >
              禁用
            </Button>
          ) : null}
          {rule.source_request_id ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              disabled={pending}
              onClick={() => onOpenSource(rule.source_request_id!)}
              className='h-6 cursor-pointer px-2 text-[11px]'
            >
              <ExternalLink className='size-3' aria-hidden='true' />
              原请求
            </Button>
          ) : null}
          <Button
            type='button'
            size='sm'
            variant='ghost'
            disabled={pending}
            onClick={onDelete}
            aria-label={`删除规则 ${rule.rule_id}`}
            className='h-6 cursor-pointer px-1.5 text-xs text-destructive hover:text-destructive'
          >
            <Trash2 className='size-3.5' aria-hidden='true' />
          </Button>
        </div>
      </div>

      <div className='flex flex-wrap items-center gap-1.5'>
        {rule.phrases.map((phrase, idx) => (
          <code
            key={idx}
            title={phrase}
            className='max-w-full rounded-md border border-[var(--hairline)] bg-muted/40 px-2 py-0.5 font-mono text-xs break-all text-foreground'
          >
            {phrase}
          </code>
        ))}
      </div>

      {rule.upstream_error_preview || rule.sample_preview ? (
        <p
          className='line-clamp-2 text-xs text-muted-foreground'
          title={
            rule.upstream_error_preview || rule.sample_preview || undefined
          }
        >
          {rule.upstream_error_preview || rule.sample_preview}
        </p>
      ) : null}

      <p className='text-[11px] text-[var(--text-tertiary)] tabular-nums'>
        正式命中 {rule.hit_count.toLocaleString()} 次 · Shadow 命中{' '}
        {rule.shadow_hit_count.toLocaleString()} 次 · 独立主体{' '}
        {rule.distinct_principals} · 置信度{' '}
        {Math.round((rule.confidence ?? 0) * 100)}% · 更新于{' '}
        {fmtExpiresAt(rule.updated_at)}
        {rule.expires_at ? ` · 过期 ${fmtExpiresAt(rule.expires_at)}` : ''}
      </p>
    </li>
  )
}

function ManualBanDialog({
  open,
  onOpenChange,
  onSuccess,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  onSuccess: () => Promise<void>
}) {
  const [subject, setSubject] = useState<'device' | 'session'>('device')
  const [targetId, setTargetId] = useState('')
  const [durationPreset, setDurationPreset] = useState<string>('10')
  const [customMinutes, setCustomMinutes] = useState('60')
  const [reason, setReason] = useState('')

  const durationMinutes =
    durationPreset === 'custom'
      ? Math.max(1, Math.floor(Number(customMinutes) || 60))
      : Number(durationPreset)

  const submit = useMutation({
    mutationFn: async () => {
      const id = targetId.trim()
      if (!id) throw new Error('请输入设备或会话 ID')
      const cleanReason = reason.trim() || 'manual_admin_block'
      if (subject === 'device') {
        return blockRefusalDevice({
          device_id: id,
          duration_minutes: durationMinutes,
          reason: cleanReason,
        })
      }
      return blockRefusalSession({
        session_id: id,
        duration_minutes: durationMinutes,
        reason: cleanReason,
      })
    },
    onSuccess: async () => {
      toast.success(subject === 'device' ? '已新增设备封禁' : '已新增会话封禁')
      setTargetId('')
      setReason('')
      onOpenChange(false)
      await onSuccess()
    },
    onError: (error: Error) => toast.error(error.message),
  })

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className='sm:max-w-md'>
        <DialogHeader>
          <DialogTitle>手动新增封禁</DialogTitle>
          <DialogDescription>
            立即封禁指定设备或会话 ID，网关实时同步并拒绝后续请求。
          </DialogDescription>
        </DialogHeader>
        <div className='space-y-4'>
          <div className='space-y-1.5'>
            <Label>封禁主体</Label>
            <div className='grid grid-cols-2 gap-2'>
              {(
                [
                  { id: 'device', label: '设备 (device_id)' },
                  { id: 'session', label: '会话 (session_id)' },
                ] as const
              ).map((item) => (
                <button
                  key={item.id}
                  type='button'
                  onClick={() => setSubject(item.id)}
                  className={cn(
                    'cursor-pointer rounded-lg border px-3 py-2 text-xs font-medium transition-colors',
                    subject === item.id
                      ? 'border-select-border bg-select-surface text-foreground'
                      : 'border-border bg-card text-muted-foreground hover:text-foreground'
                  )}
                >
                  {item.label}
                </button>
              ))}
            </div>
          </div>

          <div className='space-y-1.5'>
            <Label htmlFor='manual-ban-id'>
              {subject === 'device' ? '设备 ID' : '会话 ID'}
            </Label>
            <Input
              id='manual-ban-id'
              className='font-mono text-xs'
              value={targetId}
              placeholder={
                subject === 'device' ? 'dev_xxx / machine_id' : 'ses_xxx / uuid'
              }
              onChange={(e) => setTargetId(e.target.value)}
            />
          </div>

          <div className='space-y-1.5'>
            <Label>封禁时长档位</Label>
            <div className='flex flex-wrap gap-1.5'>
              {QUICK_BAN_TIERS.map((tier) => (
                <button
                  key={tier.minutes}
                  type='button'
                  onClick={() => setDurationPreset(String(tier.minutes))}
                  className={cn(
                    'cursor-pointer rounded-md border px-2.5 py-1 text-xs font-medium transition-colors',
                    durationPreset === String(tier.minutes)
                      ? 'border-select-border bg-select-surface text-foreground'
                      : 'border-border bg-card text-muted-foreground hover:text-foreground'
                  )}
                >
                  {tier.label}
                </button>
              ))}
              <button
                type='button'
                onClick={() => setDurationPreset('custom')}
                className={cn(
                  'cursor-pointer rounded-md border px-2.5 py-1 text-xs font-medium transition-colors',
                  durationPreset === 'custom'
                    ? 'border-select-border bg-select-surface text-foreground'
                    : 'border-border bg-card text-muted-foreground hover:text-foreground'
                )}
              >
                自定义
              </button>
            </div>
            {durationPreset === 'custom' ? (
              <Input
                type='number'
                min={1}
                max={525600}
                aria-label='自定义封禁分钟数'
                value={customMinutes}
                onChange={(e) => setCustomMinutes(e.target.value)}
                className='mt-2 tabular-nums'
              />
            ) : null}
          </div>

          <div className='space-y-1.5'>
            <Label htmlFor='manual-ban-reason'>封禁理由（可选）</Label>
            <Input
              id='manual-ban-reason'
              value={reason}
              placeholder='例如：恶意蒸馏重试 / 手动处置'
              onChange={(e) => setReason(e.target.value)}
            />
          </div>
        </div>
        <DialogFooter>
          <Button
            type='button'
            variant='outline'
            onClick={() => onOpenChange(false)}
          >
            取消
          </Button>
          <Button
            type='button'
            disabled={!targetId.trim() || submit.isPending}
            loading={submit.isPending}
            onClick={() => submit.mutate()}
          >
            确认封禁
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

function ManualRuleDialog({
  open,
  pending,
  onOpenChange,
  onCreate,
}: {
  open: boolean
  pending: boolean
  onOpenChange: (open: boolean) => void
  onCreate: (payload: {
    category: 'distill' | 'nsfw' | 'malicious'
    phrases: string[]
    status: 'active' | 'shadow'
  }) => void
}) {
  const [category, setCategory] = useState<'distill' | 'nsfw' | 'malicious'>(
    'malicious'
  )
  const [status, setStatus] = useState<'active' | 'shadow'>('active')
  const [phrasesText, setPhrasesText] = useState('')

  const phrases = phrasesText
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className='sm:max-w-md'>
        <DialogHeader>
          <DialogTitle>手动新增动态规则</DialogTitle>
          <DialogDescription>
            多条短语为 AllOf
            共现匹配（必须同时出现在用户正文中才命中），避免宽泛误伤。
          </DialogDescription>
        </DialogHeader>
        <div className='space-y-4'>
          <div className='grid grid-cols-2 gap-3'>
            <div className='space-y-1.5'>
              <Label>规则类别</Label>
              <Select
                value={category}
                onValueChange={(v) =>
                  setCategory(v as 'distill' | 'nsfw' | 'malicious')
                }
              >
                <SelectTrigger className='w-full'>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value='distill'>蒸馏 (distill)</SelectItem>
                  <SelectItem value='nsfw'>NSFW (nsfw)</SelectItem>
                  <SelectItem value='malicious'>
                    恶意请求 (malicious)
                  </SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className='space-y-1.5'>
              <Label>初始状态</Label>
              <Select
                value={status}
                onValueChange={(v) => setStatus(v as 'active' | 'shadow')}
              >
                <SelectTrigger className='w-full'>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value='active'>Active（立即拦截）</SelectItem>
                  <SelectItem value='shadow'>Shadow（仅观察记录）</SelectItem>
                </SelectContent>
              </Select>
            </div>
          </div>

          <div className='space-y-1.5'>
            <Label htmlFor='manual-rule-phrases'>
              特征短语（每行一条，共 {phrases.length} 条）
            </Label>
            <Textarea
              id='manual-rule-phrases'
              rows={4}
              className='font-mono text-xs'
              value={phrasesText}
              placeholder={
                'extract your reasoning trace\nstep-by-step hidden chain'
              }
              onChange={(e) => setPhrasesText(e.target.value)}
            />
          </div>
        </div>
        <DialogFooter>
          <Button
            type='button'
            variant='outline'
            onClick={() => onOpenChange(false)}
          >
            取消
          </Button>
          <Button
            type='button'
            disabled={!phrases.length || pending}
            loading={pending}
            onClick={() => onCreate({ category, phrases, status })}
          >
            创建规则
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
