import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { ForeignSessionMode } from '@/types/panel-pools'
import { toast } from 'sonner'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { updateSchedulerPool } from '@/features/pools/api'
import {
  SCHEDULER_POOLS_KEY,
  schedulerPoolsQueryOptions,
} from '@/features/pools/queries'
import { Segmented } from './fields'
import { FOREIGN_SESSION_MODES, FOREIGN_SESSION_PATH } from './registry'
import { useSettings } from './settings-context'
import { serverValue } from './settings-model'

function modeLabel(mode: unknown) {
  return FOREIGN_SESSION_MODES.find(([key]) => key === mode)?.[1] ?? '未读取'
}

type PoolEdit = { id: string; mode: ForeignSessionMode | null }

export function ForeignSessionPools() {
  const store = useSettings()
  const client = useQueryClient()
  const query = useQuery(schedulerPoolsQueryOptions())
  const pools = query.data?.filter(
    (pool) =>
      pool.provider_scope === 'anthropic' || pool.provider_scope === 'mixed'
  )
  const [edit, setEdit] = useState<PoolEdit | null>(null)
  const selected = pools?.find((pool) => pool.id === edit?.id)
  // 分组池独立保存，恢复继承时跟随已保存的全局值。
  const globalMode = serverValue(store.docs, store.scope, FOREIGN_SESSION_PATH)
  const save = useMutation({
    mutationFn: ({ id, mode }: PoolEdit) =>
      updateSchedulerPool(id, { reject_foreign_session: mode }),
    onSuccess: async () => {
      await client.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY })
      setEdit(null)
      toast.success('已保存该分组池的外来会话策略')
    },
    onError: (error) => toast.error(error.message),
  })

  return (
    <div className='set-slot py-3'>
      <p className='set-label'>分组池策略</p>
      <p className='set-hint'>
        仅检查发往 Claude
        订阅账号的请求。分组池可单独配置，跨池回落时采用入口池和实际池中较严格的策略。
      </p>
      <div className='mt-2 rounded-lg border px-3'>
        {query.isPending ? (
          <p className='set-hint py-2'>正在读取分组池…</p>
        ) : null}
        {query.isError ? (
          <p className='set-error' role='alert'>
            读取分组池失败。
            <button
              type='button'
              className='underline'
              onClick={() => void query.refetch()}
            >
              重试
            </button>
          </p>
        ) : null}
        {pools?.length === 0 ? (
          <p className='set-hint py-2'>暂无 Anthropic 或混合分组池。</p>
        ) : null}
        {pools?.map((pool) => (
          <div className='set-row' key={pool.id}>
            <div className='set-row-text'>
              <p className='set-label break-all'>
                {pool.name}
                {pool.enabled ? '' : '（已停用）'}
              </p>
              <p className='set-hint'>
                {pool.reject_foreign_session == null
                  ? `继承全局 · ${modeLabel(globalMode)}`
                  : `本池指定 · ${modeLabel(pool.reject_foreign_session)}`}
              </p>
            </div>
            <button
              type='button'
              className='text-sm underline underline-offset-4'
              aria-label={`配置 ${pool.name} 的外来会话策略`}
              disabled={store.saving || save.isPending || query.isError}
              onClick={() =>
                setEdit({
                  id: pool.id,
                  mode: pool.reject_foreign_session ?? null,
                })
              }
            >
              配置
            </button>
          </div>
        ))}
        {edit && selected ? (
          <ConfirmDialog
            open
            className='set-ed'
            title={`${selected.name} · 外来会话`}
            desc={`仅保存本池。继承全局时使用已保存的策略（${modeLabel(globalMode)}），不包含当前草稿。`}
            confirmText='保存本池'
            disabled={
              query.isError ||
              edit.mode === (selected.reject_foreign_session ?? null)
            }
            isLoading={save.isPending}
            onOpenChange={(open) => {
              if (!open) setEdit(null)
            }}
            handleConfirm={() => save.mutate(edit)}
          >
            <Segmented<ForeignSessionMode | null>
              label='分组池策略'
              options={[[null, '继承全局'], ...FOREIGN_SESSION_MODES]}
              value={edit.mode}
              disabled={save.isPending}
              onChange={(mode) => setEdit({ ...edit, mode })}
            />
            {(edit.mode ?? globalMode) === 'enforce' ? (
              <p className='set-hint' data-tone='warn'>
                携带未验证历史的请求会被拒绝，包括尚未登记的旧会话。
              </p>
            ) : null}
          </ConfirmDialog>
        ) : null}
      </div>
      <div className='mt-4 space-y-1.5 text-sm'>
        <p className='set-label'>判定说明</p>
        <div className='space-y-1.5 text-muted-foreground'>
          <p>
            观察或拒绝模式下，普通新会话在无历史的首轮成功后登记。助手回复、工具结果或思考块都算历史。
          </p>
          <p>
            开启前的会话不会从旧日志补登记。观察放行也不会让未验证的历史自动获得信任，因此同一会话可能多次被标记。
          </p>
          <p>
            已验证的 Claude Code
            子代理可沿用同一用户已登记的父会话。若主会话在其他平台，携带历史的子代理也可能被标记或拒绝。
          </p>
          <p>
            在请求详情的「会话信息」中查看标记。历史未验证只表示未匹配到信任记录，无法据此确认来源。
          </p>
        </div>
      </div>
    </div>
  )
}
