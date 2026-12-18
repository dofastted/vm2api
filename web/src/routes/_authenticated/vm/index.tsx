import { createFileRoute } from '@tanstack/react-router'
import { VmListPage } from '@/features/vm/list-page'
import { vmsListQueryOptions } from '@/features/vm/queries'

export const Route = createFileRoute('/_authenticated/vm/')({
  loader: ({ context }) => {
    void context.queryClient
      .ensureQueryData(vmsListQueryOptions())
      .catch(() => undefined)
  },
  component: VmListPage,
})
