import type { Vm } from '@/types/panel-vm'
import ClaudeColor from '@lobehub/icons/es/Claude/components/Color'
import GeminiColor from '@lobehub/icons/es/Gemini/components/Color'
import OpenAI from '@lobehub/icons/es/OpenAI/components/Mono'
import { credentialRegistrationOf } from '@/lib/cred-type'
import { slotGeminiPlanLabel } from '@/lib/gemini-plan'
import { tierVisual } from '@/lib/tier-visual'
import { cn } from '@/lib/utils'
import {
  isAutoSlotName,
  isCodexVm,
  slotCodeOf,
  slotCustomName,
  slotRawEmail,
  slotUnboundLabel,
} from '@/lib/vm-kind'
import { claudeTier, slotNodeLabel } from '@/lib/vm-status'
import { usePanelCapabilities } from '@/features/auth/capabilities'
import { NodePoolBadges } from '@/features/pools/node-pool-badges'
import { ActiveVmBadge } from '@/features/vm/active-vm-badge'
import { GeminiCreditsBadge } from '@/features/vm/gemini-account-quota-lazy'
import { SubscriptionExpiryBadge } from '@/features/vm/subscription-expiry-badge'
import { VmRentedMark } from '@/features/vm/vm-owner-line'
import type { VmPageTheme } from '@/features/vm/vm-page-theme'

export function PlatformMark({ vm }: { vm: Vm }) {
  const gpt = isCodexVm(vm)
  const Icon = vm.gemini ? GeminiColor : gpt ? OpenAI : ClaudeColor
  const label = vm.gemini ? 'Gemini' : gpt ? 'openai' : 'anthropic'
  return (
    <span
      className='inline-flex size-4 shrink-0 items-center justify-center'
      role='img'
      aria-label={label}
      title={label}
    >
      <Icon className='size-4' aria-hidden />
    </span>
  )
}

export function SlotCodeBadge({
  code,
  className,
}: {
  code: string
  className?: string
}) {
  if (!code) return null
  return (
    <span
      data-slot-code={code}
      className={cn(
        'shrink-0 rounded-[4px] border border-border/70 bg-muted/60 px-1 py-px font-mono text-[10.5px] leading-[1.4] font-medium text-muted-foreground tabular-nums',
        className
      )}
    >
      {code}
    </span>
  )
}

export function VmAccountIdentity({
  vm,
  showSlotCode = true,
  now,
  theme = 'default',
}: {
  vm: Vm
  showSlotCode?: boolean
  now?: number
  theme?: VmPageTheme
}) {
  const email = slotRawEmail(vm)
  const code = slotCodeOf(vm)
  const customName = slotCustomName(vm)
  const registration = credentialRegistrationOf(vm)
  const crag =
    (vm.resolved_dataplane ?? vm.dataplane) === 'crag' ||
    vm.gemini?.auth_method === 'oauth'
  const { revealNode } = usePanelCapabilities()
  const node = slotNodeLabel(vm, revealNode)
  const nonAutoId = !code && vm.id && !isAutoSlotName(vm.id) ? vm.id : ''
  const primary = email || customName || nonAutoId || slotUnboundLabel(vm)
  const isUnbound = !email && !customName && !nonAutoId
  const primaryTitle = Array.from(
    new Set([code, email, customName, vm.id].filter(Boolean))
  ).join(' · ')
  return (
    <div className='min-w-0 space-y-0.5'>
      <div className='flex min-w-0 items-center gap-1.5'>
        <PlatformMark vm={vm} />
        {showSlotCode && code ? <SlotCodeBadge code={code} /> : null}
        <div
          className={cn(
            'min-w-0 flex-1 truncate text-xs',
            isUnbound ? 'font-medium text-muted-foreground' : 'font-semibold'
          )}
          title={primaryTitle || undefined}
        >
          {primary}
        </div>
        <ActiveVmBadge vm={vm} />
      </div>
      {email && customName ? (
        <div
          className='truncate ps-5 text-[11px] text-muted-foreground'
          title={`${customName} · ${vm.id}`}
        >
          {customName}
        </div>
      ) : null}
      <div className='flex min-w-0 flex-wrap items-center gap-x-1.5 text-[11px] text-muted-foreground'>
        <span
          className={cn('rounded px-1 font-semibold', tierVisual(vm).badge)}
        >
          {vm.gemini
            ? slotGeminiPlanLabel(vm) || 'Gemini'
            : claudeTier(vm).label}
        </span>
        <span aria-hidden='true'>|</span>
        <span>
          {vm.gemini ||
          vm.runtime_type === 'host' ||
          (vm.runtime as { type?: unknown } | undefined)?.type === 'host'
            ? '宿主机'
            : vm.runtime_type === 'kvm'
              ? 'kvm'
              : 'vm'}
        </span>
        <span aria-hidden='true'>|</span>
        <span>{registration === 'none' ? '无凭证' : registration}</span>
        {vm.gemini ? (
          <GeminiCreditsBadge vm={vm} compact theme={theme} />
        ) : null}
        <SubscriptionExpiryBadge vm={vm} now={now} compact />
        <VmRentedMark vm={vm} />
      </div>
      <div className='flex min-w-0 items-center gap-1.5 text-[11px] text-muted-foreground'>
        <span
          className={cn(
            'shrink-0 rounded px-1.5 py-0.5 text-[10px] leading-none font-semibold',
            crag
              ? 'bg-orange-200 text-orange-900 dark:bg-orange-400/20 dark:text-orange-300'
              : 'bg-zinc-200 text-zinc-700 dark:bg-zinc-300/20 dark:text-zinc-300'
          )}
          title='当前内核'
        >
          {vm.gemini ? 'CRAGGemini' : crag ? 'crag' : '默认'}
        </span>
        <span className='truncate' title={node}>
          {node}
        </span>
        <NodePoolBadges pools={vm.pools} maxVisible={2} compact />
      </div>
    </div>
  )
}
