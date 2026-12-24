import { lazy, Suspense } from 'react'
import { createFileRoute, Navigate } from '@tanstack/react-router'
import { useIsMobile } from '@/hooks/use-mobile'
import { VmListSkeleton } from '@/features/vm/list-skeleton'
import { vmsListQueryOptions } from '@/features/vm/queries'

const TodoPage = lazy(() =>
  import('@/features/mobile/todo-page').then((m) => ({ default: m.TodoPage }))
)

/** 待办只有手机版；电脑上打开这个地址去虚拟机列表，要处理的都在那里。 */
function TodoRoute() {
  if (!useIsMobile()) return <Navigate to='/vm' replace />
  return (
    <Suspense
      fallback={
        <div className='p-4'>
          <VmListSkeleton />
        </div>
      }
    >
      <TodoPage />
    </Suspense>
  )
}

export const Route = createFileRoute('/_authenticated/todo')({
  loader: ({ context }) => {
    void context.queryClient
      .ensureQueryData(vmsListQueryOptions())
      .catch(() => undefined)
  },
  component: TodoRoute,
})
