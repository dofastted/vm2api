import { useEffect, useId, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { StatusTone } from '@/types/status'
import { RefreshCw } from 'lucide-react'
import {
  getVmKernelSwitch,
  isApiError,
  startVmKernelSwitch,
  type VmKernelSwitchJob,
} from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import { clusterNodesQueryOptions } from '@/features/cluster/queries'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import {
  cragHostStatusQueryOptions,
  vmsListQueryOptions,
  type CragHostStatus,
  type GeminiHostStatus,
} from '@/features/vm/queries'
import { termLabel, type CragProduct } from './crag-catalog'
import { join } from './crag-layout'
import { SubscriptionTime } from './crag-order-item'
import { orderTone } from './crag-order-model'
import type { ShopContext } from './crag-shop'
import {
  clusterHostUsage,
  cragShopSlotsQueryOptions,
  freeSeats,
  quotaGrants,
  quotaLevels,
  resolveHostLabel,
  switchErrorText,
  switchJobResult,
  type QuotaGrant,
  type SwitchResult,
} from './crag-shop-slots'

const seatText = (value: number) =>
  Number.isFinite(value) ? String(value) : '不限'

const day = new Intl.DateTimeFormat('zh-CN', {
  year: 'numeric',
  month: 'numeric',
  day: 'numeric',
})
const dayText = (seconds: number) => day.format(new Date(seconds * 1000))

function LevelChart({
  grants,
  running,
}: {
  grants: readonly QuotaGrant[]
  running?: number | null
}) {
  const now = Math.floor(Date.now() / 1000)
  const levels = quotaLevels(grants, now)
  if (!levels.length)
    return (
      <p className='text-sm text-muted-foreground'>
        还没有额度。付款后，这里会显示每个时间段有几个槽位。
      </p>
    )
  const last = levels[levels.length - 1].end
  const finite = levels
    .map((level) => level.slots)
    .filter((slots) => Number.isFinite(slots))
  const top = Math.max(1, running ?? 0, ...finite) * 1.2
  const height = (slots: number) => Math.min(100, (slots / top) * 100)
  return (
    <figure className='space-y-1.5'>
      <div
        role='img'
        aria-label={levels
          .map(
            (level) => `到 ${dayText(level.end)} 有 ${seatText(level.slots)} 个`
          )
          .join('，')}
        className='relative flex h-28 items-end gap-0.5 border-b'
      >
        {levels.map((level) => (
          <div
            key={level.end}
            className='grid min-w-6 place-items-start overflow-hidden rounded-t-sm bg-ok-2 px-1.5 pt-0.5 text-xs font-semibold text-ok-5 tabular-nums'
            style={{
              width: `${((level.end - level.from) / (last - now)) * 100}%`,
              height: `${height(level.slots)}%`,
            }}
          >
            {seatText(level.slots)}
          </div>
        ))}
        {running ? (
          <div
            className='pointer-events-none absolute inset-x-0 border-t-2 border-dashed border-foreground/50'
            style={{ bottom: `${height(running)}%` }}
          >
            <span className='absolute end-0 bottom-0.5 rounded bg-card px-1 text-xs tabular-nums'>
              在用 {running}
            </span>
          </div>
        ) : null}
      </div>
      <figcaption className='flex gap-0.5 text-xs whitespace-nowrap text-muted-foreground tabular-nums'>
        <span
          className='min-w-10'
          style={{
            width: `${levels.length > 1 ? ((levels[0].end - now) / (last - now)) * 100 : 0}%`,
          }}
        >
          今天
        </span>
        {levels.length > 1 ? (
          <span>{dayText(levels[0].end)} 起减少</span>
        ) : null}
        <span className='ms-auto ps-2'>{dayText(last)}</span>
      </figcaption>
    </figure>
  )
}

function GrantList({ grants }: { grants: readonly QuotaGrant[] }) {
  const now = Math.floor(Date.now() / 1000)
  if (!grants.length) return null
  return (
    <section className='min-w-0'>
      <h3 className='mb-1.5 text-sm font-semibold'>每一份槽位</h3>
      <ul className='divide-y text-sm'>
        {grants.map((grant, index) => (
          <li
            key={`${grant.code_id ?? 'base'}-${grant.expires_at}-${index}`}
            className='flex flex-wrap items-baseline justify-between gap-x-3 py-2 tabular-nums'
          >
            <span>
              <b className='font-medium'>{seatText(grant.slots)} 个槽位</b>
              <span className='ms-2 font-mono text-xs text-muted-foreground'>
                {grant.code_id ? grant.code_id.slice(0, 8) : '初始额度'}
              </span>
            </span>
            <span className='text-[13px] text-muted-foreground'>
              <SubscriptionTime seconds={grant.expires_at} /> 到期，还有{' '}
              {Math.max(1, Math.ceil((grant.expires_at - now) / 86_400))} 天
            </span>
          </li>
        ))}
      </ul>
      {grants.length > 1 ? (
        <p className='mt-1 text-[13px] text-muted-foreground'>
          某一份到期只减少它自己的槽位，其余照常使用。
        </p>
      ) : null}
    </section>
  )
}

function ActivationLog({ orders }: Pick<ShopContext, 'orders'>) {
  const recent = orders
    ?.filter((order) => order.status === 'paid' || order.status === 'fulfilled')
    .slice(0, 6)
  return (
    <section className='min-w-0'>
      <h3 className='mb-1.5 text-sm font-semibold'>激活记录</h3>
      {recent?.length ? (
        <ul className='divide-y text-sm'>
          {recent.map((order) => (
            <li
              key={order.order_id}
              className='flex flex-wrap items-center justify-between gap-x-3 gap-y-1 py-2'
            >
              <span className='min-w-0'>
                {termLabel(order.term, order.sku, order.months)}
                {order.slot_limit === null
                  ? ''
                  : ` · ${order.slot_limit === 'unlimited' ? '不限' : order.slot_limit} 个槽位`}
                <span className='block text-xs text-muted-foreground tabular-nums'>
                  <SubscriptionTime seconds={order.created_at} />
                </span>
              </span>
              <StatusMark tone={orderTone(order)} variant='pill' />
            </li>
          ))}
        </ul>
      ) : (
        <p className='text-sm text-muted-foreground'>
          付款后，到账和激活结果会记在这里。
        </p>
      )}
    </section>
  )
}

type Row = {
  id: string
  name: string | null
  location?: string
  kernel: string
  tone: StatusTone
}

function RunnerTable({
  who,
  rows,
  showLocation = false,
}: {
  who: string
  rows: readonly Row[]
  showLocation?: boolean
}) {
  return (
    <div className='max-h-72 overflow-auto rounded-lg border'>
      <table className='w-full text-sm'>
        <thead className='sticky top-0 bg-muted text-xs text-muted-foreground'>
          <tr>
            <th scope='col' className='px-3 py-2 text-start font-medium'>
              {who}
            </th>
            {showLocation ? (
              <th scope='col' className='px-3 py-2 text-start font-medium'>
                所在机器
              </th>
            ) : null}
            <th scope='col' className='px-3 py-2 text-start font-medium'>
              内核
            </th>
            <th scope='col' className='px-3 py-2 text-start font-medium'>
              状态
            </th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.id} className='border-t'>
              <th scope='row' className='px-3 py-2 text-start font-medium'>
                <span className='wrap-anywhere'>{row.name || row.id}</span>
                {row.name && row.name !== row.id ? (
                  <span className='block font-mono text-xs font-normal wrap-anywhere text-muted-foreground'>
                    {row.id}
                  </span>
                ) : null}
              </th>
              {showLocation ? (
                <td className='px-3 py-2 whitespace-nowrap text-muted-foreground'>
                  {row.location ?? '本机（主控）'}
                </td>
              ) : null}
              <td className='px-3 py-2 whitespace-nowrap text-muted-foreground'>
                {row.kernel}
              </td>
              <td className='px-3 py-2'>
                <StatusMark tone={row.tone} variant='pill' />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

const okTone: StatusTone = { key: 'matched', cls: 'ok', text: '已匹配' }
const missingTone: StatusTone = {
  key: 'missing',
  cls: 'caution',
  text: '缺槽位',
}
const idleTone: StatusTone = { key: 'idle', cls: 'none', text: '不占槽位' }

const SWITCH_RESULTS_KEY = ['panel', 'crag-shop', 'switch-results'] as const
const SWITCH_POLL_MS = 2_000
const SWITCH_POLL_MISSES = 5

/** 等一个切换任务结束。读取偶尔失败不算任务失败，连续读不到才放弃。 */
async function waitForSwitch(
  vmId: string,
  started: VmKernelSwitchJob
): Promise<SwitchResult> {
  let job = started
  let misses = 0
  while (job.status === 'running') {
    await new Promise((resolve) => window.setTimeout(resolve, SWITCH_POLL_MS))
    try {
      const next = await getVmKernelSwitch(vmId)
      if (!next || next.id !== started.id)
        return {
          state: 'failed',
          text: '切换记录已丢失，控制面可能重启过。请核对这个槽的实际状态。',
        }
      job = next
      misses = 0
    } catch {
      misses += 1
      if (misses >= SWITCH_POLL_MISSES)
        return {
          state: 'failed',
          text: '暂时读不到切换结果。请刷新后核对这个槽，不要重复提交。',
        }
    }
  }
  return switchJobResult(job)
}

const resultTone: Record<SwitchResult['state'], string> = {
  queued: 'text-muted-foreground',
  running: 'text-muted-foreground',
  done: 'text-ok-3',
  deferred: 'text-warn-3',
  failed: 'text-destructive',
}

function SwitchSection({
  candidates,
  free,
  missing,
  focus,
  onBuyMore,
}: {
  candidates: ReadonlyArray<{ vm_id: string; name: string | null }>
  free: number | 'unlimited' | null
  missing: number
  focus: boolean
  onBuyMore: () => void
}) {
  const headingId = useId()
  const qc = useQueryClient()
  const section = useRef<HTMLElement>(null)
  const [picked, setPicked] = useState<string[]>([])
  const [confirming, setConfirming] = useState(false)
  // 结果放进查询缓存：切换期间收起折叠区再打开，进度还在。
  const { data: results } = useQuery<Record<string, SwitchResult>>({
    queryKey: SWITCH_RESULTS_KEY,
    queryFn: () => ({}),
    enabled: false,
    initialData: {},
    staleTime: Infinity,
  })
  const working = Object.values(results).some(
    ({ state }) => state === 'queued' || state === 'running'
  )
  const selected = picked.filter((id) =>
    candidates.some((slot) => slot.vm_id === id)
  )
  const over =
    typeof free === 'number' ? Math.max(0, selected.length - free) : 0
  const finished = Object.entries(results).filter(
    ([id]) => !candidates.some((slot) => slot.vm_id === id)
  )

  useEffect(() => {
    if (!focus) return
    section.current?.scrollIntoView({ block: 'center' })
    section.current?.focus({ preventScroll: true })
  }, [focus])

  const report = (id: string, result: SwitchResult) =>
    qc.setQueryData<Record<string, SwitchResult>>(
      SWITCH_RESULTS_KEY,
      (prior) => ({ ...prior, [id]: result })
    )

  async function switchSelected() {
    const ids = selected
    setConfirming(false)
    setPicked([])
    qc.setQueryData<Record<string, SwitchResult>>(
      SWITCH_RESULTS_KEY,
      Object.fromEntries(
        ids.map((id) => [id, { state: 'queued', text: '等待切换' }])
      )
    )
    // 逐个来：同时提交会互相撞上 crag_subscription_busy。
    for (const id of ids) {
      report(id, { state: 'running', text: '正在切换，槽会重启' })
      try {
        const job = await startVmKernelSwitch(id, { dataplane: 'crag' })
        report(id, await waitForSwitch(id, job))
      } catch (error) {
        report(id, { state: 'failed', text: switchErrorText(error) })
      }
    }
    await Promise.all([
      qc.invalidateQueries({ queryKey: cragShopSlotsQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: cragHostStatusQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
    ])
  }

  if (!candidates.length && !finished.length) return null
  return (
    <section
      ref={section}
      tabIndex={-1}
      aria-labelledby={headingId}
      className='min-w-0 scroll-mt-20 space-y-2.5 rounded-lg border p-3.5 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50'
    >
      <div>
        <h3 id={headingId} className='text-sm font-semibold'>
          把 cli-node 槽切换到 CRAG
        </h3>
        <p className='text-[13px] text-muted-foreground'>
          系统不会自动切换，只切换你勾选的槽。切换时槽会重启，每个占 1 个槽位。
        </p>
      </div>
      {candidates.length ? (
        <ul className='grid gap-1.5 sm:grid-cols-2'>
          {candidates.map((slot) => {
            const id = `${headingId}-${slot.vm_id}`
            return (
              <li key={slot.vm_id}>
                <label
                  htmlFor={id}
                  className='flex min-h-11 cursor-pointer items-center gap-2.5 rounded-lg border px-3 py-1.5 text-sm has-[[data-state=checked]]:border-select-border has-[[data-state=checked]]:bg-select-surface'
                >
                  <Checkbox
                    id={id}
                    checked={selected.includes(slot.vm_id)}
                    disabled={working}
                    onCheckedChange={(checked) =>
                      setPicked(
                        checked === true
                          ? [...selected, slot.vm_id]
                          : selected.filter((item) => item !== slot.vm_id)
                      )
                    }
                  />
                  <span className='min-w-0'>
                    <span className='block font-medium wrap-anywhere'>
                      {slot.name || slot.vm_id}
                    </span>
                    {results[slot.vm_id] ? (
                      <span
                        role='status'
                        className={join(
                          'block text-[13px] break-words',
                          resultTone[results[slot.vm_id].state]
                        )}
                      >
                        {results[slot.vm_id].text}
                      </span>
                    ) : null}
                  </span>
                </label>
              </li>
            )
          })}
        </ul>
      ) : null}
      {finished.length ? (
        <ul aria-label='切换结果' className='space-y-1 text-sm'>
          {finished.map(([id, result]) => (
            <li key={id} role='status' className='break-words'>
              <span className='font-mono text-xs'>{id}</span>{' '}
              <span className={resultTone[result.state]}>{result.text}</span>
            </li>
          ))}
        </ul>
      ) : null}
      <SeatCheck
        free={free}
        missing={missing}
        count={selected.length}
        over={over}
      />
      <div className='flex flex-wrap gap-2'>
        <Button
          type='button'
          size='sm'
          disabled={working || !selected.length || over > 0}
          loading={working}
          onClick={() => setConfirming(true)}
        >
          {selected.length
            ? `切换这 ${selected.length} 个槽…`
            : '先勾选要切换的槽'}
        </Button>
        {free === 0 || over ? (
          <Button type='button' size='sm' variant='outline' onClick={onBuyMore}>
            补买槽位
          </Button>
        ) : null}
      </div>
      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={`把 ${selected.length} 个槽切换到 CRAG？`}
        desc={
          <div className='space-y-2 text-sm'>
            <p>选中的槽会重启并改用 CRAG，正在处理的请求可能中断。</p>
            <p className='font-medium wrap-anywhere text-foreground'>
              {selected
                .map(
                  (id) =>
                    candidates.find((slot) => slot.vm_id === id)?.name || id
                )
                .join('、')}
            </p>
            <SeatCheck
              free={free}
              missing={missing}
              count={selected.length}
              over={over}
            />
          </div>
        }
        confirmText='确认切换'
        cancelBtnText='取消'
        // 确认框开着时额度也可能变化，所以这里再核对一次。
        disabled={!selected.length || over > 0}
        handleConfirm={() => void switchSelected()}
      />
    </section>
  )
}

function SeatCheck({
  free,
  missing,
  count,
  over,
}: {
  free: number | 'unlimited' | null
  missing: number
  count: number
  over: number
}) {
  return (
    <p
      role={over ? 'alert' : undefined}
      className={join(
        'text-sm tabular-nums',
        over ? 'text-destructive' : 'text-muted-foreground'
      )}
    >
      {free === null
        ? '暂时读不到空闲槽位数。额度不够时，槽切换后会停机，不会启动。'
        : free === 0
          ? `现在没有空闲槽位${missing ? `，还有 ${missing} 个 CRAG 槽在等` : ''}。先补买，再回来切换。`
          : `空闲槽位 ${free === 'unlimited' ? '不限' : `${free} 个`}，已选 ${count} 个。${over ? `超出 ${over} 个，切换后会停机。请减少选择或先补买槽位。` : ''}`}
    </p>
  )
}

function CragRunners({
  host,
  focusSwitch,
  onBuyMore,
}: {
  host?: CragHostStatus
  focusSwitch: boolean
  onBuyMore: () => void
}) {
  const query = useQuery(cragShopSlotsQueryOptions())
  const nodesQuery = useQuery({
    ...clusterNodesQueryOptions(),
    retry: false,
  })
  const nodes = Array.isArray(nodesQuery.data) ? nodesQuery.data : undefined
  const data = query.isError ? undefined : query.data
  const missing = data?.crag_missing ?? 0
  const hostBreakdown = data ? clusterHostUsage(data, nodes) : []
  const capacityText =
    host?.state === 'unredeemed' || host?.state === 'expired'
      ? '0 个'
      : host?.slot_limit === 'unlimited'
        ? '不限'
        : typeof host?.slot_limit === 'number'
          ? `${host.slot_limit} 个`
          : '待核对'
  const free = freeSeats(data, host)
  const freeText =
    free === 'unlimited'
      ? '不限'
      : typeof free === 'number'
        ? `${free} 个`
        : '待核对'
  const rows: Row[] = (data?.slots ?? []).map((slot) => ({
    id: slot.vm_id,
    name: slot.name,
    location: `${resolveHostLabel(slot.node_id, nodes)}${slot.runtime_type === 'kvm' ? ' · KVM' : ''}`,
    kernel: slot.dataplane === 'crag' ? 'CRAG' : 'cli-node',
    tone:
      slot.dataplane === 'cli-node'
        ? idleTone
        : slot.matched
          ? okTone
          : missingTone,
  }))
  return (
    <>
      {data ? (
        <section className='min-w-0 space-y-2 rounded-lg border bg-muted/30 p-3'>
          <div className='flex flex-wrap items-baseline justify-between gap-2'>
            <h3 className='text-sm font-semibold'>集群额度分布</h3>
            <p className='text-xs text-muted-foreground tabular-nums'>
              总额度 <b className='text-foreground'>{capacityText}</b> · 已占{' '}
              <b className='text-foreground'>{data.crag_matched}</b> 个 · 空闲{' '}
              <b className='text-foreground'>{freeText}</b>
            </p>
          </div>
          <p className='text-xs text-muted-foreground'>
            在主控购买一次，本机与旗下所有集群节点（Docker /
            KVM）自动共用同一份额度；节点上无需重复购买或兑换。
          </p>
          <ul className='divide-y rounded-md border bg-card text-sm'>
            {hostBreakdown.map((item) => (
              <li
                key={item.hostKey}
                className='flex flex-wrap items-center justify-between gap-2 px-3 py-2 tabular-nums'
              >
                <span className='font-medium'>{item.label}</span>
                <span className='text-xs text-muted-foreground'>
                  {item.cragMatched > 0 || item.cragMissing > 0 ? (
                    <>
                      CRAG 在用{' '}
                      <b className='text-foreground'>{item.cragMatched}</b> 个
                      {item.cragMissing > 0 ? (
                        <b className='ms-1.5 text-warn-3'>
                          （缺槽位 {item.cragMissing} 个）
                        </b>
                      ) : null}
                    </>
                  ) : (
                    'CRAG 在用 0 个'
                  )}
                  {item.cliNode > 0 ? ` · cli-node ${item.cliNode} 个` : ''}
                </span>
              </li>
            ))}
          </ul>
        </section>
      ) : null}
      <section className='min-w-0 space-y-2'>
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <h3 className='text-sm font-semibold'>每个槽的状态</h3>
          <Button
            type='button'
            size='sm'
            variant='ghost'
            loading={query.isFetching}
            onClick={() => void query.refetch()}
          >
            <RefreshCw aria-hidden />
            刷新
          </Button>
        </div>
        {query.isError ? (
          <p role='alert' className='text-sm text-muted-foreground'>
            {isApiError(query.error) && query.error.status === 403
              ? '每个槽的状态只有管理员能查看。'
              : isApiError(query.error) && query.error.status === 404
                ? '当前后端版本还不能列出每个槽的状态，升级后会显示。'
                : '没有读到每个槽的状态，请刷新重试。'}{' '}
            <Link to='/wrap' className='underline underline-offset-4'>
              去内核页查看
            </Link>
          </p>
        ) : !data ? (
          <p role='status' className='text-sm text-muted-foreground'>
            正在读取…
          </p>
        ) : rows.length ? (
          <RunnerTable who='槽' rows={rows} showLocation />
        ) : (
          <p className='text-sm text-muted-foreground'>
            现在没有运行中的槽。停机的槽不占槽位。
          </p>
        )}
        {missing ? (
          <div className='flex flex-wrap items-center justify-between gap-2 rounded-lg border border-warn-2 bg-warn-1 px-3 py-2 text-sm text-warn-3'>
            <p>还有 {missing} 个 CRAG 槽没有槽位，已匹配的照常工作。</p>
            <Button
              type='button'
              size='sm'
              variant='outline'
              onClick={onBuyMore}
            >
              补 {missing} 个槽位
            </Button>
          </div>
        ) : null}
      </section>
      <SwitchSection
        candidates={(data?.slots ?? []).filter(
          (slot) => slot.dataplane === 'cli-node' && slot.switchable
        )}
        free={freeSeats(data, host)}
        missing={missing}
        focus={focusSwitch && !!data}
        onBuyMore={onBuyMore}
      />
    </>
  )
}

function GeminiRunners() {
  const query = useQuery({
    ...geminiInventoryOptions(),
    refetchInterval: false,
  })
  const rows: Row[] = (query.data?.environments ?? []).map((environment) => {
    const oauth = environment.auth_method === 'oauth'
    return {
      id: environment.id,
      name: environment.name ?? null,
      kernel: oauth ? 'CRAG Gemini' : 'API Key',
      tone: !oauth
        ? idleTone
        : environment.crag_license?.valid
          ? okTone
          : missingTone,
    }
  })
  return (
    <section className='min-w-0 space-y-2'>
      <h3 className='text-sm font-semibold'>每个环境的状态</h3>
      {query.isError ? (
        <p role='alert' className='text-sm text-muted-foreground'>
          没有读到环境列表，请稍后重试。
        </p>
      ) : !query.data ? (
        <p role='status' className='text-sm text-muted-foreground'>
          正在读取…
        </p>
      ) : rows.length ? (
        <RunnerTable who='环境' rows={rows} />
      ) : (
        <p className='text-sm text-muted-foreground'>还没有接入环境。</p>
      )}
      <Button size='sm' variant='outline' asChild>
        <Link to='/import' search={{ tab: 'gemini' }}>
          管理 Google OAuth 环境
        </Link>
      </Button>
    </section>
  )
}

/** 「槽位与激活详情」折叠区内容。 */
export default function CragSlotsPanel({
  product,
  isAdmin,
  host,
  geminiHost,
  running,
  ctx,
  focusSwitch,
}: {
  product: CragProduct
  isAdmin: boolean
  host?: CragHostStatus
  geminiHost?: GeminiHostStatus
  running?: number | null
  ctx: ShopContext
  focusSwitch: boolean
}) {
  if (!isAdmin)
    return (
      <>
        <p className='text-sm text-muted-foreground'>
          槽位数量和每个槽的状态由管理员查看。这里显示你自己订单的激活结果。
        </p>
        <ActivationLog orders={ctx.orders} />
      </>
    )
  const isGemini = product === 'craggemini'
  const grants = quotaGrants(isGemini ? geminiHost : host)
  return (
    <>
      <section className='min-w-0'>
        <h3 className='mb-2 text-sm font-semibold'>槽位到期水位</h3>
        <LevelChart grants={grants} running={running} />
      </section>
      <div className='grid gap-x-9 gap-y-5 lg:grid-cols-[minmax(0,1.3fr)_minmax(0,1fr)]'>
        <div className='grid min-w-0 content-start gap-4'>
          {isGemini ? (
            <GeminiRunners />
          ) : (
            <CragRunners
              host={host}
              focusSwitch={focusSwitch}
              onBuyMore={ctx.onBuyMore}
            />
          )}
        </div>
        <div className='grid min-w-0 content-start gap-5'>
          <GrantList grants={grants} />
          <ActivationLog orders={ctx.orders} />
        </div>
      </div>
    </>
  )
}
