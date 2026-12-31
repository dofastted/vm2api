import { createFileRoute } from '@tanstack/react-router'
import { CragPreviewPage } from '@/features/billing/crag-preview'

export const Route = createFileRoute('/crag-preview')({
  component: CragPreviewPage,
})
