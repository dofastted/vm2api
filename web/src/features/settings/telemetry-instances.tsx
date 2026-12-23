import { useState } from 'react'
import {
  useQueries,
  useQuery,
  useQueryClient,
  type QueryClient,
} from '@tanstack/react-query'
import type { Vm, VmSeedSettings } from '@/types/panel-vm'
import { ChevronRight, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import { cn } from '@/lib/utils'
import { isCodexVm, slotNameLabel } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import {
  LIVE_ORDER,
  slotState,
  type LiveKey,
  type SlotState,
} from '@/features/settings/telemetry-slot-state'
import {
  relativeAgo,
  summarizeUploads,
  type UploadEntry,
} from '@/features/settings/telemetry-upload-log'
import {
  vmQueryOptions,
  vmSeedUploadLogQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import { seedSaveState } from '@/features/vm/seed-settings'
import { telemetrySeedFlags } from '@/features/vm/telemetry-policy'

const LIVE: Record<LiveKey, { legend: string; swatch: string; text: string }> =
  {
    live: {
      legend: '上传中',
      swatch: 'bg-primary',
      text: 'text-primary',
    },
    idle: {
      legend: '已开，暂无事件',
      swatch: 'bg-[var(--status-caution-solid)]',
      text: 'text-[var(--status-caution)]',
    },
    policy: {
      legend: '已开，还没上传过',
      swatch: 'bg-[var(--status-caution-solid)]',
      text: 'text-[var(--status-caution)]',
    },
    blocked: {
      legend: '等待或失败',
      swatch: 'bg-[var(--status-warn-solid)]',
      text: 'text-[var(--status-warn)]',
    },
    parked: {
      legend: '实例已停',
      swatch: 'bg-[var(--ok-2)]',
      text: 'text-muted-foreground',
    },
    unknown: {
      legend: '状态待确认',
      swatch: 'bg-[var(--status-none)]',
      text: 'text-muted-foreground',
    },
    off: {
      legend: '关',
      swatch: 'bg-[var(--track)]',
      text: 'text-muted-foreground',
    },
  }

/** Desired policy is saved separately from publication and native acknowledgment. */
async function writeTelemetry(id: string, enabled: boolean) {
  return api<VmSeedSettings>(
    `/api/panel/vms/${encodeURIComponent(id)}/seed-settings`,
    { method: 'PUT', body: JSON.stringify(telemetrySeedFlags(enabled)) }
  )
}

async function refreshAfterWrite(qc: QueryClient, ids: string[]) {
  await Promise.all([
    qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
    ...ids.map((id) => qc.invalidateQueries({ queryKey: ['panel', 'vm', id] })),
  ])
}

/** 每个实例的遥测开关，点了就直接执行，不经过保存。 */
export function TelemetryInstances() {
  const qc = useQueryClient()
  const dash = useQuery(dashboardQueryOptions())
  const routing = useQuery(routingQueryOptions())
  const interval = (
    routing.data?.telemetry as { upload_interval_seconds?: number } | undefined
  )?.upload_interval_seconds
  const vms: Vm[] = dash.data?.vms || []
  const claude = vms.filter((vm) => !isCodexVm(vm))
  const codexCount = vms.length - claude.length
  // A saved opt-out is not proof that the VM stopped its sender.
  const probed = claude
  const details = useQueries({
    queries: probed.map((vm) => ({
      ...vmQueryOptions(vm.id),
      refetchInterval: 20_000,
      refetchIntervalInBackground: false,
      refetchOnWindowFocus: false,
    })),
  })
  const detailById = new Map(probed.map((vm, i) => [vm.id, details[i]]))
  const slots = claude.map((vm) =>
    slotState(vm, detailById.get(vm.id), { uploadIntervalSeconds: interval })
  )
  const targetsFor = (enabled: boolean) =>
    slots
      .filter(
        (slot) =>
          slot.on !== enabled || (!slot.confirmed && slot.live !== 'parked')
      )
      .map((slot) => slot.vm)

  const [busy, setBusy] = useState<Set<string>>(() => new Set())
  const [bulk, setBulk] = useState<{
    enabled: boolean
    done: number
    total: number
    current: string
  } | null>(null)
  const [confirm, setConfirm] = useState<boolean | null>(null)
  const [open, setOpen] = useState<string | null>(null)

  const setOne = async (vm: Vm, enabled: boolean) => {
    setBusy((cur) => new Set(cur).add(vm.id))
    try {
      const result = await writeTelemetry(vm.id, enabled)
      const state = seedSaveState(result)
      if (state === 'applied')
        toast.success(`${vm.id} 遥测已${enabled ? '开启' : '关闭'}`)
      else if (state === 'published')
        toast.info(`${vm.id} 已下发，等待实例确认`)
      else if (state === 'unsupported')
        toast.warning(`${vm.id} 的运行环境不支持遥测`)
      else toast.warning(`${vm.id} 已保存，还没确认生效`)
    } catch (error) {
      const state = seedSaveState(isApiError(error) ? error.data : null)
      const message = error instanceof Error ? error.message : String(error)
      if (state !== 'unknown')
        toast.warning(`${vm.id} 已保存，但没有生效：${message}`)
      else toast.error(`${vm.id} 没有保存：${message}`)
    } finally {
      await refreshAfterWrite(qc, [vm.id])
      setBusy((cur) => {
        const next = new Set(cur)
        next.delete(vm.id)
        return next
      })
    }
  }

  const runBulk = async (enabled: boolean) => {
    const targets = targetsFor(enabled)
    setConfirm(null)
    if (!targets.length) return
    const failed: string[] = []
    const pending: string[] = []
    for (const [index, vm] of targets.entries()) {
      setBulk({ enabled, done: index, total: targets.length, current: vm.id })
      try {
        if (seedSaveState(await writeTelemetry(vm.id, enabled)) !== 'applied')
          pending.push(vm.id)
      } catch (error) {
        if (seedSaveState(isApiError(error) ? error.data : null) !== 'unknown')
          pending.push(vm.id)
        else failed.push(vm.id)
      }
    }
    setBulk(null)
    await refreshAfterWrite(
      qc,
      targets.map((vm) => vm.id)
    )
    const confirmed = targets.length - failed.length - pending.length
    const verb = enabled ? '开启' : '关闭'
    if (failed.length) {
      toast.error(
        `已${verb} ${confirmed} 个，待确认 ${pending.length} 个，失败 ${failed.length} 个：${failed.join('、')}`
      )
    } else if (pending.length) {
      toast.warning(
        `已${verb} ${confirmed} 个；已保存但还没确认：${pending.join('、')}`
      )
    } else {
      toast.success(`已${verb} ${confirmed} 个实例的遥测`)
    }
  }

  const counts = LIVE_ORDER.map(
    (key) => [key, slots.filter((s) => s.live === key).length] as const
  )
  const onCount = slots.filter((s) => s.on).length
  const toEnable = targetsFor(true).length
  const toDisable = targetsFor(false).length
  const pendingTargets = confirm === null ? [] : targetsFor(confirm)
  const pendingRunning = pendingTargets.filter(
    (vm) => vm.status === 'running'
  ).length
  const fetching = dash.isFetching || details.some((d) => d.isFetching)
  return (
    <div className='space-y-3'>
      <div className='flex flex-wrap items-center justify-between gap-3'>
        <p className='set-hint'>
          点了就直接执行，不用保存。
          {codexCount ? `${codexCount} 个 OpenAI 实例不在这里。` : ''}
        </p>
        <div className='flex items-center gap-2'>
          <Button
            size='sm'
            disabled={!!bulk || toEnable === 0}
            onClick={() => setConfirm(true)}
          >
            全部开启
            {toEnable ? (
              <span className='font-mono text-xs tabular-nums opacity-80'>
                {toEnable}
              </span>
            ) : null}
          </Button>
          <Button
            size='sm'
            variant='outline'
            disabled={!!bulk || toDisable === 0}
            onClick={() => setConfirm(false)}
          >
            全部关闭
            {toDisable ? (
              <span className='font-mono text-xs tabular-nums opacity-80'>
                {toDisable}
              </span>
            ) : null}
          </Button>
          <Button
            size='sm'
            variant='outline'
            aria-label='重新检测遥测状态'
            disabled={fetching}
            onClick={() => {
              void dash.refetch()
              for (const d of details) void d.refetch()
            }}
          >
            <RefreshCw
              className={cn('size-4', fetching && 'motion-safe:animate-spin')}
            />
            检测
          </Button>
        </div>
      </div>
      <FleetBar counts={counts} total={slots.length} />
      <div className='flex flex-wrap items-center gap-x-5 gap-y-1.5 text-xs'>
        {counts.map(([key, n]) =>
          n ? (
            <span key={key} className='inline-flex items-center gap-1.5'>
              <span
                aria-hidden
                className={cn('size-2 rounded-[2px]', LIVE[key].swatch)}
              />
              <span className='text-muted-foreground'>{LIVE[key].legend}</span>
              <span className='font-mono text-foreground tabular-nums'>
                {n}
              </span>
            </span>
          ) : null
        )}
        <span className='ms-auto font-mono text-muted-foreground tabular-nums'>
          {onCount} / {slots.length} 已开启
        </span>
      </div>
      {bulk ? (
        <div
          role='status'
          className='flex items-center gap-3 rounded-md bg-muted/60 px-3 py-2 text-xs'
        >
          <span className='text-muted-foreground'>
            正在{bulk.enabled ? '开启' : '关闭'}
          </span>
          <span className='font-mono text-foreground'>{bulk.current}</span>
          <span className='relative h-1 flex-1 overflow-hidden rounded-full bg-[var(--track)]'>
            <span
              className='absolute inset-y-0 left-0 rounded-full bg-primary motion-safe:transition-[width] motion-safe:duration-300'
              style={{ width: `${(bulk.done / bulk.total) * 100}%` }}
            />
          </span>
          <span className='font-mono text-muted-foreground tabular-nums'>
            {bulk.done}/{bulk.total}
          </span>
        </div>
      ) : null}
      <div className='border-t border-[var(--hairline)]'>
        {dash.isLoading ? (
          <p className='py-5 text-sm text-muted-foreground'>读取实例…</p>
        ) : slots.length === 0 ? (
          <p className='py-5 text-sm text-muted-foreground'>
            还没有 Anthropic 实例。
          </p>
        ) : (
          <ul className='divide-y divide-[var(--hairline)]'>
            {slots.map((slot) => (
              <SlotRow
                key={slot.vm.id}
                slot={slot}
                busy={busy.has(slot.vm.id) || bulk?.current === slot.vm.id}
                locked={!!bulk}
                open={open === slot.vm.id}
                onToggleOpen={() =>
                  setOpen((cur) => (cur === slot.vm.id ? null : slot.vm.id))
                }
                onSet={(enabled) => void setOne(slot.vm, enabled)}
              />
            ))}
          </ul>
        )}
      </div>

      <ConfirmDialog
        open={confirm !== null}
        onOpenChange={(next) => !next && setConfirm(null)}
        title={
          confirm
            ? '开启全部 Anthropic 实例的遥测？'
            : '关闭全部 Anthropic 实例的遥测？'
        }
        desc={
          <p>
            依次修改 {pendingTargets.length} 个实例
            {pendingRunning
              ? `，其中 ${pendingRunning} 个正在运行，需要时会等请求结束后重启内核`
              : ''}
            。
          </p>
        }
        cancelBtnText='取消'
        confirmText={confirm ? '全部开启' : '全部关闭'}
        isLoading={bulk !== null}
        destructive={confirm === false}
        handleConfirm={() => confirm !== null && void runBulk(confirm)}
      />
    </div>
  )
}

function FleetBar({
  counts,
  total,
}: {
  counts: (readonly [LiveKey, number])[]
  total: number
}) {
  return (
    <div
      role='img'
      aria-label={counts
        .filter(([, n]) => n)
        .map(([key, n]) => `${LIVE[key].legend} ${n}`)
        .join('，')}
      className='flex h-2.5 gap-0.5 overflow-hidden rounded-full bg-[var(--track)]'
    >
      {total
        ? counts.map(([key, n]) =>
            n ? (
              <span
                key={key}
                className={cn(
                  'h-full first:rounded-s-full last:rounded-e-full motion-safe:transition-[flex-grow] motion-safe:duration-500 motion-safe:[transition-timing-function:var(--ease-out-expo)]',
                  LIVE[key].swatch
                )}
                style={{ flexGrow: n, flexBasis: 0 }}
              />
            ) : null
          )
        : null}
    </div>
  )
}

function Lamp({ live, probing }: { live: LiveKey; probing: boolean }) {
  return (
    <span
      aria-hidden
      className={cn(
        'relative inline-flex size-2 shrink-0 rounded-full',
        LIVE[live].swatch,
        live === 'off' && 'bg-muted-foreground/40',
        probing && 'motion-safe:animate-pulse'
      )}
    >
      {live === 'live' ? (
        <span className='absolute inset-0 rounded-full bg-primary/70 motion-safe:animate-ping' />
      ) : null}
    </span>
  )
}

function SlotRow({
  slot,
  busy,
  locked,
  open,
  onToggleOpen,
  onSet,
}: {
  slot: SlotState
  busy: boolean
  locked: boolean
  open: boolean
  onToggleOpen: () => void
  onSet: (enabled: boolean) => void
}) {
  const { vm, on, live, label, probing, confirmed } = slot
  const name = slotNameLabel(vm)
  const panelId = `telemetry-log-${vm.id}`
  return (
    <li>
      <div className='grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-1 py-3 sm:grid-cols-[auto_minmax(0,1fr)_10rem_auto]'>
        <button
          type='button'
          aria-expanded={open}
          aria-controls={panelId}
          aria-label={`${open ? '收起' : '展开'} ${vm.id} 上传记录`}
          onClick={onToggleOpen}
          className='relative -m-1 inline-flex size-6 items-center justify-center rounded-md p-1 text-muted-foreground transition-colors hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
        >
          <ChevronRight
            className={cn(
              'size-4 motion-safe:transition-transform motion-safe:duration-200',
              open && 'rotate-90'
            )}
          />
        </button>
        <div className='min-w-0'>
          <div className='flex min-w-0 items-baseline gap-2'>
            <span className='truncate text-sm font-medium'>{name}</span>
            <span className='shrink-0 font-mono text-xs text-muted-foreground'>
              {vm.id}
            </span>
          </div>
          <div className='mt-0.5 flex items-center gap-1.5 text-xs text-muted-foreground sm:hidden'>
            <Lamp live={live} probing={probing} />
            <span className={LIVE[live].text}>{label}</span>
          </div>
          {vm.node_name || vm.node_id ? (
            <div className='mt-0.5 truncate text-xs text-(--text-tertiary)'>
              节点 {vm.node_name || vm.node_id}
            </div>
          ) : null}
        </div>
        <div
          className='hidden items-center gap-2 text-xs sm:flex'
          title={
            live === 'blocked'
              ? '在等凭证或出口信息，或最近一次上传失败。'
              : live === 'idle'
                ? '没有事件，或在等下一次上传。'
                : undefined
          }
        >
          <Lamp live={live} probing={probing} />
          <span className={LIVE[live].text}>{label}</span>
        </div>
        <div
          role='group'
          aria-label={`${vm.id} 遥测开关`}
          className={cn(
            'inline-flex rounded-md border border-[var(--hairline)] bg-muted/40 p-0.5',
            busy && 'opacity-70'
          )}
        >
          {([true, false] as const).map((value) => {
            const active = on === value
            return (
              <button
                key={String(value)}
                type='button'
                aria-pressed={active}
                aria-label={`${value ? '开启' : '关闭'} ${vm.id} 遥测`}
                disabled={busy || locked || (active && confirmed)}
                title={
                  active && !confirmed ? '重新下发并等待实例确认' : undefined
                }
                onClick={() => onSet(value)}
                className={cn(
                  'relative min-h-6 min-w-9 rounded-[5px] px-2.5 py-1 text-xs font-medium transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-default pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2',
                  active
                    ? value
                      ? 'bg-accent text-accent-foreground'
                      : 'bg-secondary text-foreground'
                    : 'text-muted-foreground enabled:hover:text-foreground'
                )}
              >
                {busy && !active ? '…' : value ? '开' : '关'}
              </button>
            )
          })}
        </div>
      </div>
      {open ? <UploadPanel id={vm.id} panelId={panelId} on={on} /> : null}
    </li>
  )
}

function UploadPanel({
  id,
  panelId,
  on,
}: {
  id: string
  panelId: string
  on: boolean
}) {
  const log = useQuery({
    ...vmSeedUploadLogQueryOptions(id),
    refetchInterval: 10_000,
    refetchIntervalInBackground: false,
    refetchOnWindowFocus: false,
  })
  const summary = summarizeUploads(log.data || [])
  const now = Date.now()
  return (
    <div
      id={panelId}
      className='space-y-3 border-t border-[var(--hairline)] py-4 sm:ps-9'
    >
      {log.isLoading ? (
        <p className='text-xs text-muted-foreground'>读取上传记录…</p>
      ) : log.error ? (
        <p className='text-xs text-destructive'>
          读不到上传记录：{(log.error as Error).message}
        </p>
      ) : summary.entries.length === 0 ? (
        <p className='text-xs text-muted-foreground'>
          {on ? '还没有上传记录。' : '遥测关着，没有新的上传记录。'}
        </p>
      ) : (
        <>
          <dl className='flex flex-wrap gap-x-6 gap-y-1 text-xs'>
            <Stat label='最近尝试'>
              {summary.last ? relativeAgo(summary.last, now) : '—'}
            </Stat>
            <Stat label='批次'>{summary.batch}</Stat>
            <Stat label='事件尝试'>{summary.events}</Stat>
            <Stat label='失败' tone={summary.failed ? 'bad' : undefined}>
              {summary.failed}
            </Stat>
            <span className='text-(--text-tertiary)'>
              最近 {summary.entries.length} 条
            </span>
          </dl>
          <Timeline
            entries={summary.entries}
            first={summary.first}
            last={summary.last}
          />
          <details className='group'>
            <summary className='inline-flex cursor-pointer items-center gap-1 rounded text-xs text-muted-foreground select-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'>
              <ChevronRight className='size-3.5 group-open:rotate-90 motion-safe:transition-transform' />
              计数 / 状态记录
            </summary>
            <pre className='mt-2 max-h-64 overflow-auto rounded-md bg-background/60 px-3 py-2 font-mono text-[11px] leading-5 text-foreground'>
              {[...summary.entries]
                .reverse()
                .map((entry) => entry.raw)
                .join('\n')}
            </pre>
          </details>
        </>
      )}
    </div>
  )
}

function Stat({
  label,
  tone,
  children,
}: {
  label: string
  tone?: 'bad'
  children: React.ReactNode
}) {
  return (
    <div className='flex items-baseline gap-1.5'>
      <dt className='text-muted-foreground'>{label}</dt>
      <dd
        className={cn(
          'font-mono tabular-nums',
          tone === 'bad' ? 'text-[var(--status-bad)]' : 'text-foreground'
        )}
      >
        {children}
      </dd>
    </div>
  )
}

function clock(at: number) {
  return new Date(at).toLocaleTimeString('zh-CN', { hour12: false })
}

function Timeline({
  entries,
  first,
  last,
}: {
  entries: UploadEntry[]
  first: number | null
  last: number | null
}) {
  if (first === null || last === null) return null
  const span = last - first
  return (
    <div
      role='region'
      aria-label={`最近 ${entries.length} 次上传时间线，从 ${clock(first)} 到 ${clock(last)}`}
    >
      <div className='relative h-7 rounded-md bg-background/50' aria-hidden>
        <span className='absolute inset-x-2 top-1/2 h-px bg-[var(--hairline)]' />
        {entries.map((entry, i) => {
          const x = span > 0 ? (entry.at - first) / span : 0.5
          return (
            <span
              key={`${entry.at}:${i}`}
              title={`${clock(entry.at)} · ${entry.events} 个事件 · ${entry.ok ? '成功' : entry.error || '失败'}`}
              className={cn(
                'pointer-events-auto absolute top-1/2 w-[3px] -translate-x-1/2 -translate-y-1/2 rounded-full',
                !entry.ok ? 'h-5 bg-[var(--status-bad)]' : 'h-3 bg-primary'
              )}
              style={{ left: `calc(0.5rem + ${x} * (100% - 1rem))` }}
            />
          )
        })}
      </div>
      <ul className='sr-only'>
        {entries.map((entry, i) => (
          <li key={`sr-${entry.at}:${i}`}>
            {`${clock(entry.at)}：${entry.events} 个事件，${entry.ok ? '成功' : entry.error || '失败'}`}
          </li>
        ))}
      </ul>
      <div className='mt-1 flex items-center justify-between font-mono text-[11px] text-(--text-tertiary) tabular-nums'>
        <span>{clock(first)}</span>
        <span className='flex items-center gap-3 font-sans'>
          <Key swatch='bg-primary' label='批次' />
          <Key swatch='bg-[var(--status-bad)]' label='失败' />
        </span>
        <span>{clock(last)}</span>
      </div>
    </div>
  )
}

function Key({ swatch, label }: { swatch: string; label: string }) {
  return (
    <span className='inline-flex items-center gap-1'>
      <span aria-hidden className={cn('h-2.5 w-[3px] rounded-full', swatch)} />
      {label}
    </span>
  )
}
