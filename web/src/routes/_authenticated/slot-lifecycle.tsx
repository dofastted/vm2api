import { createFileRoute } from '@tanstack/react-router'
import { SlotLifecyclePage } from '@/features/slot-lifecycle'

export const Route = createFileRoute('/_authenticated/slot-lifecycle')({
  component: SlotLifecyclePage,
})
