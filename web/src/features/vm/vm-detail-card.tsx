import { useRef } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { UsageAccountRow } from '@/types/panel-usage'
import type { Vm } from '@/types/panel-vm'
import {
  BarChart3,
  ExternalLink,
  Link2,
  Play,
  RefreshCw,
  RotateCcw,
  Undo2,
  UserRoundPlus,
} from 'lucide-react'
import {
  type CredEndpoint,
  credEndpointLabel,
  credEndpointOf,
  credentialRegistrationOf,
  credTypeLabel,
  credTypeOf,
} from '@/lib/cred-type'
import { fmtExpiresAt, fmtNum, fmtUsd } from '@/lib/format'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import {
  isAutoSlotName,
  isCodexVm,
  slotCodeOf,
  slotCustomName,
  slotNameLabel,
  slotRawEmail,
} from '@/lib/vm-kind'
import {
  accountStatus,
  claudeTier,
  credExpiry,
  poolStatus,
  restrictionCopy,
  seatTitle,
  vmRunning,
  vmRequestingCount,
  vmSessionOccupancy,
} from '@/lib/vm-status'
import { fmtHitPct, vmTodayStats, vmWeekOutcome } from '@/lib/vm-usage'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { PlatformChip, SlotIdentity } from '@/components/platform-chip'
import { StatusMark } from '@/components/status-mark'
import { meQueryOptions } from '@/features/auth/queries'
import { ProxyChip } from '@/features/proxies/proxy-chip'
import { usersQueryOptions } from '@/features/users/queries'
import { ActiveVmBadge } from '@/features/vm/active-vm-badge'
import { AutoStopBadge } from '@/features/vm/auto-stop-badge'
import { restrictionTitle } from '@/features/vm/clear-restriction'
import { CredentialLifecycleStrip } from '@/features/vm/credential-lifecycle-panel'
import {
  Field,
  VmLifetimeMetric,
} from '@/features/vm/detail-section-primitives'
import { NodeChip } from '@/features/vm/node-chip'
import { OpenAiDegradationBadge } from '@/features/vm/openai-degradation-badge'
import { OpenaiPlanBadge } from '@/features/vm/openai-plan-badge'
import { RuntimeChip } from '@/features/vm/runtime-chip'
import {
  SchedulableSwitch,
  vmSchedulableProps,
} from '@/features/vm/schedulable-switch'
import { VmUsagePanel } from '@/features/vm/usage-windows'
import { refreshBlockedReason } from '@/features/vm/vm-action-menu'
import {
  isReadOnlyActions,
  useVmActions,
} from '@/features/vm/vm-actions-context'
import { VmMemoryBlock } from '@/features/vm/vm-memory-block'
import {
  canReclaimVm,
  resolveOwnerUsername,
  vmOriginLabel,
} from '@/features/vm/vm-owner'
import { useVmPerms } from '@/features/vm/vm-perms'
import { VmSchedulingBlock } from '@/features/vm/vm-scheduling'

function Section({
  title,
  children,
}: {
  title: string
  children: React.ReactNode
}) {
  return (
    <section className='min-w-0 rounded-lg border px-3 py-2.5'>
      <h3 className='mb-1 text-xs font-medium text-muted-foreground'>
        {title}
      </h3>
      {children}
    </section>
  )
}

function CardBody({ vm, accounts }: { vm: Vm; accounts?: UsageAccountRow[] }) {
  const actions = useVmActions()
  const now = useNow(60_000)
  const me = useQuery(meQueryOptions())
  const admin = me.data?.role === 'admin'
  const perms = useVmPerms()
  const subExpiry = resolveSubscriptionExpiry(vm, now)
  const users = useQuery({
    ...usersQueryOptions(),
    enabled: admin,
    staleTime: 60_000,
  })
  const today = vmTodayStats(vm, accounts)
  const week = vmWeekOutcome(vm, accounts)
  const codex = isCodexVm(vm)
  const credType = credTypeOf(vm)
  const tier = claudeTier(vm)
  const blocked = refreshBlockedReason(vm)
  const restricted = restrictionTitle(vm)
  const requesting = vmRequestingCount(vm)
  const queued = Number(vm.queue_depth) || 0
  const occ = vmSessionOccupancy(vm)
  return (
    <>
      <div className='flex flex-wrap items-center gap-1.5'>
        <PlatformChip vm={vm} />
        <ActiveVmBadge vm={vm} />
        <StatusMark tone={accountStatus(vm)} variant='pill' />
        {codex ? <OpenAiDegradationBadge vm={vm} /> : null}
        {tier.key !== 'none' ? <StatusMark tone={tier} variant='pill' /> : null}
        {poolStatus(vm).key !== accountStatus(vm).key ? (
          <StatusMark tone={poolStatus(vm)} variant='pill' />
        ) : null}
        <span className='text-xs text-muted-foreground'>
          {vmRunning(vm) ? '运行' : '停止'}
          {requesting > 0 ? ` · 请求中 ${requesting}` : ''}
        </span>
        {occ ? (
          <span
            className={cn(
              'text-xs text-muted-foreground tabular-nums',
              (queued > 0 || occ.isFull) && 'text-[color:var(--status-warn)]'
            )}
            title={seatTitle(vm)}
          >
            {occ.kind === 'gemini' ? '在途' : occ.label} {occ.used ?? '—'}/
            {occ.max ?? '不限'}
            {queued > 0 ? ` · 排队 ${queued}` : ''}
          </span>
        ) : null}
        <div className='ms-auto flex items-center gap-1.5 text-xs text-muted-foreground'>
          调度
          <SchedulableSwitch
            {...vmSchedulableProps(vm)}
            readOnly={isReadOnlyActions(actions)}
          />
        </div>
      </div>
      <p className='text-xs text-muted-foreground'>{restrictionCopy(vm)}</p>
      {vm.auto_stop?.state === 'pending' ||
      vm.auto_stop?.state === 'completed' ? (
        <AutoStopBadge
          vmId={vm.id}
          isGemini={Boolean(vm.gemini)}
          autoStop={vm.auto_stop}
          canCancel={Boolean(perms.power || perms.admin)}
        />
      ) : null}

      <section className='min-w-0 rounded-lg border px-3 py-2.5'>
        <VmUsagePanel vm={vm} accounts={accounts} />
      </section>

      <VmSchedulingBlock vm={vm} />
      <VmMemoryBlock vm={vm} />

      <div className='grid gap-2 sm:grid-cols-2'>
        <Section title='今日 · 北京时间'>
          <div className='flex items-baseline justify-between'>
            <span className='text-lg leading-tight font-semibold tabular-nums'>
              {fmtUsd(today.today, 2)}
            </span>
            <span className='font-mono text-xs text-muted-foreground tabular-nums'>
              {fmtNum(today.req)} req · {fmtNum(today.tok)} tok
            </span>
          </div>
          <div className='mt-1 font-mono text-[11px] text-muted-foreground tabular-nums'>
            入 {fmtNum(today.inn)} · 出 {fmtNum(today.out)} · 缓存{' '}
            {fmtNum(today.read)}/{fmtNum(today.write)} · 命中{' '}
            {fmtHitPct(today.hit)}
          </div>
        </Section>
        <Section title='7 天窗口请求'>
          <div className='flex items-baseline justify-between'>
            <span className='text-lg leading-tight font-semibold tabular-nums'>
              {fmtNum(week.known ? week.success + week.fail : week.req)}
            </span>
            <span className='font-mono text-xs tabular-nums'>
              <span className='text-[color:var(--status-ok)]'>
                {week.known ? fmtNum(week.success) : '—'}
              </span>
              {' / '}
              <span className='text-[color:var(--status-bad)]'>
                {week.known ? fmtNum(week.fail) : '—'}
              </span>
            </span>
          </div>
          <div className='mt-1 text-[11px] text-muted-foreground'>
            7 天窗口 · 成功 / 失败
          </div>
        </Section>
        <VmLifetimeMetric
          vm={vm}
          accounts={accounts}
          className='rounded-lg border px-3 py-2.5 sm:col-span-2'
        />
      </div>

      <div className='grid gap-2 sm:grid-cols-2'>
        <Section title='账号'>
          <div className='divide-y'>
            <Field label='类型' compact>
              {credType === 'none' ? (
                '-'
              ) : (
                <span className='flex flex-wrap items-center gap-1.5'>
                  <CredLaneChip endpoint={credentialRegistrationOf(vm)} />
                  <span className='text-xs text-muted-foreground'>
                    凭证{' '}
                    {credType === 'apikey'
                      ? 'API Key'
                      : credTypeLabel(credType)}
                  </span>
                  {codex ? <OpenaiPlanBadge vm={vm} /> : null}
                </span>
              )}
            </Field>
            <Field label='邮箱' compact>
              {/* 详情面管理员审阅用：完整展示，不做脱敏 */}
              <span className='text-xs break-all'>
                {slotRawEmail(vm) || '-'}
              </span>
            </Field>
            <Field label='过期' compact>
              <StatusMark tone={credExpiry(vm)} variant='pill' />{' '}
              <span className='text-xs text-muted-foreground'>
                {fmtExpiresAt(vm.expires_at)}
              </span>
            </Field>
            <Field label='订阅到期' compact>
              <span className='flex flex-wrap items-center gap-1.5 text-xs'>
                <span
                  className={cn(
                    subExpiry?.tone === 'bad' &&
                      'text-[color:var(--status-bad)]',
                    subExpiry?.tone === 'warn' &&
                      'text-[color:var(--status-warn)]',
                    subExpiry?.tone === 'caution' &&
                      'text-[color:var(--status-caution)]',
                    !subExpiry && 'text-muted-foreground'
                  )}
                  title={subExpiry?.title}
                >
                  {subExpiry ? subExpiry.detailText : '—'}
                </span>
                {subExpiry ? (
                  <span className='rounded bg-muted px-1 py-0.5 text-[10px] text-muted-foreground'>
                    {subExpiry.source === 'manual' ? '手工' : '凭证'}
                  </span>
                ) : null}
                {admin && actions.openSubscriptionExpiry ? (
                  <Button
                    type='button'
                    size='sm'
                    variant='ghost'
                    className='h-6 px-1.5 text-[11px] text-primary'
                    onClick={() => actions.openSubscriptionExpiry?.(vm)}
                  >
                    {subExpiry ? '修改' : '设置'}
                  </Button>
                ) : null}
              </span>
            </Field>
            <Field label='令牌' compact>
              <span className='text-xs'>
                Access {vm.has_token ? '已写入' : '-'} · Refresh{' '}
                {vm.has_refresh ? '已绑定' : '-'}
              </span>
            </Field>
            {codex ? (
              <Field label='模型降级' compact>
                <span className='flex flex-wrap items-center gap-1.5 text-xs'>
                  <OpenAiDegradationBadge vm={vm} compact />
                  {vm.openai_degradation?.last_probe_detail ? (
                    <span className='font-mono text-[11px] text-muted-foreground'>
                      {vm.openai_degradation.last_probe_detail}
                    </span>
                  ) : null}
                </span>
              </Field>
            ) : null}
          </div>
          <CredentialLifecycleStrip
            lifecycle={vm.credential_lifecycle}
            className='mt-2'
          />
        </Section>
        <Section title='实例'>
          <div className='divide-y'>
            {slotCodeOf(vm) ? (
              <Field label='编号' compact>
                <span className='font-mono text-xs'>{slotCodeOf(vm)}</span>
              </Field>
            ) : null}
            <Field label='名称' compact>
              <span className='text-xs'>
                {slotCustomName(vm) ||
                  (slotRawEmail(vm) && isAutoSlotName(vm.name)
                    ? '—'
                    : slotNameLabel(vm))}
              </span>
            </Field>
            <Field label='ID' compact>
              <span className='font-mono text-xs'>{vm.id}</span>
            </Field>
            <Field label='代理' compact>
              <ProxyChip vm={vm} compact />
            </Field>
            {admin ? (
              <Field label='租户属主' compact>
                <span className='text-xs'>
                  {resolveOwnerUsername(vm.owner_user_id, users.data?.items)}
                  <span className='text-muted-foreground'>
                    {' '}
                    · {vmOriginLabel(vm.origin)}
                  </span>
                </span>
              </Field>
            ) : null}
          </div>
        </Section>
      </div>

      <div className='flex flex-wrap gap-1.5 border-t pt-3'>
        {perms.test ? (
          <Button
            size='sm'
            variant='outline'
            onClick={() => actions.openTest(vm)}
          >
            <Play /> 连通性测试
          </Button>
        ) : null}
        <Button
          size='sm'
          variant='outline'
          onClick={() => actions.openStats(vm)}
        >
          <BarChart3 /> 查看统计
        </Button>
        {perms.credential ? (
          <>
            <Button
              size='sm'
              variant='outline'
              onClick={() => actions.openReauth(vm)}
            >
              <Link2 /> 重新授权
            </Button>
            <Button
              size='sm'
              variant='outline'
              disabled={Boolean(blocked) || actions.refreshingId === vm.id}
              title={blocked || undefined}
              onClick={() => actions.refreshToken(vm)}
            >
              <RefreshCw /> 刷新令牌
            </Button>
          </>
        ) : null}
        <Button
          size='sm'
          variant='destructive-outline'
          disabled={!restricted || actions.recoveringId === vm.id}
          loading={actions.recoveringId === vm.id}
          title={restricted ?? '当前没有冷却或熔断'}
          onClick={() => actions.recover(vm)}
        >
          <RotateCcw /> 恢复状态
        </Button>
        {admin && actions.openAssignOwner ? (
          <Button
            size='sm'
            variant='outline'
            disabled={actions.ownerBusyId === vm.id}
            onClick={() => actions.openAssignOwner?.(vm)}
          >
            <UserRoundPlus /> 分配给租户
          </Button>
        ) : null}
        {admin && actions.reclaimOwner && canReclaimVm(vm) ? (
          <Button
            size='sm'
            variant='outline'
            disabled={actions.ownerBusyId === vm.id}
            onClick={() => actions.reclaimOwner?.(vm)}
          >
            <Undo2 /> 收回
          </Button>
        ) : null}
        <Button size='sm' variant='ghost' className='ms-auto' asChild>
          <Link to='/vm/$id' params={{ id: vm.id }}>
            <ExternalLink /> 完整页面
          </Link>
        </Button>
      </div>
    </>
  )
}

/** Console = Anthropic 陶土橙实心；OAuth = 蓝；API = 白。色值见 theme.css 的 --lane-*。 */
const LANE_CLASS: Record<CredEndpoint, string> = {
  console:
    'border-[color:var(--lane-console-bg)] bg-[color:var(--lane-console-bg)] text-[color:var(--lane-console-fg)]',
  oauth:
    'border-[color:var(--tier-pro-border)] bg-[color:var(--tier-pro-badge-bg)] text-[color:var(--tier-pro-fg)]',
  api: 'border-[color:var(--lane-api-border)] bg-[color:var(--lane-api-bg)] text-[color:var(--lane-api-fg)]',
  none: 'border-border/70 text-muted-foreground',
}

/**
 * 集群卡片 / 列表 / 用量队列：Console / OAuth / API 三类。
 * 传 `vm` 按实际认证方案归类；只有 `endpoint` 时（用量行没有槽位）直接用它。
 */
function CredLaneChip({
  vm,
  endpoint,
  className,
}: {
  vm?: Vm
  endpoint?: CredEndpoint
  className?: string
}) {
  const lane = endpoint ?? credEndpointOf(vm)
  if (lane === 'none') return null
  return (
    <span
      className={cn(
        'inline-flex shrink-0 items-center rounded-[5px] border px-1.5 py-0.5 text-[10px] leading-none font-semibold tracking-[0.03em]',
        LANE_CLASS[lane],
        className
      )}
    >
      {credEndpointLabel(lane)}
    </span>
  )
}

/** 点击实例弹出的详情卡：身份、状态、用量窗口、账号信息与常用操作。 */
export function VmDetailCard({
  vm,
  accounts,
  onOpenChange,
}: {
  vm: Vm | null
  accounts?: UsageAccountRow[]
  onOpenChange: (open: boolean) => void
}) {
  const contentRef = useRef<HTMLDivElement>(null)
  return (
    <Dialog open={vm != null} onOpenChange={onOpenChange}>
      <DialogContent
        className='flex max-h-[90vh] flex-col gap-3 sm:max-w-2xl'
        // 首个可聚焦元素是调度开关，自动聚焦会弹出它的 tooltip 并有误触风险；
        // 改为聚焦弹窗本身，Esc 与焦点陷阱照常工作。
        ref={contentRef}
        onOpenAutoFocus={(e) => {
          e.preventDefault()
          contentRef.current?.focus()
        }}
      >
        <DialogHeader>
          <DialogTitle className='flex min-w-0 items-center gap-1.5 text-base'>
            {vm ? <SlotIdentity vm={vm} compact showSlotCode /> : '实例详情'}
            {vm ? <RuntimeChip vm={vm} /> : null}
            {vm ? <NodeChip nodeId={vm.node_id} /> : null}
          </DialogTitle>
          <DialogDescription className='sr-only'>实例详情</DialogDescription>
        </DialogHeader>
        <div className='-me-3 min-h-0 flex-1 overflow-y-auto pe-3'>
          <div className='space-y-2.5 pb-1'>
            {vm ? <CardBody vm={vm} accounts={accounts} /> : null}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
