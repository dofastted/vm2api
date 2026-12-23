import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { GEMINI_MAINTENANCE_SECTION_ID } from '@/lib/gemini-recovery'
import { Button } from '@/components/ui/button'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { GEMINI_INVENTORY_KEY } from '@/features/import/gemini-operations'
import { GroupCard } from './fields'
import { GeminiInstallPane } from './gemini-install-pane'
import {
  geminiDaemonStatusQueryOptions,
  type GeminiDaemonShardView,
} from './queries'

function shardState(shard: GeminiDaemonShardView): {
  tone: 'ok' | 'warn' | 'bad'
  text: string
} {
  if (shard.fault_isolated) return { tone: 'bad', text: '出错，已停用' }
  if (shard.ready) return { tone: 'ok', text: '运行中' }
  return shard.alive
    ? { tone: 'warn', text: '启动中' }
    : { tone: 'bad', text: '已停止' }
}

type DaemonAction =
  { action: 'rebalance' } | { action: 'restart_shard'; shard_id: string }

/** 宿主进程的实际状态和直接执行的操作，不经过保存栏。 */
export function HostProcesses() {
  const qc = useQueryClient()
  const query = useQuery(geminiDaemonStatusQueryOptions())
  const [restarting, setRestarting] = useState<GeminiDaemonShardView | null>(
    null
  )
  const act = useMutation({
    mutationFn: (body: DaemonAction) =>
      api('/api/panel/gemini/daemon-action', {
        method: 'POST',
        body: JSON.stringify(body),
      }),
    onSuccess: (_data, body) => {
      toast.success(
        body.action === 'rebalance'
          ? '已重新分配账号'
          : `已重启 ${body.shard_id}`
      )
      setRestarting(null)
    },
    onError: (error: Error) => toast.error(error.message),
    onSettled: () =>
      Promise.all([
        qc.invalidateQueries({
          queryKey: geminiDaemonStatusQueryOptions().queryKey,
        }),
        qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
      ]),
  })
  const data = query.data
  const shards = data?.shards ?? []
  let summary = '正在读取…'
  if (query.error && !data) summary = `没有读到：${query.error.message}`
  else if (data && !data.available) {
    summary = data.host_message || '宿主没有连接，设置仍可保存，连上后生效。'
  } else if (data) {
    summary = `${shards.length} 个进程，管理 ${data.total_accounts ?? 0} 个账号`
  }
  return (
    <GroupCard title='进程'>
      <div className='set-row'>
        <div className='set-row-text'>
          <span className='set-label'>{summary}</span>
        </div>
        <div className='set-control'>
          {query.error && !data ? (
            <Button
              type='button'
              variant='outline'
              onClick={() => void query.refetch()}
            >
              重试
            </Button>
          ) : data?.available ? (
            <Button
              type='button'
              variant='outline'
              disabled={act.isPending}
              loading={act.isPending && act.variables.action === 'rebalance'}
              onClick={() => act.mutate({ action: 'rebalance' })}
            >
              重新分配账号
            </Button>
          ) : null}
        </div>
      </div>
      {shards.length ? (
        <ul className='set-list'>
          {shards.map((shard) => {
            const state = shardState(shard)
            return (
              <li key={shard.shard_id}>
                <div className='min-w-0'>
                  <span className='set-label'>{shard.shard_id}</span>
                  <p className='set-hint'>
                    {[
                      `账号 ${shard.account_count}/${shard.capacity}`,
                      shard.active_slots != null &&
                        `正在处理 ${shard.active_slots} 个请求`,
                      shard.circuit_open_accounts > 0 &&
                        `${shard.circuit_open_accounts} 个账号因连续失败暂停`,
                      shard.restart_count > 0 &&
                        `重启过 ${shard.restart_count} 次`,
                    ]
                      .filter(Boolean)
                      .join(' · ')}
                  </p>
                </div>
                <span className='set-list-end'>
                  <span className='set-status' data-tone={state.tone}>
                    {state.text}
                  </span>
                  {shard.kind === 'shard' ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='destructive-outline'
                      disabled={act.isPending}
                      onClick={() => setRestarting(shard)}
                    >
                      重启<span className='sr-only'> {shard.shard_id}</span>
                    </Button>
                  ) : null}
                </span>
              </li>
            )
          })}
        </ul>
      ) : null}
      <ConfirmDialog
        open={restarting !== null}
        onOpenChange={(open) => !open && setRestarting(null)}
        className='set-ed'
        title={`重启 ${restarting?.shard_id ?? ''}？`}
        desc={`这个进程上的 ${restarting?.account_count ?? 0} 个账号会暂时不可用，正在处理的请求会中断。`}
        confirmText='重启进程'
        destructive
        isLoading={act.isPending}
        handleConfirm={() =>
          restarting &&
          act.mutate({ action: 'restart_shard', shard_id: restarting.shard_id })
        }
      />
    </GroupCard>
  )
}

export function HostMaintenance() {
  // 其他页面的「诊断与维护」链接带着锚点进来，内容加载好后再滚过去。
  useEffect(() => {
    if (!window.location.hash.endsWith(`#${GEMINI_MAINTENANCE_SECTION_ID}`)) {
      return
    }
    document
      .getElementById(GEMINI_MAINTENANCE_SECTION_ID)
      ?.scrollIntoView({ block: 'start' })
  }, [])
  return <GeminiInstallPane />
}
