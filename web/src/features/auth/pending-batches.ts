import { useCodexBatch } from '@/features/import/codex-batch-store'
import { useSiwcBatch } from '@/features/import/siwc-batch-store'
import { hasPendingLogin } from './pending-login'

export function hasPendingBatches() {
  const pending = ({
    status,
    wasComplete,
  }: {
    status: string
    wasComplete?: boolean
  }) => !wasComplete && (status === 'running' || status === 'waiting')
  const siwc = useSiwcBatch.getState()
  return (
    hasPendingLogin() ||
    useCodexBatch.getState().rows.some(pending) ||
    siwc.newRows.some(pending) ||
    Object.values(siwc.existingRows).some(
      (row) =>
        !row.done &&
        !row.wasComplete &&
        (row.busy ||
          row.recovery === 'check' ||
          (!row.error && !row.recovery && (row.waiting || !!row.link)))
    )
  )
}
