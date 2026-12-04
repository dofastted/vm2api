import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type {
  K8sApiCluster,
  K8sControlPlaneStatus,
  K8sSeatState,
} from '@/types/panel-cluster'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card } from '@/components/ui/card'
import {
  K8S_CLUSTERS_KEY,
  k8sClusterDetailQueryOptions,
} from '@/features/cluster/queries'

function statusLabel(status: K8sApiCluster['status']) {
  if (status === 'active') return '正常'
  if (status === 'draining') return '排空中'
  return '已撤销'
}

function seatLabel(state: K8sSeatState) {
  if (state === 'active') return '可接单'
  if (state === 'recovery_paused') return '恢复暂停'
  if (state === 'manual_paused') return '人工停用'
  return '基线不满足'
}

export function K8sClustersSection({
  clusters,
  controlPlane,
  canManage,
  onJoin,
}: {
  clusters: K8sApiCluster[]
  controlPlane: K8sControlPlaneStatus | null
  canManage: boolean
  onJoin: () => void
}) {
  const qc = useQueryClient()
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const detail = useQuery(
    k8sClusterDetailQueryOptions(selectedId, Boolean(selectedId))
  )

  const invalidate = () => {
    qc.invalidateQueries({ queryKey: K8S_CLUSTERS_KEY })
    if (selectedId) {
      qc.invalidateQueries({
        queryKey: ['panel', 'cluster', 'k8s', selectedId],
      })
    }
  }

  const runAction = useMutation({
    mutationFn: ({
      id,
      action,
      method = 'POST',
    }: {
      id: string
      action: string
      method?: string
    }) =>
      api(
        `/api/panel/cluster/k8s/${encodeURIComponent(id)}${action ? `/${action}` : ''}`,
        { method }
      ),
    onSuccess: (_data, vars) => {
      const msg =
        vars.action === 'health'
          ? '健康检查完成'
          : vars.action === 'preflight'
            ? '节点基线预检完成'
            : vars.action === 'drain'
              ? '已标记集群排空'
              : vars.action === 'revoke'
                ? '已撤销集群接入凭证'
                : '已移除 K8S 集群'
      toast.success(msg)
      if (!vars.action && selectedId === vars.id) setSelectedId(null)
      invalidate()
    },
    onError: (err) => toast.error(err.message),
  })

  if (!clusters.length && !controlPlane && !canManage) return null

  return (
    <Card className='gap-0 overflow-hidden py-0 shadow-none'>
      <div className='flex min-h-11 flex-wrap items-center justify-between gap-2 border-b px-4 py-2'>
        <div className='flex items-center gap-2'>
          <h3 className='text-[13px] font-semibold'>Kubernetes 集群</h3>
          <span className='text-[11px] text-muted-foreground'>
            本集群直连 · 外部集群经钉选 TLS Gate 单入口统一派发 CRAG / Gemini
          </span>
          {controlPlane ? (
            <Badge
              variant={controlPlane.ready ? 'secondary' : 'destructive'}
              className='text-[11px]'
            >
              单活围栏：
              {controlPlane.ready
                ? `活跃 #${controlPlane.fencing_epoch ?? 0}`
                : controlPlane.not_ready_reason || controlPlane.state}
            </Badge>
          ) : null}
        </div>
        {canManage ? (
          <Button size='sm' variant='outline' onClick={onJoin}>
            接入 K8S
          </Button>
        ) : null}
      </div>

      {!clusters.length ? (
        <div className='px-4 py-5 text-xs text-muted-foreground'>
          尚未接入 Kubernetes 集群。可接入当前控制面所在本集群，或通过
          kin-k8s-gate 接入外部多集群，与存量 SSH VPS 节点并行调度。
        </div>
      ) : (
        <div className='divide-y'>
          {clusters.map((cluster) => {
            const isSelected = selectedId === cluster.id
            const counts = cluster.counts || {
              crag_slots: 0,
              gemini_shards: 0,
              gemini_accounts: 0,
              unschedulable: 0,
            }
            return (
              <div key={cluster.id} className='px-4 py-3'>
                <div className='flex flex-wrap items-center justify-between gap-2'>
                  <button
                    type='button'
                    className='flex flex-wrap items-center gap-2 text-left'
                    onClick={() =>
                      setSelectedId(isSelected ? null : cluster.id)
                    }
                  >
                    <span className='text-sm font-medium'>{cluster.label}</span>
                    <span className='font-mono text-xs text-muted-foreground'>
                      {cluster.id}
                    </span>
                    <Badge variant='outline' className='text-[11px]'>
                      {cluster.mode === 'in_cluster'
                        ? '本集群直连'
                        : '外部 Gate'}
                    </Badge>
                    <Badge
                      variant={
                        cluster.status === 'active'
                          ? 'secondary'
                          : cluster.status === 'draining'
                            ? 'outline'
                            : 'destructive'
                      }
                      className='text-[11px]'
                    >
                      {statusLabel(cluster.status)}
                    </Badge>
                    <span className='text-xs text-muted-foreground'>
                      ns:{cluster.namespace}
                      {cluster.gate_address
                        ? ` · ${cluster.gate_address}:${cluster.gate_port || 7791}`
                        : ''}
                    </span>
                  </button>

                  <div className='flex flex-wrap items-center gap-1.5 text-xs'>
                    <span className='mr-2 text-muted-foreground'>
                      CRAG {counts.crag_slots} · Gemini 分片{' '}
                      {counts.gemini_shards} ({counts.gemini_accounts} 账号)
                      {counts.unschedulable > 0
                        ? ` · 暂停/受阻 ${counts.unschedulable}`
                        : ''}
                    </span>
                    {canManage ? (
                      <>
                        <Button
                          size='sm'
                          variant='ghost'
                          disabled={runAction.isPending}
                          onClick={() =>
                            runAction.mutate({
                              id: cluster.id,
                              action: 'health',
                            })
                          }
                        >
                          体检
                        </Button>
                        <Button
                          size='sm'
                          variant='ghost'
                          disabled={runAction.isPending}
                          onClick={() =>
                            runAction.mutate({
                              id: cluster.id,
                              action: 'preflight',
                            })
                          }
                        >
                          基线预检
                        </Button>
                        {cluster.status === 'active' ? (
                          <Button
                            size='sm'
                            variant='ghost'
                            disabled={runAction.isPending}
                            onClick={() =>
                              runAction.mutate({
                                id: cluster.id,
                                action: 'drain',
                              })
                            }
                          >
                            排空
                          </Button>
                        ) : null}
                        {cluster.status !== 'revoked' ? (
                          <Button
                            size='sm'
                            variant='ghost'
                            className='text-destructive'
                            disabled={runAction.isPending}
                            onClick={() =>
                              runAction.mutate({
                                id: cluster.id,
                                action: 'revoke',
                              })
                            }
                          >
                            撤销
                          </Button>
                        ) : (
                          <Button
                            size='sm'
                            variant='ghost'
                            className='text-destructive'
                            disabled={runAction.isPending}
                            onClick={() =>
                              runAction.mutate({
                                id: cluster.id,
                                action: '',
                                method: 'DELETE',
                              })
                            }
                          >
                            移除
                          </Button>
                        )}
                      </>
                    ) : null}
                  </div>
                </div>

                {cluster.health?.error ? (
                  <p className='mt-1 text-xs text-destructive'>
                    最近错误：{cluster.health.error}
                  </p>
                ) : cluster.health?.preflight ? (
                  <p className='mt-1 text-xs text-muted-foreground'>
                    D6 专用节点基线：
                    {cluster.health.preflight.ok
                      ? `已验证 ${cluster.health.preflight.verified_nodes?.length ?? 0} 台节点`
                      : `未通过（${cluster.health.preflight.unschedulable_reason || '无达标节点'}）`}
                  </p>
                ) : null}

                {isSelected && detail.data ? (
                  <div className='mt-3 space-y-2 rounded-md border bg-muted/20 p-3 text-xs'>
                    <div className='font-medium'>
                      受管工作负载（{detail.data.workloads.length}）
                    </div>
                    {detail.data.workloads.length ? (
                      <div className='space-y-1'>
                        {detail.data.workloads.map((w) => (
                          <div
                            key={w.id}
                            className='flex flex-wrap items-center justify-between gap-2 font-mono'
                          >
                            <span>
                              {w.id} (
                              {w.kind === 'crag_slot'
                                ? 'CRAG 槽'
                                : 'Gemini 分片'}
                              )
                            </span>
                            <span>
                              {seatLabel(w.seat_state)}
                              {w.seat_pause_reason
                                ? ` · ${w.seat_pause_reason}`
                                : ''}
                              {w.active_node_name
                                ? ` · node:${w.active_node_name}`
                                : ''}
                            </span>
                          </div>
                        ))}
                      </div>
                    ) : (
                      <div className='text-muted-foreground'>暂无工作负载</div>
                    )}
                    {detail.data.gemini_accounts.length ? (
                      <>
                        <div className='pt-1 font-medium'>
                          Gemini 分片账号（{detail.data.gemini_accounts.length}
                          ）
                        </div>
                        <div className='space-y-1'>
                          {detail.data.gemini_accounts.map((acc) => (
                            <div
                              key={acc.id}
                              className='flex flex-wrap items-center justify-between gap-2 font-mono'
                            >
                              <span>{acc.id}</span>
                              <span>
                                {seatLabel(acc.seat_state)}
                                {acc.seat_pause_reason
                                  ? ` · ${acc.seat_pause_reason}`
                                  : ''}
                              </span>
                            </div>
                          ))}
                        </div>
                      </>
                    ) : null}
                  </div>
                ) : null}
              </div>
            )
          })}
        </div>
      )}
    </Card>
  )
}
