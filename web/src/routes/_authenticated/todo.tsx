import { createFileRoute, Navigate } from '@tanstack/react-router'
import { useIsMobile } from '@/hooks/use-mobile'
import { TodoPage } from '@/features/mobile/todo-page'
import { vmsListQueryOptions } from '@/features/vm/queries'

function TodoRoute() {
  if (!useIsMobile()) return <Navigate to='/vm' replace />
  return <TodoPage />
}

export const Route = createFileRoute('/_authenticated/todo')({
  loader: ({ context }) => {
    void context.queryClient
      .ensureQueryData(vmsListQueryOptions())
      .catch(() => undefined)
  },
  component: TodoRoute,
})
