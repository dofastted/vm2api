import { Link } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import { Container, RefreshCw, Trash2 } from 'lucide-react'
import { fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isHostRuntimeVm, slotDisplayTitle } from '@/lib/vm-kind'
import { proxyHostLabel } from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { StatusMark } from '@/components/status-mark'
import type { DetailRow } from '@/features/cluster/connection-rows'
import { MachineChip } from '@/features/cluster/machine-table'
import {
  capacityTitle,
  gib,
  gibFloor,
  memoryBytes,
  removeNodeHint,
  slotStatusTone,
  type ClusterMachine,
} from '@/features/cluster/model'
import type { SshPanelTab } from '@/features/cluster/ssh-panel'
import { CardMore } from '@/features/mobile/card-more'
import { ActiveVmBadge } from '@/features/vm/active-vm-badge'
import { TierBadge } from '@/features/vm/tier-badge'

const CLUSTER_ICON_NODES = {
  plus: (
    <>
      <path d='M5 12h14' />
      <path d='M12 5v14' />
    </>
  ),
  swap: (
    <>
      <path d='m16 3 4 4-4 4' />
      <path d='M20 7H4' />
      <path d='m8 21-4-4 4-4' />
      <path d='M4 17h16' />
    </>
  ),
  settings: (
    <>
      <path d='M14 17H5' />
      <path d='M19 7h-9' />
      <circle cx='17' cy='17' r='3' />
      <circle cx='7' cy='7' r='3' />
    </>
  ),
  terminal: (
    <>
      <path d='M12 19h8' />
      <path d='m4 17 6-6-6-6' />
    </>
  ),
}

export function ClusterPlusIcon({ className }: { className?: string }) {
  return <ClusterIcon name='plus' className={className} />
}

function ClusterIcon({
  name,
  className,
}: {
  name: keyof typeof CLUSTER_ICON_NODES
  className?: string
}) {
  return (
    <svg
      xmlns='http://www.w3.org/2000/svg'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      aria-hidden='true'
      className={cn('size-3.5', className)}
    >
      {CLUSTER_ICON_NODES[name]}
    </svg>
  )
}

function DisabledTooltip({
  tip,
  children,
}: {
  tip: string
  children: React.ReactNode
}) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span
          tabIndex={0}
          className='inline-flex rounded-md focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
        >
          {children}
        </span>
      </TooltipTrigger>
      <TooltipContent>{tip}</TooltipContent>
    </Tooltip>
  )
}

const DOT: Record<NonNullable<DetailRow['tone']>, string> = {
  ok: 'var(--status-ok)',
  caution: 'var(--status-caution)',
  bad: 'var(--status-bad)',
}

// MachineTabs replaced by shadcn Tabs in MachineDetail below.

function CapacityBar({ m }: { m: ClusterMachine }) {
  const c = m.capacity
  if (!c) return null
  const pct = (x: number) => `${Math.min(100, (x / c.total) * 100)}%`
  const fit = c.fit
  return (
    <div className='px-4 pb-3' title={capacityTitle(m)}>
      <div className='flex h-2 overflow-hidden rounded-full bg-muted'>
        <span
          className='h-full'
          style={{ width: pct(c.quota), background: 'var(--tier-pro-solid)' }}
        />
        {c.reserve != null ? (
          <span
            className='h-full opacity-55'
            style={{ width: pct(c.reserve), background: 'var(--status-none)' }}
          />
        ) : null}
      </div>
      <div className='mt-1.5 flex flex-wrap gap-x-4 gap-y-1 text-[11.5px] text-muted-foreground'>
        <span className='inline-flex items-center gap-1.5'>
          <i className='inline-block size-2 rounded-[2px] bg-[color:var(--tier-pro-solid)]' />
          槽用满 <b className='field-metric text-foreground'>{gib(c.quota)}G</b>
        </span>
        <span className='inline-flex items-center gap-1.5'>
          <i className='inline-block size-2 rounded-[2px] bg-[color:var(--status-none)] opacity-55' />
          系统{' '}
          <b className='field-metric text-foreground'>
            {c.reserve == null ? '—' : `${gib(c.reserve)}G`}
          </b>
        </span>
        <span className='inline-flex items-center gap-1.5'>
          <i className='inline-block size-2 rounded-[2px] bg-muted' />
          空余{' '}
          <b className='field-metric text-foreground'>
            {c.free == null ? '—' : `${gibFloor(c.free)}G`}
          </b>
        </span>
        <span>
          此刻实际已用{' '}
          <b className='field-metric text-foreground'>{gib(c.used)}G</b>
        </span>
        <span>
          共 <b className='field-metric text-foreground'>{gib(c.total)}G</b>
          {fit == null ? null : fit === 0 ? (
            <span className='text-[color:var(--status-caution)]'>
              {' '}
              · 放不下新的 2G 槽
            </span>
          ) : (
            <>
              {' '}
              · 还能放 <b className='field-metric text-foreground'>{fit}</b> 台
              2G 槽
            </>
          )}
        </span>
      </div>
    </div>
  )
}

const SLOT_GRID =
  'grid-cols-[minmax(150px,1.3fr)_minmax(52px,.5fr)_minmax(44px,.45fr)_minmax(130px,1.3fr)_minmax(130px,1.2fr)_minmax(130px,1.2fr)_minmax(40px,.4fr)_minmax(72px,.7fr)_minmax(80px,.7fr)]'

function memText(vm: Vm): string {
  if (isHostRuntimeVm(vm)) return '宿主机'
  const b = memoryBytes(vm.machine?.memory)
  return b == null ? '—' : `${gib(b, b % 1024 ** 3 === 0 ? 0 : 1)}G`
}

function SlotTable({
  m,
  poolNameOf,
  poolsLoading,
  canManage,
  onCreate,
  onMigrate,
}: {
  m: ClusterMachine
  poolNameOf: (vmId: string) => string | null
  poolsLoading?: boolean
  canManage: boolean
  onCreate: () => void
  onMigrate: (vm: Vm) => void
}) {
  if (!m.slots.length) {
    const fit = m.capacity?.fit
    return (
      <div className='border-t px-4 pt-7 pb-8 text-center text-[13px] text-muted-foreground'>
        这台机器上还没有槽。
        {fit != null ? (
          <>
            按内存还能放约 <b className='field-metric text-foreground'>{fit}</b>{' '}
            台 2G 槽。
          </>
        ) : null}
        {canManage ? (
          <div className='mt-2.5'>
            <Button size='sm' variant='outline' onClick={onCreate}>
              <ClusterPlusIcon />
              在这台机器上新建槽
            </Button>
          </div>
        ) : null}
      </div>
    )
  }
  return (
    <div
      tabIndex={0}
      role='region'
      aria-label={`${m.name} 槽位列表`}
      className='overflow-x-auto [contain:inline-size] focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
    >
      <div
        className={cn('m-cards grid min-w-[900px] gap-x-3', SLOT_GRID)}
        role='table'
        aria-label={`${m.name} 槽位`}
      >
        <div role='rowgroup' className='col-span-full grid grid-cols-subgrid'>
          <div
            role='row'
            className='col-span-full grid h-[30px] grid-cols-subgrid items-center border-y bg-muted/30 px-4 text-[11px] font-medium tracking-wide text-muted-foreground/80'
          >
            {[
              '槽位',
              '套餐',
              '内存',
              '账号池',
              '出口',
              '状态',
              '在途',
              '今日花费 · 北京时间',
              '操作',
            ].map((h, i) => (
              <div
                key={h}
                role='columnheader'
                className={i >= 6 ? 'text-right' : undefined}
              >
                {h}
              </div>
            ))}
          </div>
        </div>
        <div role='rowgroup' className='col-span-full grid grid-cols-subgrid'>
          {m.slots.map((vm) => {
            const proxy = vm.proxy?.label?.trim() || proxyHostLabel(vm.proxy)
            const pool = poolNameOf(vm.id)
            const inflight = Number(vm.inflight) || 0
            const today = Number(vm.today_cost) || 0
            const vmLabel = slotDisplayTitle(vm)
            const migrateDisabled = vm.runtime_type !== 'kvm'
            const migrateHint = isHostRuntimeVm(vm)
              ? '宿主机服务槽无需迁移 / 扩容'
              : vm.runtime_type !== 'kvm'
                ? '仅支持 KVM 槽'
                : vm.node_id
                  ? '迁移到其他节点，或在原节点扩内存'
                  : '本机槽原地扩内存'
            return (
              <div
                key={vm.id}
                role='row'
                className='col-span-full grid h-[38px] grid-cols-subgrid items-center border-b border-border/40 px-4 text-[13px] last:border-b-0 hover:bg-muted/40'
              >
                <div
                  role='cell'
                  data-m='head'
                  className='flex min-w-0 items-center gap-1.5'
                >
                  <Link
                    to='/vm/$id'
                    params={{ id: vm.id }}
                    className='truncate font-semibold hover:underline max-md:-my-2.5 max-md:block max-md:py-3.5'
                    title={
                      vm.email
                        ? `${vm.name || vm.id} · ${vm.email}`
                        : vm.name || vm.id
                    }
                  >
                    {vmLabel}
                  </Link>
                  <ActiveVmBadge vm={vm} />
                </div>
                <div role='cell' data-m='end'>
                  <TierBadge vm={vm} />
                </div>
                <div
                  role='cell'
                  data-m='more'
                  data-label='内存'
                  className='field-metric font-semibold'
                >
                  {memText(vm)}
                </div>
                <div
                  role='cell'
                  data-label='账号池'
                  className={cn('truncate', !pool && 'text-muted-foreground')}
                  title={pool || undefined}
                >
                  {poolsLoading && !pool ? (
                    <Skeleton
                      aria-label='正在加载账号池'
                      className='h-3.5 w-16'
                    />
                  ) : (
                    pool || '—'
                  )}
                </div>
                <div
                  role='cell'
                  data-m='more'
                  data-half
                  data-label='出口'
                  className='truncate text-muted-foreground'
                  title={proxy}
                >
                  {proxy}
                </div>
                <div role='cell' data-label='状态' className='min-w-0 truncate'>
                  <StatusMark tone={slotStatusTone(vm)} />
                </div>
                <div
                  role='cell'
                  data-m='more'
                  data-label='在途'
                  className={cn(
                    'field-metric text-right',
                    !inflight && 'text-muted-foreground'
                  )}
                >
                  {inflight}
                </div>
                <div
                  role='cell'
                  data-label='今日花费'
                  className={cn(
                    'field-metric text-right',
                    !today && 'text-muted-foreground'
                  )}
                >
                  {fmtUsd(today, 2)}
                </div>
                <div role='cell' data-m='more' data-half className='text-right'>
                  {canManage ? (
                    migrateDisabled ? (
                      <DisabledTooltip tip={migrateHint}>
                        <Button
                          variant='ghost'
                          size='sm'
                          disabled
                          aria-label={`迁移或扩容 ${vmLabel}`}
                        >
                          <ClusterIcon name='swap' />
                          迁移 / 扩容
                        </Button>
                      </DisabledTooltip>
                    ) : (
                      <Button
                        variant='ghost'
                        size='sm'
                        aria-label={`迁移或扩容 ${vmLabel}`}
                        title={migrateHint}
                        onClick={() => onMigrate(vm)}
                      >
                        <ClusterIcon name='swap' />
                        迁移 / 扩容
                      </Button>
                    )
                  ) : (
                    '—'
                  )}
                </div>
                <CardMore as='div' label={vmLabel} />
              </div>
            )
          })}
        </div>
      </div>
    </div>
  )
}

function ConnectionDetails({
  rows,
  summary,
  checkedAt,
  loading,
  error,
}: {
  rows: DetailRow[] | null
  summary: string
  checkedAt: string | null
  loading?: boolean
  error?: string | null
}) {
  return (
    <details className='group border-t'>
      <summary className='flex cursor-pointer list-none items-center gap-2 px-4 py-2.5 text-xs text-muted-foreground [&::-webkit-details-marker]:hidden'>
        <span className='text-[10px] transition-transform group-open:rotate-90'>
          ▸
        </span>
        <span className='max-md:shrink-0'>连接详情</span>
        {summary ? (
          <span className='truncate text-muted-foreground/80'>· {summary}</span>
        ) : loading ? (
          <Skeleton aria-label='正在加载连接详情' className='h-3.5 w-32' />
        ) : null}
        <span className='flex-1' />
        {checkedAt ? (
          <span className='shrink-0 text-muted-foreground/80'>{checkedAt}</span>
        ) : null}
      </summary>
      {error ? (
        <p className='px-4 pb-3 pl-9 text-xs text-[color:var(--status-bad)]'>
          {error}
        </p>
      ) : !rows ? (
        <div aria-busy='true' className='space-y-1.5 px-4 pb-3 pl-9'>
          <Skeleton className='h-3.5 w-48' />
          <Skeleton className='h-3.5 w-36' />
        </div>
      ) : (
        <dl className='grid grid-cols-[92px_1fr] gap-x-3.5 gap-y-1.5 px-4 pb-3.5 pl-9 text-xs'>
          {rows.map((row) => (
            <div key={row.label} className='contents'>
              <dt className='text-muted-foreground'>{row.label}</dt>
              <dd className='min-w-0'>
                <span className='font-mono break-all'>
                  {row.tone ? (
                    <i
                      className='mr-1.5 inline-block size-[7px] rounded-full align-[1px]'
                      style={{ background: DOT[row.tone] }}
                    />
                  ) : null}
                  {row.value}
                </span>
                {row.hint ? (
                  <div className='text-[11px] text-muted-foreground'>
                    {row.hint}
                  </div>
                ) : null}
              </dd>
            </div>
          ))}
        </dl>
      )}
    </details>
  )
}

/** 选中那台机器的页：动作、内存余量、它上面的槽、连接详情。 */
export function MachineDetail({
  machines,
  selectedId,
  onSelect,
  poolNameOf,
  poolsLoading,
  canManage,
  localDetails,
  localRefresh,
  onOpenNode,
  onRemove,
  onCreate,
  onMigrate,
}: {
  machines: ClusterMachine[]
  selectedId: string
  onSelect: (id: string) => void
  poolNameOf: (vmId: string) => string | null
  poolsLoading?: boolean
  canManage: boolean
  /** 主控的连接详情；节点的同类信息在「连接设置」面板里，不在这里重复。 */
  localDetails: {
    rows: DetailRow[] | null
    summary: string
    checkedAt: string | null
    loading?: boolean
    error?: string | null
  }
  localRefresh: { pending: boolean; run: () => void }
  onOpenNode: (nodeId: string, tab: SshPanelTab) => void
  onRemove: (m: ClusterMachine) => void
  onCreate: (m: ClusterMachine) => void
  onMigrate: (vm: Vm) => void
}) {
  const m = machines.find((x) => x.id === selectedId) || machines[0]
  if (!m) return null
  return (
    <Tabs value={m.id} onValueChange={onSelect} className='gap-0'>
      <TabsList
        aria-label='集群机器切换'
        className='h-auto w-full justify-start gap-0.5 rounded-none border-b bg-transparent px-2.5 pt-1.5 pb-0 sm:justify-start'
      >
        {machines.map((machine) => (
          <TabsTrigger
            key={machine.id}
            value={machine.id}
            className='-mb-px flex-none gap-1.5 rounded-none border-0 border-b-2 border-transparent bg-transparent px-3 pt-2 pb-2.5 text-[13px] font-normal whitespace-nowrap text-muted-foreground shadow-none hover:text-foreground data-[state=active]:border-primary data-[state=active]:bg-transparent data-[state=active]:font-semibold data-[state=active]:text-foreground data-[state=active]:shadow-none dark:data-[state=active]:border-primary dark:data-[state=active]:bg-transparent'
          >
            {machine.name}
            <span className='field-metric rounded-full bg-muted px-1.5 text-[11px] font-semibold text-muted-foreground'>
              {machine.slots.length}
            </span>
          </TabsTrigger>
        ))}
      </TabsList>
      {machines.map((machine) => (
        <TabsContent key={machine.id} value={machine.id} className='mt-0'>
          {machine.id === m.id ? (
            <>
              <div className='flex flex-wrap items-center gap-x-2.5 gap-y-2 px-4 py-3'>
                <span className='text-[15px] font-bold'>{m.name}</span>
                <MachineChip role={m.role} />
                <span className='field-host text-xs text-muted-foreground'>
                  {m.address}
                </span>
                <StatusMark tone={m.tone} />
                <div className='ms-auto flex flex-wrap items-center gap-1.5'>
                  {m.role === 'local' ? (
                    <Button
                      size='sm'
                      variant='ghost'
                      className='h-7 px-2.5 text-xs'
                      loading={localRefresh.pending}
                      onClick={localRefresh.run}
                    >
                      <RefreshCw className='size-3.5' aria-hidden='true' />
                      重新观测
                    </Button>
                  ) : canManage && m.remote ? (
                    <>
                      <Button
                        size='sm'
                        variant='outline'
                        className='h-7 px-2.5 text-xs'
                        disabled={m.remote.link.state !== 'ready'}
                        onClick={() => onOpenNode(m.id, 'terminal')}
                      >
                        <ClusterIcon name='terminal' />
                        终端
                      </Button>
                      {m.remote.platform !== 'darwin' ? (
                        <Button
                          size='sm'
                          variant='outline'
                          className='h-7 px-2.5 text-xs'
                          onClick={() => onOpenNode(m.id, 'docker')}
                        >
                          <Container className='size-3.5' aria-hidden='true' />
                          Docker
                        </Button>
                      ) : null}
                      <Button
                        size='sm'
                        variant='outline'
                        className='h-7 px-2.5 text-xs'
                        onClick={() => onOpenNode(m.id, 'link')}
                      >
                        <ClusterIcon name='settings' />
                        连接设置
                      </Button>
                      <span className='w-1' />
                      {m.slots.length > 0 ? (
                        <DisabledTooltip tip={removeNodeHint(m)}>
                          <Button
                            size='sm'
                            variant='destructive-outline'
                            className='h-7 px-2.5 text-xs'
                            disabled
                          >
                            <Trash2 className='size-3.5' aria-hidden='true' />
                            移除节点
                          </Button>
                        </DisabledTooltip>
                      ) : (
                        <Button
                          size='sm'
                          variant='destructive-outline'
                          className='h-7 px-2.5 text-xs'
                          title={removeNodeHint(m)}
                          onClick={() => onRemove(m)}
                        >
                          <Trash2 className='size-3.5' aria-hidden='true' />
                          移除节点
                        </Button>
                      )}
                    </>
                  ) : null}
                </div>
              </div>
              <CapacityBar m={m} />
              <SlotTable
                m={m}
                poolNameOf={poolNameOf}
                poolsLoading={poolsLoading}
                canManage={canManage}
                onCreate={() => onCreate(m)}
                onMigrate={onMigrate}
              />
              {m.role === 'local' ? (
                <ConnectionDetails {...localDetails} />
              ) : null}
            </>
          ) : null}
        </TabsContent>
      ))}
    </Tabs>
  )
}
