import { useCodexBatch } from '@/features/import/codex-batch-store'
import { useSiwcBatch } from '@/features/import/siwc-batch-store'

export function hasPendingBatches() {
  const pending = ({ status }: { status: string }) =>
    status === 'running' || status === 'waiting'
  const siwc = useSiwcBatch.getState()
  return (
    useCodexBatch.getState().rows.some(pending) ||
    siwc.newRows.some(pending) ||
    Object.values(siwc.existingRows).some(
      (row) => row.busy || (row.link && !row.done)
    )
  )
}
