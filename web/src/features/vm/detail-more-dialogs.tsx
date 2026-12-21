import { useState, Suspense, type RefObject } from 'react'
import type {
  CredentialLifecycleAggregate,
  CredentialLifecycleSummary,
  Vm,
  VmDetailPayload,
  VmProxySnap,
} from '@/types/panel-vm'
import { LifeBuoy } from 'lucide-react'
import {
  extraUsageText,
  fableCap,
  fableCardInfo,
  weeklySplitInfo,
  type ConcurrencyInfo,
  type RpmInfo,
  type VmCostSummary,
} from '@/lib/fable-status'
import { fmtExpiresAt, pct } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import {
  restrictionCopy,
  restrictionUntilOf,
  restrictionBadgeText,
} from '@/lib/vm-status'
import { formatWindowSpend } from '@/lib/vm-usage'
import { Button } from '@/components/ui/button'
import { ClaudeResetActions } from '@/features/vm/claude-reset-actions'
import { CredentialDialog } from '@/features/vm/credential-editor'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import {
  quotaEvidence,
  EVENT_DOT_CLS,
  type VmRecentEvent,
} from '@/features/vm/detail-events'
import { VmProxyPanel } from '@/features/vm/detail-proxy-tab'
import { Field, ResetAt, Meter } from '@/features/vm/detail-section-primitives'
import { EventIcon } from '@/features/vm/detail-visuals'
import { HealthEvidenceDialog } from '@/features/vm/health-status-badges'
import { OpenaiQuotaPanel } from '@/features/vm/openai-quota-panel'
import { SubscriptionExpiryDialog } from '@/features/vm/subscription-expiry-dialog'
import {
  ClaudeQuotaObservations,
  VmQuotaActions,
} from '@/features/vm/usage-windows'
import type { useVmTestChat } from '@/features/vm/use-vm-test-chat'
import { VmNameField } from '@/features/vm/vm-name-field'
import { VmOwnerAdminCard } from '@/features/vm/vm-owner-admin-card'
import { VmPackageDialog } from '@/features/vm/vm-package-dialog'
import type { VmPerms } from '@/features/vm/vm-perms'
import { vmWindows } from '@/features/vm/vm-rack-model'
import { VmReauthDialog } from '@/features/vm/vm-reauth-dialog'
import { VmRecoveryDialog } from '@/features/vm/vm-recovery-dialog'
import { VmTestDialog, VmTestSchedule } from '@/features/vm/vm-test-dialog'
import { CodexKernelHealthFields } from './codex-kernel-health-card'
import { CircuitField } from './detail-circuit-field'
import { probeOutcome, probeSourceLabel } from './probe-status'
import { useSessionPanel } from './use-session-panel'
import { VmDialog } from './vm-dialog'
import { VmDialogPending } from './vm-dialog-actions'

export type VmDetailModalKind =
  | 'test'
  | 'quota'
  | 'history'
  | 'diagnostics'
  | 'recovery'
  | 'reauth'
  | 'expiry'
  | 'name'
  | 'owner'
  | 'package'
  | 'ops'
  | 'credential'
  | 'seed'
  | 'schedule-test'
  | 'license'
  | 'desktop'
  | 'shell'
  | 'proxy'
  | 'reset-cards'
  | 'stats'

function QuotaDetailBody({
  vm,
  detail,
  now,
}: {
  vm: Vm
  detail?: VmDetailPayload | null
  now: number
}) {
  const gpt = isCodexVm(vm)
  const acc = (detail?.account as Record<string, unknown> | undefined) || {}
  const windows = vmWindows(vm, now)
  const w5 = windows.find((w) => w.key === '5h')
  const w7 = windows.find((w) => w.key === '7d')
  const fable = !gpt ? fableCardInfo(vm, fableCap(undefined)) : null
  const split = !gpt
    ? weeklySplitInfo((acc.weekly_split ? acc : vm) as Record<string, unknown>)
    : null
  const cost5 = Number(
    vm.window_5h_cost ??
      acc.window_5h_cost ??
      detail?.billing?.window_5h?.total_cost ??
      Number.NaN
  )
  const cost7 = Number(
    vm.window_7d_cost ??
      acc.window_7d_cost ??
      detail?.billing?.window_7d?.total_cost ??
      Number.NaN
  )
  const prev5 = detail?.billing?.prev_window_5h

  if (gpt) {
    return <OpenaiQuotaPanel vm={vm} now={now} cost5={cost5} cost7={cost7} />
  }

  const sonnet = acc.utilization_7d_sonnet ?? vm.utilization_7d_sonnet
  const { probe, passiveAt } = quotaEvidence(vm, acc)
  return (
    <div className='space-y-4'>
      <div className='divide-y'>
        <Field compact label='来源'>
          {probeSourceLabel(
            probe.source || String(acc.probe_source ?? vm.probe_source ?? '')
          )}
        </Field>
        <Field compact label='最近探测'>
          {probeOutcome(probe)}
        </Field>
        <Field compact label='上次被动采样'>
          {passiveAt ? fmtExpiresAt(new Date(passiveAt).toISOString()) : '未知'}
        </Field>
        <Field compact label='超额'>
          {extraUsageText(acc.extra_usage ?? vm.extra_usage)}
        </Field>
      </div>
      <Meter label='7 天 Sonnet' value={sonnet == null ? null : pct(sonnet)} />
      <Meter
        label='本窗口 5H 已用'
        value={w5?.pct ?? null}
        gate={vm.quota_policy ? vm.quota_policy.limit_5h * 100 : undefined}
        hint={
          formatWindowSpend(cost5, vm.estimate_5h).costText ||
          w5?.note ||
          undefined
        }
      />
      <Meter
        label='7 天已用'
        value={w7?.pct ?? null}
        gate={vm.quota_policy ? vm.quota_policy.limit_7d * 100 : undefined}
        hint={
          formatWindowSpend(cost7, vm.estimate_7d).costText ||
          w7?.note ||
          undefined
        }
      />
      {prev5 ? (
        <Meter
          label='上个 5H 已用'
          value={prev5.used_ratio * 100}
          hint={`${prev5.requests} req`}
        />
      ) : null}
      {fable?.usedPct != null ? (
        <Meter
          label='Fable 已用'
          value={fable.usedPct}
          hint={fable.bits.join(' · ') || undefined}
        />
      ) : fable ? (
        <div className='flex items-center justify-between text-xs'>
          <span className='text-muted-foreground'>Fable</span>
          <span>{fable.badgeText}</span>
        </div>
      ) : null}
      {split ? (
        <div className='grid grid-cols-1 gap-3 sm:grid-cols-2'>
          <Meter
            label='常规周额度'
            value={Math.min(100, split.regularFill)}
            hint={`周限 ${(split.regularUsed * 100).toFixed(1)}%`}
          />
          <Meter
            label='Fable 周额度'
            value={Math.min(100, split.fableFill)}
            hint={`周限 ${(split.fableUsed * 100).toFixed(1)}%`}
          />
        </div>
      ) : null}
      <ClaudeQuotaObservations vm={vm} now={now} />
      <VmQuotaActions vm={vm} now={now} />
    </div>
  )
}

export type DetailMoreDialogsProps = {
  modal: VmDetailModalKind | null
  onClose: () => void
  onSwitchModal: (next: VmDetailModalKind) => void
  returnFocusRef?: RefObject<HTMLElement | null>
  vm: Vm
  detail?: VmDetailPayload | null
  proxy: VmProxySnap
  now: number
  perms: VmPerms
  canRecover: boolean
  canResetCircuit: boolean
  desktopSupported: boolean
  events: VmRecentEvent[]
  lifecycle?: CredentialLifecycleSummary | null
  aggregate?: CredentialLifecycleAggregate | null
  history?: CredentialLifecycleSummary[]
  savingName: boolean
  savingProxy: boolean
  onSaveName: (name: string) => void
  onAction: (path: string, body?: unknown) => Promise<boolean> | void
  busy: (key: string) => boolean
  boundId: string
  freeProxies: VmProxySnap[]
  poolProxies: VmProxySnap[]
  bindTarget: string
  onBindIdChange: (id: string) => void
  onProxyJob: (
    key: string,
    path: string,
    body: unknown,
    msg: string
  ) => Promise<boolean>
  onGeoJob: () => void
  testChat: ReturnType<typeof useVmTestChat>
  cost?: VmCostSummary
  conc?: ConcurrencyInfo
  rpm?: RpmInfo | null
}

export function DetailMoreDialogs(props: DetailMoreDialogsProps) {
  const {
    modal,
    onClose,
    onSwitchModal,
    returnFocusRef,
    vm,
    detail,
    proxy,
    now,
    perms,
    canRecover,
    canResetCircuit,
    desktopSupported,
    events,
    lifecycle,
    aggregate,
    history,
    savingName,
    onSaveName,
    onAction,
    busy,
    boundId,
    freeProxies,
    poolProxies,
    bindTarget,
    onBindIdChange,
    onProxyJob,
    onGeoJob,
    testChat,
  } = props

  const gpt = isCodexVm(vm)
  const until = restrictionUntilOf(vm)
  // 两个入口共享当前槽位的计划草稿和在途保存，弹窗关闭只拆掉挂载点。
  const [schedulePending, setSchedulePending] = useState(false)
  const schedule = useSessionPanel(
    perms.test ? (
      <Suspense fallback={<p role='status'>正在加载定时测试…</p>}>
        <VmTestSchedule
          key={vm.id}
          vm={vm}
          models={testChat.models}
          onPendingChange={setSchedulePending}
          active={modal === 'test' || modal === 'schedule-test'}
        />
      </Suspense>
    ) : null
  )

  return (
    <>
      <VmTestDialog
        vm={vm}
        open={modal === 'test' && perms.test}
        onOpenChange={(open) => !open && onClose()}
        chat={testChat}
        schedulePending={schedulePending}
        schedule={schedule.outlet}
        returnFocusRef={returnFocusRef}
      />
      {schedule.panel}

      <VmDialog
        vm={vm}
        open={modal === 'quota'}
        onOpenChange={(open) => !open && onClose()}
        title='官方额度明细'
        returnFocusRef={returnFocusRef}
      >
        <QuotaDetailBody vm={vm} detail={detail} now={now} />
      </VmDialog>

      <VmDialog
        vm={vm}
        open={modal === 'history'}
        onOpenChange={(open) => !open && onClose()}
        title='近期事件与凭据历史'
        wide
        returnFocusRef={returnFocusRef}
      >
        <div className='space-y-4'>
          {events.length > 0 ? (
            <ol className='space-y-3'>
              {events.map((ev) => (
                <li key={ev.id} className='flex items-start gap-3 text-sm'>
                  <span
                    className={cn(
                      'mt-0.5 grid size-7 shrink-0 place-items-center rounded-full',
                      EVENT_DOT_CLS[ev.tone]
                    )}
                  >
                    <EventIcon kind={ev.kind} />
                  </span>
                  <div className='min-w-0 flex-1'>
                    <div className='font-medium'>{ev.title}</div>
                    <p className='text-xs text-muted-foreground'>{ev.detail}</p>
                  </div>
                  <time className='shrink-0 font-mono text-xs text-muted-foreground tabular-nums'>
                    {ev.timeText}
                  </time>
                </li>
              ))}
            </ol>
          ) : (
            <p className='text-xs text-muted-foreground'>暂无近期事件记录</p>
          )}
          <CredentialLifecyclePanel
            lifecycle={lifecycle}
            aggregate={aggregate}
            history={history}
          />
        </div>
      </VmDialog>

      <HealthEvidenceDialog
        vm={vm}
        open={modal === 'diagnostics'}
        returnFocusRef={returnFocusRef}
        onOpenChange={(open) => !open && onClose()}
        canRecover={canRecover}
        extraEvidence={
          <div className='divide-y'>
            {gpt ? (
              <CodexKernelHealthFields health={detail?.kernel?.codex_health} />
            ) : null}
            <Field label='限制原因' compact>
              {restrictionBadgeText(vm) || restrictionCopy(vm)}
            </Field>
            <Field label='限制至' compact>
              {until ? <ResetAt value={until} now={now} /> : '—'}
            </Field>
            {restrictionBadgeText(vm) &&
            restrictionBadgeText(vm) !== restrictionCopy(vm) ? (
              <Field label='冷却' compact>
                {restrictionCopy(vm)}
              </Field>
            ) : null}
            {!gpt ? (
              <CircuitField vm={vm} now={now} canReset={canResetCircuit} />
            ) : null}
          </div>
        }
        canUnban={Boolean(perms.admin)}
        extraActions={
          <>
            {perms.power ? (
              <Button
                size='sm'
                variant='outline'
                onClick={() => onSwitchModal('recovery')}
              >
                <LifeBuoy className='mr-1.5 size-3.5' aria-hidden='true' />
                恢复服务
              </Button>
            ) : null}
          </>
        }
      />

      <VmRecoveryDialog
        returnFocusRef={returnFocusRef}
        vm={vm}
        open={modal === 'recovery' && perms.power}
        onOpenChange={(open) => !open && onClose()}
      />

      <VmReauthDialog
        returnFocusRef={returnFocusRef}
        vm={perms.credential ? vm : null}
        open={modal === 'reauth' && perms.credential}
        onNeedProxy={perms.admin ? () => onSwitchModal('proxy') : undefined}
        onOpenDesktop={
          desktopSupported ? () => onSwitchModal('desktop') : undefined
        }
        onOpenChange={(open) => !open && onClose()}
      />

      <SubscriptionExpiryDialog
        returnFocusRef={returnFocusRef}
        vm={vm}
        preserveDraft
        open={modal === 'expiry' && perms.admin}
        onOpenChange={(open) => !open && onClose()}
      />

      <VmDialog
        vm={vm}
        keepAlive
        open={modal === 'name' && perms.admin}
        onOpenChange={(open) => !open && !savingName && onClose()}
        title='编辑名称'
        returnFocusRef={returnFocusRef}
      >
        <VmNameField
          vm={vm}
          canEdit={perms.admin}
          saving={savingName}
          onSave={onSaveName}
        />
      </VmDialog>

      <VmDialog
        vm={vm}
        keepAlive
        open={modal === 'owner' && perms.admin}
        onOpenChange={(open) => !open && onClose()}
        title='管理归属'
        returnFocusRef={returnFocusRef}
      >
        <VmOwnerAdminCard vm={vm} />
      </VmDialog>

      {perms.admin ? (
        <VmPackageDialog
          returnFocusRef={returnFocusRef}
          vm={vm}
          vmId={vm.id}
          open={modal === 'package'}
          onOpenChange={(open) => !open && onClose()}
        />
      ) : null}

      {perms.admin && !gpt ? (
        <CredentialDialog
          returnFocusRef={returnFocusRef}
          vm={vm}
          vmId={vm.id}
          open={modal === 'credential'}
          onOpenChange={(open) => !open && onClose()}
        />
      ) : null}

      <VmDialog
        vm={vm}
        open={modal === 'schedule-test' && perms.test}
        onOpenChange={(open) => !open && onClose()}
        title='定时测试'
        returnFocusRef={returnFocusRef}
      >
        <VmDialogPending pending={schedulePending} />
        {schedule.outlet}
      </VmDialog>

      <VmDialog
        vm={vm}
        keepAlive
        open={modal === 'proxy' && perms.admin}
        onOpenChange={(open) => !open && onClose()}
        title='编辑网络出口'
        wide
        returnFocusRef={returnFocusRef}
      >
        <VmDialogPending pending={props.savingProxy} />
        <VmProxyPanel
          vm={vm}
          proxy={proxy}
          boundId={boundId}
          free={freeProxies}
          pool={poolProxies}
          bindId={bindTarget}
          canManage={perms.admin}
          busy={busy}
          onBindIdChange={onBindIdChange}
          onUnbind={() =>
            onProxyJob(
              'proxy:unbind',
              `/api/panel/proxies/${boundId}/unbind`,
              { vm_id: vm.id },
              '已解绑'
            )
          }
          onAllocate={() => onAction('/allocate-proxy')}
          onBind={() =>
            void onProxyJob(
              'proxy:bind',
              `/api/panel/proxies/${bindTarget}/bind`,
              { vm_id: vm.id },
              '已绑定'
            )
          }
          onProbe={() =>
            void onProxyJob(
              'proxy:probe',
              `/api/panel/proxies/${boundId}/probe`,
              {},
              '探测完成'
            )
          }
          onGeo={onGeoJob}
        />
      </VmDialog>

      <VmDialog
        vm={vm}
        open={
          modal === 'reset-cards' &&
          perms.credential &&
          (gpt || !!vm.can_claude_reset || !!vm.claude_reset_credits?.eligible)
        }
        onOpenChange={(open) => !open && onClose()}
        title={gpt ? '使用重置券' : '使用重置卡'}
        returnFocusRef={returnFocusRef}
      >
        {gpt ? (
          <QuotaDetailBody vm={vm} detail={detail} now={now} />
        ) : (
          <ClaudeResetActions
            vm={vm}
            now={now}
            usage={{
              fiveHour:
                vm.utilization_5h != null ? vm.utilization_5h * 100 : null,
              sevenDay:
                vm.utilization_7d != null ? vm.utilization_7d * 100 : null,
              fable: fableCap(undefined)
                ? fableCardInfo(vm, fableCap(undefined)).usedPct
                : null,
              sevenDayGate: vm.quota_policy
                ? vm.quota_policy.limit_7d * 100
                : null,
            }}
          />
        )}
      </VmDialog>
    </>
  )
}
