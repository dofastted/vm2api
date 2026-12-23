import { useEffect } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { routingQueryOptions, updatePanelRouting } from './queries'
import { SCOPE_LABELS, type VendorId } from './registry'
import {
  capacityTable,
  type CapacityStats,
  type Obj,
  type SavedPart,
  type ServerDocs,
} from './settings-model'

/** 应用后账号的实际情况；有一项没做成就要说出来。 */
export function applySummary(
  vendor: VendorId,
  stats: CapacityStats
): { ok: boolean; text: string } {
  const problems = [
    stats.failed > 0 && `${stats.failed} 个没有更新`,
    stats.gemini_synced === false && '本地宿主还在用原来的容量',
  ].filter(Boolean)
  const done = [
    `更新了 ${stats.updated} 个 ${SCOPE_LABELS[vendor]} 账号`,
    stats.skipped > 0 && `${stats.skipped} 个单独改过的保持不变`,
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
      if (!stats) throw new Error('接口没有返回更新了多少账号')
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
        [
          ['panel', 'vms'],
          ['panel', 'vm'],
          ['panel', 'gemini-environments'],
          ['panel', 'gemini-stats'],
          routingQueryOptions().queryKey,
        ].map((queryKey) => qc.invalidateQueries({ queryKey }))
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
          ? `应用到现有 ${label} 账号？`
          : `应用到现有 ${count} 个 ${label} 账号？`
      }
      desc='新账号会直接使用新容量。单独改过的账号保持不变。'
      cancelBtnText='只用于新账号'
      confirmText={apply.error ? '重试' : '应用到现有账号'}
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
