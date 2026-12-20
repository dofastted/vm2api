import {
  lazy,
  Suspense,
  useRef,
  useState,
  type MouseEvent,
  type ReactNode,
} from 'react'
import type { Vm } from '@/types/panel-vm'
import { Activity, ShieldAlert, ExternalLink, RefreshCw } from 'lucide-react'
import { vmHasHealthEvidence, vmScopePills } from '@/lib/health-verdict'
import { cn } from '@/lib/utils'
import { useNow } from '@/hooks/use-now'
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogDescription,
} from '@/components/ui/dialog'
import { clearVmRestriction } from './clear-restriction'
import { restoreDialogFocus } from './dialog-focus'
import { VmDialog, type VmDialogProps } from './vm-dialog'

const HealthEvidencePanel = lazy(() =>
  import('./vm-dialog-panels').then((m) => ({ default: m.HealthEvidencePanel }))
)

type HealthScopePillsProps = {
  vm: Vm
  now?: number
  compact?: boolean
  canRecover?: boolean
  canUnban?: boolean
}

export type HealthEvidenceDialogProps = VmDialogProps & {
  canRecover?: boolean
  canUnban?: boolean
  extraActions?: ReactNode
  extraEvidence?: ReactNode
}

const PILL_CLS =
  'inline-flex min-h-6 min-w-6 shrink-0 cursor-pointer items-center justify-center gap-1 rounded-[4px] border px-1.5 py-px text-[10.5px] leading-[1.4] font-semibold transition-colors pointer-coarse:min-h-11 pointer-coarse:min-w-11'

function pillToneClass(tone: 'warn' | 'caution' | 'bad' | 'neutral'): string {
  switch (tone) {
    case 'warn':
      return 'border-amber-500/40 bg-amber-500/12 text-amber-700 hover:bg-amber-500/20 dark:text-amber-300'
    case 'caution':
      return 'border-orange-500/40 bg-orange-500/12 text-orange-700 hover:bg-orange-500/20 dark:text-orange-300'
    case 'bad':
      return 'border-red-500/40 bg-red-500/12 text-red-700 hover:bg-red-500/20 dark:text-red-300'
    case 'neutral':
      return 'border-border bg-muted/60 text-muted-foreground hover:bg-muted'
  }
}

export function HealthScopePills({
  vm,
  now: nowProp,
  compact = false,
  canRecover = false,
  canUnban = false,
}: HealthScopePillsProps) {
  const fallbackNow = useNow(30_000, nowProp === undefined)
  const now = nowProp ?? fallbackNow
  const trigger = useRef<HTMLButtonElement>(null)
  const [open, setOpen] = useState(false)
  const pills = vmScopePills(vm, now)
  const hasEvidence = vmHasHealthEvidence(vm, now)

  if (!open && !pills.length && !hasEvidence) return null

  const maxInline = compact ? 2 : pills.length
  const visible = pills.slice(0, maxInline)
  const overflowCount = pills.length - visible.length
  const strikeFinding = vm.health_verdict?.findings?.find((f) => f.strikes)
  const credKind = vm.health_verdict?.credential?.kind
  const isBadCred =
    credKind === 'banned' ||
    credKind === 'revoked' ||
    credKind === 'suspected_ban' ||
    credKind === 'needs_user_action'

  const triggerLabel = strikeFinding?.strikes
    ? `复核 ${strikeFinding.strikes.count}/${strikeFinding.strikes.threshold}`
    : isBadCred || vm.health_verdict?.quarantined || visible.length === 0
      ? '诊断'
      : null
  const openDialog = (e: MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation()
    trigger.current = e.currentTarget
    setOpen(true)
  }

  return (
    <>
      {visible.map((pill) => (
        <button
          key={pill.id}
          type='button'
          data-row-stop=''
          data-health-scope-pill={pill.id}
          onClick={openDialog}
          title={`${pill.detail} · 点击查看三轴健康证据`}
          className={cn(PILL_CLS, pillToneClass(pill.tone))}
        >
          <span>{pill.label}</span>
        </button>
      ))}
      {overflowCount > 0 ? (
        <button
          type='button'
          data-row-stop=''
          onClick={openDialog}
          title={`另有 ${overflowCount} 项作用域冷却 · 点击查看详情`}
          className={cn(PILL_CLS, pillToneClass('neutral'))}
        >
          +{overflowCount}
        </button>
      ) : null}
      {hasEvidence && (!compact || triggerLabel != null) ? (
        <button
          type='button'
          data-row-stop=''
          data-health-evidence-trigger=''
          onClick={openDialog}
          title='查看三轴健康裁决与上游证据'
          className={cn(PILL_CLS, pillToneClass(isBadCred ? 'bad' : 'neutral'))}
        >
          {isBadCred ? (
            <ShieldAlert className='size-2.5 shrink-0' aria-hidden />
          ) : (
            <Activity className='size-2.5 shrink-0' aria-hidden />
          )}
          <span>{triggerLabel || '诊断'}</span>
        </button>
      ) : null}
      {open ? (
        <HealthEvidenceDialog
          vm={vm}
          returnFocusRef={trigger}
          open={open}
          onOpenChange={setOpen}
          canRecover={canRecover}
          canUnban={canUnban}
        />
      ) : null}
    </>
  )
}

const healthActions = {
  clearVmRestriction,
  ExternalLink,
  RefreshCw,
  pillToneClass,
}
export type HealthActions = typeof healthActions
export function HealthEvidenceDialog(props: HealthEvidenceDialogProps) {
  const now = useNow(30_000, props.open)
  const panel = (
    <HealthEvidencePanel
      actions={healthActions}
      now={now}
      key={props.vm.id}
      {...props}
    />
  )
  // 列表中的 Gemini 也会触发健康证据，沿用其原有弹窗和行内操作。
  if (props.vm.gemini)
    return (
      <Dialog open={props.open} onOpenChange={props.onOpenChange}>
        <DialogContent
          className='max-h-[85vh] overflow-y-auto sm:max-w-2xl'
          onClick={(event) => event.stopPropagation()}
          onCloseAutoFocus={restoreDialogFocus(props.returnFocusRef)}
        >
          <DialogHeader>
            <DialogTitle>{props.vm.name || props.vm.id}</DialogTitle>
            <DialogDescription>
              Credential Health 三轴实时状态、作用域冷却与结构化上游诊断依据
            </DialogDescription>
          </DialogHeader>
          <Suspense fallback={<p role='status'>正在加载诊断…</p>}>
            {panel}
          </Suspense>
        </DialogContent>
      </Dialog>
    )
  return (
    <VmDialog {...props} title='健康诊断' wide>
      {panel}
    </VmDialog>
  )
}
