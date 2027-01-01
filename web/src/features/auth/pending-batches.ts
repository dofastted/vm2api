import { useCodexBatch } from '@/features/import/codex-batch-store'
import { useSiwcBatch } from '@/features/import/siwc-batch-store'

export function hasPendingBatches() {
  const pending = ({
    status,
    wasComplete,
  }: {
    status: string
    wasComplete?: boolean
  }) =>
    !wasComplete &&
    (status === 'running' || status === 'waiting' || status === 'failed')
  const siwc = useSiwcBatch.getState()
  return (
    useCodexBatch.getState().rows.some(pending) ||
    siwc.newRows.some(pending) ||
    Object.values(siwc.existingRows).some(
      (row) => !row.done && !row.wasComplete
    )
  )
}
