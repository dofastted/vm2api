import { createFileRoute } from '@tanstack/react-router'
import { VmDetailPage } from '@/features/vm/detail-page'
import { vmQueryOptions } from '@/features/vm/queries'

export const Route = createFileRoute('/_authenticated/vm/$id')({
  loader: ({ context, params }) => {
    void context.queryClient
      .ensureQueryData(vmQueryOptions(params.id))
      .catch(() => undefined)
  },
  component: VmDetailPage,
})
