import { Skeleton } from '@/components/ui/skeleton'

export function VmListSkeleton() {
  return (
    <div
      aria-busy='true'
      role='status'
      className='space-y-3 motion-reduce:[&>*]:animate-none'
    >
      <span className='sr-only'>正在加载槽位…</span>
      <Skeleton className='h-40 rounded-xl' />
      <Skeleton className='h-12 rounded-lg' />
      {Array.from({ length: 5 }, (_, i) => (
        <Skeleton key={i} className='h-44 rounded-xl lg:h-16' />
      ))}
    </div>
  )
}
