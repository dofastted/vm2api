import { useCallback, useState } from 'react'
import { useQueries, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import { Plus, RotateCw } from 'lucide-react'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import {
  clusterLocalQueryOptions,
  clusterNodesQueryOptions,
} from '@/features/cluster/queries'
import { JumpBar } from '@/features/mobile/jump-bar'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { Composer } from './composer'
import { DetailDialog } from './detail-dialog'
import { newDraft, recentQueryOptions, type Draft, type Recent } from './draft'
import { adviceOf, phaseOf, type Part } from './guide'
import { Attention, HostBand, type Row, type RowActions } from './machine-list'
import './machines.css'
import {
  jobOf,
  localHost,
  nameOf,
  nodeHost,
  usageOf,
  type Host,
  type Size,
} from './model'
import {
  deleteMachine,
  dismissJob,
  hostMachinesQueryOptions,
  machinesKey,
  machineUsageQueryOptions,
  powerMachine,
  resizeMachine,
  type HostMachines,
  type MachineJob,
} from './queries'
import { Tracker } from './tracker'

/** 正在填的新建页。 */
type Making = {
  draft: Draft
  /** 上次没建成的那条记录，建出新的以后清掉。 */
  retry?: { host: string; id: string; field?: string }
}

type Confirm =
  | { action: 'stop' | 'restart' | 'delete'; row: Row }
  | { action: 'resize'; row: Row; size: Size }

const CONFIRM = {
  stop: {
    title: '关机',
    text: '里面正在跑的程序会停下来，数据还在，随时可以再开机。',
  },
  restart: { title: '重启', text: '里面正在跑的程序会中断一会儿。' },
  delete: {
    title: '删除',
    text: '机器和里面的数据会一起删除，无法恢复。',
  },
  resize: {
    title: '改大小并重启',
    text: '虚拟机会先关机，改完自动开机。里面正在跑的程序会中断，数据还在。',
  },
} as const

const toTop = () => window.scrollTo(0, 0)

export function MachinesPage() {
  const qc = useQueryClient()
  const dash = useQuery(dashboardQueryOptions(10_000))
  const local = useQuery(clusterLocalQueryOptions())
  const nodes = useQuery(clusterNodesQueryOptions('adaptive'))
  const recent = useQuery(recentQueryOptions).data ?? []
  const [making, setMaking] = useState<Making | null>(null)
  const [open, setOpen] = useState<{ id: string; part?: Part } | null>(null)
  const [confirm, setConfirm] = useState<Confirm | null>(null)

  const known: Host[] = [
    localHost(dash.data?.host, local.data, window.location.hostname),
    ...(nodes.data ?? []).map(nodeHost),
  ]
  const lists = useQueries({
    queries: known.map((h) => hostMachinesQueryOptions(h.id, !h.blocked)),
  })
  const usages = useQueries({
    queries: known.map((h, i) =>
      machineUsageQueryOptions(
        h.id,
        !h.blocked &&
          !!lists[i].data?.machines.some((m) => m.state === 'running')
      )
    ),
  })
  const hosts = known.map((h, i) => ({
    ...h,
    // 从外面访问这台宿主机的地址，后端知道就用后端的。
    address: lists[i].data?.address || h.address,
  }))
  const machines = Object.fromEntries(
    hosts.map((h, i) => [h.id, lists[i].data?.machines ?? []])
  )
  const jobs = hosts.map((_, i) => lists[i].data?.jobs ?? [])

  const rows: Row[] = hosts.flatMap((host, i) =>
    machines[host.id].map((machine) => ({
      host,
      machine,
      job: jobOf(jobs[i], machine),
      usage: usageOf(usages[i].data, !!usages[i].error, machine.id),
      outdated:
        host.blocked ??
        (lists[i].error ? `列表刷新失败：${lists[i].error.message}` : null),
    }))
  )

  // 新建的都在最上面跟着：这次建的，加上别处建的、还没建成的。
  const mine = recent.filter((r) => hosts.some((h) => h.id === r.host))
  const tracked = [
    ...mine,
    ...hosts.flatMap((h, i) =>
      jobs[i]
        .filter(
          (j) =>
            j.action === 'create' &&
            j.status !== 'done' &&
            !mine.some((r) => r.id === j.id)
        )
        .map((j) => ({ id: j.id, host: h.id, name: j.name, kind: j.kind }))
    ),
  ].flatMap((t) => {
    const i = hosts.findIndex((h) => h.id === t.host)
    const phase = phaseOf(t.id, jobs[i], rows)
    // 列表读不到时，不能说成机器没了；宿主机那一块会写明读不到的原因。
    const unread = !lists[i]?.data || lists[i].error || hosts[i].blocked
    return phase.at === 'listed' || (phase.at === 'missing' && unread)
      ? []
      : [{ ...t, phase }]
  })
  const ready = new Set(
    tracked.flatMap(({ phase }) =>
      phase.at === 'ready' ? [phase.row.machine.id] : []
    )
  )
  const others = rows.filter((r) => !ready.has(r.machine.id))
  const waiting = others.filter((r) => adviceOf(r)).length

  const usable = hosts.filter((h) => !h.blocked)
  const loading =
    local.isLoading || nodes.isLoading || lists.some((l) => l.isLoading)
  const empty =
    !rows.length && !tracked.length && !lists.some((l) => l.error) && !loading
  const blank = (): Making => ({ draft: newDraft(usable[0]?.id ?? '') })
  // 没有机器时，页面本身就是新建。
  const composing = making ?? (empty && usable.length ? blank() : null)
  const opened = rows.find((r) => r.machine.id === open?.id)

  const refresh = useCallback(
    (host: string) => qc.invalidateQueries({ queryKey: machinesKey(host) }),
    [qc]
  )
  const setRecent = (next: (old: Recent[]) => Recent[]) =>
    qc.setQueryData(recentQueryOptions.queryKey, (old) => next(old ?? []))
  const forget = (id: string) =>
    setRecent((old) => old.filter((r) => r.id !== id))

  const run = async (host: string, work: Promise<unknown>) => {
    try {
      await work
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e))
    }
    await refresh(host)
  }

  const act = (row: Row, action: 'start' | 'stop' | 'restart' | 'delete') => {
    const { host, machine } = row
    if (action === 'delete') setOpen(null)
    // 已经在用它了，不再当成刚建好的。
    if (machine.machine_id) forget(machine.machine_id)
    void run(
      host.id,
      action === 'delete'
        ? deleteMachine(host.id, machine.id)
        : powerMachine(host.id, machine.id, action)
    )
  }

  const resize = (row: Row, size: Size) =>
    void run(row.host.id, resizeMachine(row.host.id, row.machine, size))

  const dismiss = (host: string, id: string) =>
    void run(host, dismissJob(host, id))

  const compose = (next: Making) => {
    setMaking(next)
    toTop()
  }

  const created = async (job: MachineJob, draft: Draft) => {
    const { host } = draft
    const old = making?.retry
    setRecent((all) => [
      { id: job.id, host, name: job.name, kind: job.kind, draft },
      ...all.filter((r) => r.id !== old?.id),
    ])
    // 先把这个任务放进列表，不等下一次刷新，页面才不会空一下。
    await qc.cancelQueries({ queryKey: machinesKey(host), exact: true })
    qc.setQueryData<HostMachines>(
      machinesKey(host),
      (list) => list && { ...list, jobs: [...list.jobs, job] }
    )
    setMaking(null)
    toTop()
    if (old) dismiss(old.host, old.id)
    void refresh(host)
  }

  const actions: RowActions = {
    onOpen: (row, part) => setOpen({ id: row.machine.id, part }),
    onStart: (row) => act(row, 'start'),
    onStop: (row) => setConfirm({ action: 'stop', row }),
    onDelete: (row) => setConfirm({ action: 'delete', row }),
  }

  return (
    <PageHeader
      title={VIEW_TITLES.machines}
      fluid
      extra={
        composing ? null : (
          <Button disabled={!usable.length} onClick={() => compose(blank())}>
            <Plus aria-hidden='true' />
            新建机器
          </Button>
        )
      }
    >
      <div className='machines space-y-5'>
        {composing ? (
          <Composer
            key={making?.retry?.id ?? 'new'}
            hosts={hosts}
            machines={machines}
            init={composing.draft}
            retry={composing.retry}
            onTouch={() => setMaking((old) => old ?? composing)}
            onBack={empty ? undefined : () => setMaking(null)}
            onCreated={(job, draft) => void created(job, draft)}
          />
        ) : (
          <>
            {rows.length ? (
              <JumpBar
                items={[
                  ...(waiting
                    ? [{ id: 'jump-attention', label: `要处理 ${waiting}` }]
                    : []),
                  ...(hosts.length > 1
                    ? hosts.map((h) => ({
                        id: `jump-${h.id}`,
                        label: `${h.name} ${machines[h.id].length}`,
                      }))
                    : [
                        { id: `jump-${hosts[0].id}`, label: '宿主机' },
                        {
                          id: `jump-${hosts[0].id}-list`,
                          label: `机器 ${rows.length}`,
                        },
                      ]),
                ]}
              />
            ) : null}
            {tracked.map(({ id, host, name, kind, phase }) => {
              const saved = mine.find((r) => r.id === id)?.draft
              return (
                <Tracker
                  key={id}
                  name={name}
                  kind={kind}
                  phase={phase}
                  saved={!!saved}
                  onRefresh={() => void refresh(host)}
                  onRetry={(field) =>
                    compose({
                      // 端口留着上次填的，不再跟着镜像换。
                      draft: saved
                        ? { ...saved, portsTouched: true }
                        : newDraft(host),
                      retry: { host, id, field },
                    })
                  }
                  onDismiss={() => dismiss(host, id)}
                  onClose={() => forget(id)}
                  onOpen={actions.onOpen}
                />
              )
            })}
            <div id='jump-attention' className='empty:hidden'>
              <Attention rows={others} {...actions} />
            </div>
            {!usable.length && !loading ? (
              <NoHost
                hosts={hosts}
                onRecheck={() =>
                  Promise.all([local.refetch(), nodes.refetch()])
                }
              />
            ) : null}
            {!rows.length && loading && !lists.some((l) => l.data) ? (
              <div className='space-y-2' aria-busy='true'>
                <Skeleton className='h-16 w-full' />
                <Skeleton className='h-16 w-full' />
              </div>
            ) : usable.length || rows.length ? (
              hosts.map((h, i) => (
                <HostBand
                  key={h.id}
                  host={h}
                  rows={rows.filter((r) => r.host.id === h.id)}
                  loading={lists[i].isLoading}
                  error={h.blocked ? null : (lists[i].error?.message ?? null)}
                  {...actions}
                />
              ))
            ) : null}
          </>
        )}
      </div>

      {opened ? (
        <DetailDialog
          key={`${opened.machine.id} ${open?.part}`}
          row={opened}
          part={open?.part}
          onClose={() => setOpen(null)}
          onPower={(action) =>
            action === 'start'
              ? act(opened, 'start')
              : setConfirm({ action, row: opened })
          }
          onResize={(size) =>
            opened.machine.kind === 'kvm' && opened.machine.state === 'running'
              ? setConfirm({ action: 'resize', row: opened, size })
              : resize(opened, size)
          }
          onDelete={() => actions.onDelete(opened)}
          onDismiss={(id) => dismiss(opened.host.id, id)}
        />
      ) : null}
      {confirm ? (
        <ConfirmDialog
          open
          onOpenChange={(o) => !o && setConfirm(null)}
          title={`${CONFIRM[confirm.action].title}「${nameOf(confirm.row.machine)}」？`}
          desc={CONFIRM[confirm.action].text}
          confirmText={CONFIRM[confirm.action].title}
          destructive={confirm.action === 'delete'}
          handleConfirm={() => {
            if (confirm.action === 'resize') resize(confirm.row, confirm.size)
            else act(confirm.row, confirm.action)
            setConfirm(null)
          }}
        />
      ) : null}
    </PageHeader>
  )
}

/** 一台能用的宿主机都没有：每台写明原因和先做什么。 */
function NoHost({
  hosts,
  onRecheck,
}: {
  hosts: Host[]
  onRecheck: () => Promise<unknown>
}) {
  const [checking, setChecking] = useState(false)
  return (
    <section className='rounded-xl border bg-card p-4 sm:p-6'>
      <h2 className='text-lg font-semibold'>先准备一台能用的宿主机</h2>
      <p className='mt-1 text-sm text-pretty text-muted-foreground'>
        机器要建在装了 Docker 的 Linux
        服务器上。下面这些现在都用不了，处理好任意一台就行。
      </p>
      <ul className='mt-4 grid gap-x-8 gap-y-5 @3xl/content:grid-cols-2 @7xl/content:grid-cols-3'>
        {hosts.map((h) => (
          <li key={h.id} className='min-w-0 border-t pt-3 text-sm'>
            <p className='font-medium'>
              {h.name}{' '}
              <span className='font-normal text-muted-foreground'>
                {h.address}
              </span>
            </p>
            <p className='mt-1 break-words text-[color:var(--status-warn)]'>
              {h.blocked}
            </p>
            {h.fix ? <p className='mt-1 text-pretty'>{h.fix}</p> : null}
          </li>
        ))}
      </ul>
      <Button
        className='mt-5'
        loading={checking}
        onClick={() => {
          setChecking(true)
          void onRecheck().finally(() => setChecking(false))
        }}
      >
        <RotateCw aria-hidden='true' />
        重新检查宿主机
      </Button>
    </section>
  )
}
