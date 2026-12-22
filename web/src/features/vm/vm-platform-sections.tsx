import { useMemo } from 'react'
import type { Vm } from '@/types/panel-vm'
import { isGeminiQuotaUnprobeable } from '@/lib/gemini-account-status'
import { summarizeGeminiQuotaFamilies } from '@/lib/gemini-quota-groups'
import { claudeTier } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { VendorIcon } from './vm-overview'
import { PLATFORM_LABELS, VM_PLATFORMS, type VmPlatform } from './vm-platform'
import { codexWindowEvidence } from './vm-rack-model'
import { matchesKind } from './vm-table'

const POOLS = { claude: 'anthropic', gpt: 'openai', gemini: 'google' } as const

export const platformEntryId = (platform: VmPlatform) =>
  `vm-platform-entry-${platform}`

function googleReadings(vm: Vm, now: number) {
  const env = vm.gemini
  if (
    !env ||
    env.auth_method === 'api_key' ||
    isGeminiQuotaUnprobeable(env) ||
    env.quota_status?.snapshot_state === 'stale'
  )
    return []
  return summarizeGeminiQuotaFamilies(env, now).filter(
    (family) => family.remainingPct != null
  )
}

function distribution(kind: VmPlatform, vms: Vm[], now: number) {
  if (kind === 'claude') {
    const counts = new Map([
      ['Max', 0],
      ['Pro', 0],
      ['Team', 0],
    ])
    let cards: number | null = null
    for (const vm of vms) {
      const tier = claudeTier(vm)
      const name = tier.key === 'none' ? '未知' : tier.text.split(' ')[0]
      counts.set(name, (counts.get(name) ?? 0) + 1)
      const available = vm.claude_reset_credits?.available_count
      if (available != null) cards = (cards ?? 0) + available
    }
    return {
      title: '订阅分布',
      headline: cards == null ? '重置卡未查询' : `已查到 ${cards} 张可用重置卡`,
      counts,
      colors: [
        'tier-max-solid',
        'tier-pro-solid',
        'chart-3',
        'chart-1',
        'chart-2',
        'chart-4',
        'muted-foreground',
      ],
    }
  }
  if (kind === 'gpt') {
    const counts = { 双窗口: 0, 单周: 0, 自定义: 0, 未确认: 0 }
    const modes = {
      standard: '双窗口',
      weekly_only: '单周',
      custom: '自定义',
      unconfirmed: '未确认',
    } as const
    for (const vm of vms) {
      const evidence = vm.has_token ? codexWindowEvidence(vm) : 'unconfirmed'
      counts[modes[evidence]]++
    }
    return {
      title: '额度窗口',
      headline: `${counts.单周} 个单周账号`,
      counts: new Map(
        Object.entries(counts).filter(
          ([label, count]) => label !== '未确认' || count > 0
        )
      ),
      colors: ['chart-2', 'chart-1', 'chart-3', 'muted-foreground'],
    }
  }
  const counts = { 有读数: 0, 未知: 0, 密钥: 0 }
  for (const vm of vms) {
    if (vm.gemini?.auth_method === 'api_key') counts.密钥++
    else if (googleReadings(vm, now).length) counts.有读数++
    else counts.未知++
  }
  return {
    title: '额度探测',
    headline: `${counts.未知} 个额度未知`,
    counts: new Map(Object.entries(counts)),
    colors: ['chart-1', 'chart-3', 'chart-2'],
  }
}

function VendorSummary({ kind, vms }: { kind: VmPlatform; vms: Vm[] }) {
  const now = useNow(30_000, kind === 'gemini')
  const { title, headline, counts, colors } = useMemo(
    () => distribution(kind, vms, now),
    [kind, vms, now]
  )
  const parts = Array.from(counts, ([label, count], index) => ({
    label,
    count,
    background: `var(--${colors[index]})`,
  }))
  return (
    <div>
      <div className='flex flex-wrap items-center justify-between gap-1'>
        <span className='text-muted-foreground'>{title}</span>
        <b className='font-semibold'>{headline}</b>
      </div>
      <div
        aria-hidden
        className='my-2.5 flex h-2 gap-0.5 overflow-hidden rounded bg-muted'
      >
        {parts
          .filter(({ count }) => count > 0)
          .map(({ label, count, background }) => (
            <i key={label} style={{ background, flex: count }} />
          ))}
      </div>
      <div className='flex flex-wrap gap-x-3 gap-y-1 text-muted-foreground'>
        {parts.map(({ label, count, background }) => (
          <span key={label} className='inline-flex items-center gap-1'>
            <i
              aria-hidden
              className='size-2 rounded-xs'
              style={{ background }}
            />
            {label}
            <b className='text-foreground'>{count}</b>
          </span>
        ))}
      </div>
    </div>
  )
}

/** 「全部」栏的平台分区：每家一块，写槽位数和关键指标，并打开该平台的大弹窗。 */
export function VmPlatformSections({
  vms,
  showGoogle,
  onOpen,
}: {
  vms: Vm[]
  showGoogle: boolean
  onOpen: (platform: VmPlatform) => void
}) {
  const sections = useMemo(
    () =>
      VM_PLATFORMS.filter(
        (platform) => platform !== 'gemini' || showGoogle
      ).map((platform) => ({
        platform,
        vms: vms.filter((vm) => matchesKind(vm, platform)),
      })),
    [vms, showGoogle]
  )
  return (
    <div className='grid grid-cols-[repeat(auto-fit,minmax(min(100%,18rem),1fr))] gap-3'>
      {sections.map(({ platform, vms: items }) => (
        <section
          key={platform}
          aria-labelledby={`vm-platform-${platform}`}
          data-vm-platform={platform}
          className='min-w-0 space-y-3 rounded-xl border bg-card p-3 text-xs tabular-nums shadow-xs sm:p-4'
        >
          <div className='flex items-center gap-2'>
            <VendorIcon pool={POOLS[platform]} />
            <h2
              id={`vm-platform-${platform}`}
              className='text-sm font-semibold'
            >
              {PLATFORM_LABELS[platform]}
            </h2>
            <span className='text-muted-foreground'>{items.length} 个槽位</span>
            <Button
              id={platformEntryId(platform)}
              type='button'
              size='sm'
              variant='outline'
              className='ms-auto'
              aria-haspopup='dialog'
              aria-label={`查看 ${PLATFORM_LABELS[platform]} 详细数据`}
              onClick={() => onOpen(platform)}
            >
              详细数据
            </Button>
          </div>
          <VendorSummary kind={platform} vms={items} />
        </section>
      ))}
    </div>
  )
}
