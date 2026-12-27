import { useEffect } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  ACCOUNT_KEYS,
  routingQueryOptions,
  updatePanelRouting,
} from './queries'
import { SCOPE_LABELS, type VendorId } from './registry'
import {
  capacityTable,
  type CapacityStats,
  type Obj,
  type SavedPart,
  type ServerDocs,
} from './settings-model'

/** 保存时账号已经改用新上限；这里说同步还会影响什么，各家不同。 */
const SYNC_NOTE: Record<VendorId, string> = {
  anthropic: '同步后内核配置也会更新，重载后生效',
  openai: '同步更新账号记录和已注册账号的内核上限',
  google: '同步后内核也会更新',
}

/** 同步后账号的实际情况；有一项没做成就要说出来。 */
export function applySummary(
  vendor: VendorId,
  stats: CapacityStats
): { ok: boolean; text: string } {
  const problems = [
    stats.failed > 0 && `${stats.failed} 个没有同步`,
    stats.gemini_synced === false && '本地宿主没有同步',
    stats.ws_warm_status &&
      stats.ws_warm_status !== 'applied' &&
      '共享内核未确认账号预热上限，请检查版本和运行状态后重试',
  ].filter(Boolean)
  const done = [
    `已同步 ${stats.updated} 个 ${SCOPE_LABELS[vendor]} 账号`,
    stats.skipped > 0 && `${stats.skipped} 个单独改过的保留自己的上限`,
    ...problems,
  ].filter(Boolean)
  return { ok: !problems.length, text: `${done.join('，')}。` }
}

export function CapacityApply({
  vendor,
  docs,
  preview,
  onClose,
}: {
  vendor: VendorId
  docs: ServerDocs
  /** 保存容量时的回执，里面有会影响多少账号。 */
  preview: SavedPart | undefined
  onClose: () => void
}) {
  const qc = useQueryClient()
  const count = preview?.receipt.capacity_stats?.updated
  // 没有跟随默认值的账号，就没有什么要问的。
  const nothing = count === 0
  useEffect(() => {
    if (nothing) onClose()
  }, [nothing, onClose])
  const apply = useMutation({
    mutationFn: async () => {
      const { capacity_stats: stats, ...doc } = await updatePanelRouting({
        capacity_action: 'apply',
        capacity_vendor: vendor,
        expected_defaults: capacityTable(docs, vendor),
      })
      qc.setQueryData<Obj>(routingQueryOptions().queryKey, (old) => ({
        ...old,
        ...doc,
      }))
      if (!stats) throw new Error('接口没有返回同步了多少账号')
      const summary = applySummary(vendor, stats)
      if (!summary.ok) throw new Error(summary.text)
      return summary.text
    },
    onSuccess: (text) => {
      toast.success(text)
      onClose()
    },
    onSettled: () =>
      Promise.all(
        [...ACCOUNT_KEYS, routingQueryOptions().queryKey].map((queryKey) =>
          qc.invalidateQueries({ queryKey })
        )
      ),
  })
  const label = SCOPE_LABELS[vendor]
  return (
    <ConfirmDialog
      open={!nothing}
      onOpenChange={(open) => !open && onClose()}
      className='set-ed'
      title={
        count === undefined
          ? `同步到现有 ${label} 账号？`
          : `同步到现有 ${count} 个 ${label} 账号？`
      }
      desc={`跟随默认值的账号已改用新上限，${SYNC_NOTE[vendor]}。单独改过的账号保留自己的上限。`}
      cancelBtnText='先不同步'
      confirmText={apply.error ? '重试' : '立即同步'}
      isLoading={apply.isPending}
      handleConfirm={() => apply.mutate()}
    >
      {apply.error ? (
        <p role='alert' className='set-error'>
          {apply.error.message}
        </p>
      ) : null}
    </ConfirmDialog>
  )
}
