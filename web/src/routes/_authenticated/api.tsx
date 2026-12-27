import { createFileRoute } from '@tanstack/react-router'
import { ApiChannelsPage } from '@/features/api-endpoints'

export const Route = createFileRoute('/_authenticated/api')({
  component: ApiChannelsPage,
})
