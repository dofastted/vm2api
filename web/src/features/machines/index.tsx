import { useState } from 'react'
import { useQueries, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import { Plus } from 'lucide-react'
import { toast } from 'sonner'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { EmptyState } from '@/components/empty-state'
import { PageHeader } from '@/components/page-header'
import {
  clusterLocalQueryOptions,
  clusterNodesQueryOptions,
} from '@/features/cluster/queries'
import { JumpBar } from '@/features/mobile/jump-bar'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { CreateDialog } from './create-dialog'
import { DetailDialog } from './detail-dialog'
import { HostStrip } from './host-strip'
import { MachineList, type Row } from './machine-list'
import './machines.css'
import {
  jobOf,
  localHost,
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
} from './queries'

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

export function MachinesPage() {
  const qc = useQueryClient()
  const dash = useQuery(dashboardQueryOptions(10_000))
  const local = useQuery(clusterLocalQueryOptions())
  const nodes = useQuery(clusterNodesQueryOptions('adaptive'))
  const [creating, setCreating] = useState(false)
  const [openId, setOpenId] = useState<string | null>(null)
  const [confirm, setConfirm] = useState<Confirm | null>(null)

  const hosts: Host[] = [
    localHost(dash.data?.host, local.data, window.location.hostname),
    ...(nodes.data ?? []).map(nodeHost),
  ]
  const lists = useQueries({
    queries: hosts.map((h) => hostMachinesQueryOptions(h.id, !h.blocked)),
  })
  const usages = useQueries({
    queries: hosts.map((h, i) =>
      machineUsageQueryOptions(
        h.id,
        !h.blocked &&
          !!lists[i].data?.machines.some((m) => m.state === 'running')
      )
    ),
  })

  const rows: Row[] = hosts.flatMap((host, i) =>
    (lists[i].data?.machines ?? []).map((machine) => ({
      host,
      machine,
      job: jobOf(lists[i].data?.jobs ?? [], machine),
      usage: usageOf(usages[i].data, !!usages[i].error, machine.id),
      address: lists[i].data?.address || host.address,
      outdated:
        host.blocked ??
        (lists[i].error ? `列表刷新失败：${lists[i].error.message}` : null),
    }))
  )
  const createJobs = hosts.flatMap((host, i) =>
    (lists[i].data?.jobs ?? [])
      // 机器已经在列表里的（没清理掉，或建好了但有提醒），显示在那一行上。
      .filter(
        (j) =>
          j.action === 'create' &&
          j.status !== 'done' &&
          !lists[i].data?.machines.some((m) => m.id === j.machine)
      )
      .map((job) => ({ host: host.id, job }))
  )
  const open = rows.find((r) => r.machine.id === openId)
  const loading = lists.some((l) => l.isLoading)
  const errors = hosts.flatMap((h, i) =>
    lists[i].error ? [{ host: h, message: lists[i].error.message }] : []
  )
  const canCreate = hosts.some((h) => !h.blocked)

  const refresh = (host: string) =>
    qc.invalidateQueries({ queryKey: machinesKey(host) })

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
    if (action === 'delete') setOpenId(null)
    void run(
      host.id,
      action === 'delete'
        ? deleteMachine(host.id, machine.id)
        : powerMachine(host.id, machine.id, action)
    )
  }

  const resize = (row: Row, size: Size) =>
    void run(row.host.id, resizeMachine(row.host.id, row.machine, size))

  const nameOf = (row: Row) => row.machine.name || row.machine.id.slice(0, 12)

  return (
    <PageHeader
      title={VIEW_TITLES.machines}
      fluid
      extra={
        <Button disabled={!canCreate} onClick={() => setCreating(true)}>
          <Plus aria-hidden='true' />
          新建机器
        </Button>
      }
    >
      <div className='machines space-y-5'>
        {rows.length ? (
          <JumpBar
            items={[
              { id: 'jump-hosts', label: '宿主机' },
              { id: 'jump-machines', label: `机器 ${rows.length}` },
            ]}
          />
        ) : null}
        <div id='jump-hosts'>
          <HostStrip
            hosts={hosts}
            counts={Object.fromEntries(
              hosts.map((h, i) => [h.id, lists[i].data?.machines.length ?? 0])
            )}
          />
        </div>
        {errors.map(({ host, message }) => (
          <Alert key={host.id} variant='destructive'>
            <AlertTitle>读不到{host.name}上的机器</AlertTitle>
            <AlertDescription className='break-words'>
              {message}
            </AlertDescription>
          </Alert>
        ))}
        {rows.length || createJobs.length ? (
          <div id='jump-machines'>
            <MachineList
              rows={rows}
              creating={createJobs}
              showHost={hosts.length > 1}
              onOpen={(row) => setOpenId(row.machine.id)}
              onStart={(row) => act(row, 'start')}
              onStop={(row) => setConfirm({ action: 'stop', row })}
              onDismiss={(host, job) =>
                void run(host, dismissJob(host, job.id))
              }
            />
          </div>
        ) : loading ? (
          <div className='space-y-2' aria-busy='true'>
            <Skeleton className='h-16 w-full' />
            <Skeleton className='h-16 w-full' />
          </div>
        ) : errors.length ? null : (
          <div className='rounded-xl border bg-card'>
            <EmptyState
              reason={
                canCreate
                  ? '还没有机器。选好系统和大小，就能建一台。'
                  : '现在没有可用的宿主机，先按上面的提示处理。'
              }
              actionLabel={canCreate ? '新建机器' : undefined}
              onAction={() => setCreating(true)}
            />
          </div>
        )}
      </div>

      {creating ? (
        <CreateDialog
          hosts={hosts}
          onClose={() => setCreating(false)}
          onCreated={(host) => void refresh(host)}
        />
      ) : null}
      {open ? (
        <DetailDialog
          row={open}
          onClose={() => setOpenId(null)}
          onPower={(action) =>
            action === 'start'
              ? act(open, 'start')
              : setConfirm({ action, row: open })
          }
          onResize={(size) =>
            open.machine.kind === 'kvm' && open.machine.state === 'running'
              ? setConfirm({ action: 'resize', row: open, size })
              : resize(open, size)
          }
          onDelete={() => setConfirm({ action: 'delete', row: open })}
          onDismiss={(id) =>
            void run(open.host.id, dismissJob(open.host.id, id))
          }
        />
      ) : null}
      {confirm ? (
        <ConfirmDialog
          open
          onOpenChange={(o) => !o && setConfirm(null)}
          title={`${CONFIRM[confirm.action].title}「${nameOf(confirm.row)}」？`}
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
