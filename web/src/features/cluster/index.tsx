import { useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import type { ClusterLocalStatus } from '@/types/panel-cluster'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtUsd } from '@/lib/format'
import { cn } from '@/lib/utils'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { PageHeader } from '@/components/page-header'
import { QueryGate, errorMessage } from '@/components/query-gate'
import { meQueryOptions } from '@/features/auth/queries'
import { ClusterSkeleton } from '@/features/cluster/cluster-skeleton'
import {
  localDetailRows,
  localDetailSummary,
} from '@/features/cluster/connection-rows'
import {
  filterMachinesByCreator,
  vpsCreatorKey,
  vpsCreatorOptions,
} from '@/features/cluster/creator-filter'
import { JoinVpsDialog } from '@/features/cluster/join-dialog'
import {
  ClusterPlusIcon,
  MachineDetail,
} from '@/features/cluster/machine-detail'
import { MachineTable } from '@/features/cluster/machine-table'
import { MigrateSlotDialog } from '@/features/cluster/migrate-slot-dialog'
import {
  buildMachines,
  clusterSummary,
  type ClusterMachine,
} from '@/features/cluster/model'
import {
  CLUSTER_LOCAL_KEY,
  CLUSTER_NODES_KEY,
  clusterLocalQueryOptions,
  clusterNodesQueryOptions,
} from '@/features/cluster/queries'
import { SshPanel, type SshPanelTab } from '@/features/cluster/ssh-panel'
import { vmPoolsQueryOptions } from '@/features/keys/vm-pools-card'
import { FilterCombobox } from '@/features/logs/filters/filter-combobox'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { CreateVmDialog } from '@/features/vm/create-vm-dialog'

const SELECTED_KEY = 'vm2api.cluster.machine'

function readSelected(): string {
  try {
    return localStorage.getItem(SELECTED_KEY) || 'local'
  } catch {
    return 'local'
  }
}

function MiniStat({
  label,
  value,
  hint,
  tone,
  wrapHint = false,
}: {
  label: string
  value: string
  hint?: React.ReactNode
  tone?: 'caution' | 'bad'
  wrapHint?: boolean
}) {
  return (
    <Card
      className={cn(
        'gap-0 px-4 py-3 shadow-none',
        tone === 'caution' &&
          'border-l-2 border-l-[color:var(--status-caution)]',
        tone === 'bad' && 'border-l-2 border-l-[color:var(--status-bad)]'
      )}
    >
      <div className='text-xs text-muted-foreground'>{label}</div>
      <div className='field-metric mt-1 text-[22px] leading-tight font-semibold'>
        {value}
      </div>
      {hint ? (
        <div
          className={cn(
            'mt-0.5 text-[11.5px] text-muted-foreground/90',
            wrapHint ? 'break-words' : 'break-words md:truncate'
          )}
        >
          {hint}
        </div>
      ) : null}
    </Card>
  )
}

function checkedTime(iso: string | null | undefined): string | null {
  const t = iso ? Date.parse(iso) : NaN
  if (!Number.isFinite(t)) return null
  return `${new Date(t).toLocaleTimeString('zh-CN', { hour: '2-digit', minute: '2-digit', hour12: false })} 测得`
}

export function ClusterPage() {
  const qc = useQueryClient()
  const dash = useQuery(dashboardQueryOptions())
  const me = useQuery(meQueryOptions())
  const canManage = me.data?.role === 'admin'
  const creatorAccount = canManage ? me.data?.user : undefined
  const cluster = useQuery(clusterNodesQueryOptions('adaptive', creatorAccount))
  const localLink = useQuery(clusterLocalQueryOptions())
  // `/api/panel/vm-pools` 仅 admin 可访问；super 角色不发起请求、不等待、不重试（P2①）。
  const pools = useQuery({
    ...vmPoolsQueryOptions(),
    enabled: canManage,
    retry: false,
  })
  const apiNodes = useMemo(() => cluster.data || [], [cluster.data])
  const dashVms = useMemo(() => (dash.data?.vms || []) as Vm[], [dash.data])
  const dashReady = !!dash.data && !dash.data.error && !dash.error
  const hostName =
    typeof window === 'undefined' ? 'local' : window.location.hostname

  const machines = useMemo(
    () =>
      buildMachines({
        hostname: hostName,
        vms: dashVms,
        nodes: apiNodes,
        host: dashReady ? dash.data?.host : undefined,
        status: localLink.data,
        available: dashReady,
      }),
    [apiNodes, dash.data?.host, dashReady, dashVms, hostName, localLink.data]
  )
  const summary = clusterSummary(machines)
  const [creatorFilter, setCreatorFilter] = useState<{
    account: string
    key: string
  }>()
  const creatorKey =
    creatorFilter?.account === creatorAccount ? creatorFilter?.key : undefined
  const visibleMachines = useMemo(
    () => filterMachinesByCreator(machines, creatorKey),
    [machines, creatorKey]
  )
  const creatorOptions = useMemo(
    () => (creatorAccount ? vpsCreatorOptions(machines) : []),
    [creatorAccount, machines]
  )
  const poolOf = useMemo(() => {
    const map = new Map<string, string>()
    for (const p of pools.data?.pools || []) {
      for (const id of p.vm_ids || []) map.set(id, p.name)
    }
    return map
  }, [pools.data])

  const [selected, setSelected] = useState(readSelected)
  const current: ClusterMachine | undefined =
    visibleMachines.find((m) => m.id === selected) || visibleMachines[0]
  const select = (id: string) => {
    setSelected(id)
    try {
      localStorage.setItem(SELECTED_KEY, id)
    } catch {
      // 无痕窗口等读写不了就只记在本页
    }
  }

  const [joinOpen, setJoinOpen] = useState(false)
  const [panel, setPanel] = useState<{ id: string; tab: SshPanelTab } | null>(
    null
  )
  const [dropTarget, setDropTarget] = useState<ClusterMachine | null>(null)
  const [moveVm, setMoveVm] = useState<Vm | null>(null)
  const [createOn, setCreateOn] = useState<ClusterMachine | null>(null)
  const panelNode = apiNodes.find((n) => n.id === panel?.id) || null

  const remove = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/cluster/nodes/${id}`, { method: 'DELETE' }),
    onSuccess: (_data, id) => {
      toast.success('已移除节点')
      setDropTarget(null)
      if (panel?.id === id) setPanel(null)
      qc.invalidateQueries({ queryKey: CLUSTER_NODES_KEY })
    },
    onError: (err) => toast.error(err.message),
  })
  const refreshLocal = useMutation({
    mutationFn: () =>
      api<ClusterLocalStatus>('/api/panel/cluster/local?refresh=1'),
    onSuccess: (data) => qc.setQueryData(CLUSTER_LOCAL_KEY, data),
    onError: (err) => toast.error(err.message),
  })

  // 只有主控有：节点的 SSH / 直连 / Docker / 指纹都在「连接设置」里，底下不再重复一份。
  const localDetails = {
    rows: localLink.data
      ? localDetailRows({
          status: localLink.data,
          host: dashReady ? dash.data?.host : undefined,
          nodes: apiNodes,
        })
      : null,
    summary: localLink.data ? localDetailSummary(localLink.data) : '',
    checkedAt: checkedTime(localLink.data?.checked_at),
    loading: localLink.isLoading && !localLink.data,
    error: localLink.error ? localLink.error.message : null,
  }

  const today = Number(
    dash.data?.billing?.today?.total_cost ??
      machines.reduce((sum, m) => sum + m.todayUsd, 0)
  )
  const total = dash.data?.billing?.total?.total_cost

  // 仅主首屏数据（dashboard）走整页骨架；远端节点、本机连接观测、账号池映射各自用局部占位，不拖慢首屏。
  const initialLoading = dash.isLoading && !dash.data
  const nodesLoading = cluster.isLoading && !cluster.data
  const poolsLoading = canManage && pools.isLoading && !pools.data

  return (
    <PageHeader
      title={VIEW_TITLES.cluster}
      extra={
        canManage ? (
          <Button onClick={() => setJoinOpen(true)}>
            <ClusterPlusIcon className='size-4' />
            接入 VPS
          </Button>
        ) : undefined
      }
    >
      <QueryGate
        loading={initialLoading}
        error={null}
        isPlaceholderData={cluster.isPlaceholderData}
        skeleton={<ClusterSkeleton />}
      >
        <div className='space-y-3'>
          {dash.error || dash.data?.error ? (
            <Alert variant='destructive'>
              <AlertTitle>本机指标加载失败</AlertTitle>
              <AlertDescription>
                {errorMessage(
                  dash.error || new Error(String(dash.data?.error))
                )}
              </AlertDescription>
            </Alert>
          ) : null}
          {cluster.error ? (
            <Alert variant='destructive'>
              <AlertTitle>节点列表加载失败</AlertTitle>
              <AlertDescription>{errorMessage(cluster.error)}</AlertDescription>
            </Alert>
          ) : null}

          <div className='grid grid-cols-2 gap-3 xl:grid-cols-4'>
            <MiniStat
              label='机器'
              value={String(summary.machines)}
              hint={
                summary.offline ? (
                  <span className='text-[color:var(--status-bad)]'>
                    {summary.offline} 台连不上
                  </span>
                ) : summary.online === summary.machines ? (
                  '全部在线'
                ) : (
                  `${summary.online} 台在线`
                )
              }
              tone={summary.offline ? 'bad' : undefined}
            />
            <MiniStat
              label='槽位'
              value={String(summary.slots)}
              hint={[
                `可用 ${summary.available}`,
                summary.unavailable ? `不可用 ${summary.unavailable}` : '',
              ]
                .filter(Boolean)
                .join(' · ')}
            />
            <MiniStat
              label='还能放'
              value={summary.fit == null ? '—' : `${summary.fit} 台`}
              hint={
                summary.fit == null
                  ? '内存读数还没到'
                  : summary.fitBy.length
                    ? `按 2G 槽算，${summary.fitBy.map((x) => `${x.name} ${x.fit}`).join(' · ')}`
                    : '按 2G 槽算，每台都满了'
              }
              tone={summary.fit === 0 ? 'caution' : undefined}
            />
            <MiniStat
              label='今日花费 · 北京时间'
              value={fmtUsd(today, 2)}
              wrapHint
              hint={
                total != null ? `保留日志合计 ${fmtUsd(total, 2)}` : undefined
              }
            />
          </div>

          <Card className='gap-0 overflow-hidden py-0 shadow-none'>
            <div className='flex min-h-11 flex-wrap items-center gap-2 border-b px-4 py-2'>
              <h3 className='text-[13px] font-semibold'>机器</h3>
              <span className='text-[11px] text-muted-foreground'>
                每 30 秒体检一次 · 点一行看这台的槽
              </span>
              {creatorAccount ? (
                <div className='w-full sm:ml-auto sm:w-48'>
                  <FilterCombobox
                    ariaLabel='按添加人筛选'
                    allLabel='全部添加人'
                    searchPlaceholder='搜索添加人…'
                    emptyLabel='没有匹配的添加人'
                    loading={cluster.isPending}
                    options={creatorOptions}
                    value={creatorKey}
                    onChange={(key) =>
                      setCreatorFilter(
                        key ? { account: creatorAccount, key } : undefined
                      )
                    }
                  />
                </div>
              ) : null}
            </div>
            {current ? (
              <MachineTable
                machines={visibleMachines}
                selectedId={current.id}
                onSelect={select}
                showCreator={!!creatorAccount}
              />
            ) : (
              <div
                role='status'
                className='px-4 py-6 text-sm text-muted-foreground'
              >
                没有匹配的 VPS
              </div>
            )}
            {nodesLoading ? (
              <div
                data-slot='cluster-nodes-skeleton'
                aria-busy='true'
                aria-label='正在加载远端节点'
                className='flex items-center gap-3 border-t border-border/40 px-4 py-2.5'
              >
                <Skeleton className='h-4 w-28' />
                <Skeleton className='h-4 w-20' />
                <Skeleton className='h-4 flex-1' />
              </div>
            ) : null}
          </Card>

          {current ? (
            <Card className='gap-0 overflow-hidden py-0 shadow-none'>
              <MachineDetail
                machines={visibleMachines}
                selectedId={current.id}
                onSelect={select}
                poolNameOf={(id) => poolOf.get(id) || null}
                poolsLoading={poolsLoading}
                canManage={canManage}
                localDetails={localDetails}
                localRefresh={{
                  pending: refreshLocal.isPending,
                  run: () => refreshLocal.mutate(),
                }}
                onOpenNode={(id, tab) => setPanel({ id, tab })}
                onRemove={setDropTarget}
                onCreate={setCreateOn}
                onMigrate={setMoveVm}
              />
            </Card>
          ) : null}
        </div>
      </QueryGate>

      <JoinVpsDialog
        open={joinOpen}
        onOpenChange={setJoinOpen}
        nodes={apiNodes}
        onJoined={(node) => {
          qc.invalidateQueries({ queryKey: CLUSTER_NODES_KEY })
          if (creatorKey && creatorKey !== vpsCreatorKey(node)) {
            setCreatorFilter(undefined)
          }
          select(node.id)
          setPanel({ id: node.id, tab: 'link' })
        }}
      />
      <SshPanel
        node={panelNode}
        nodes={apiNodes}
        tab={panel?.tab}
        vmCount={
          dashReady
            ? dashVms.filter((vm) => vm.node_id === panel?.id).length
            : null
        }
        onOpenChange={(open) => {
          if (!open) setPanel(null)
        }}
      />
      {canManage ? (
        <MigrateSlotDialog
          vm={moveVm}
          nodes={apiNodes}
          onClose={() => setMoveVm(null)}
        />
      ) : null}
      <CreateVmDialog
        open={!!createOn}
        onOpenChange={(open) => {
          if (!open) setCreateOn(null)
        }}
        nodeId={createOn?.role === 'remote' ? createOn.id : undefined}
      />
      <ConfirmDialog
        open={!!dropTarget}
        onOpenChange={(open) => {
          if (!open) setDropTarget(null)
        }}
        title='移除节点'
        desc={
          dropTarget
            ? `${dropTarget.name} · ${dropTarget.address}。断开 SSH、删除本地凭证与 Docker 桥；远端容器保持运行。`
            : ''
        }
        confirmText='移除节点'
        cancelBtnText='取消'
        destructive
        isLoading={remove.isPending}
        handleConfirm={() => {
          if (!dropTarget) return
          remove.mutate(dropTarget.id)
        }}
      />
    </PageHeader>
  )
}
