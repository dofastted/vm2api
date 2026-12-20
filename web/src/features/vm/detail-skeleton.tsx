import { Skeleton } from '@/components/ui/skeleton'

export function VmDetailSkeleton() {
  return (
    <div className='space-y-5' aria-busy='true' aria-label='正在加载实例详情'>
      <div className='flex flex-wrap items-center justify-between gap-4'>
        <div className='flex items-center gap-4'>
          <Skeleton className='size-12 rounded-xl' />
          <div className='space-y-2'>
            <div className='flex items-center gap-2'>
              <Skeleton className='h-7 w-40' />
              <Skeleton className='h-6 w-20 rounded-md' />
            </div>
            <Skeleton className='h-4 w-56' />
          </div>
        </div>
        <div className='flex flex-wrap gap-2'>
          <Skeleton className='h-9 w-24 rounded-md' />
          <Skeleton className='h-9 w-24 rounded-md' />
          <Skeleton className='h-9 w-24 rounded-md' />
        </div>
      </div>

      <div className='grid grid-cols-1 gap-4 lg:grid-cols-[minmax(0,1fr)_minmax(0,1.18fr)]'>
        <div className='space-y-4 rounded-xl border bg-card p-5'>
          <Skeleton className='h-5 w-24' />
          <div className='grid grid-cols-2 gap-4 py-2'>
            <div className='flex flex-col items-center gap-2'>
              <Skeleton className='size-28 rounded-full sm:size-32' />
              <Skeleton className='h-4 w-20' />
            </div>
            <div className='flex flex-col items-center gap-2'>
              <Skeleton className='size-28 rounded-full sm:size-32' />
              <Skeleton className='h-4 w-20' />
            </div>
          </div>
          <Skeleton className='h-4 w-full' />
        </div>
        <div className='space-y-4 rounded-xl border bg-card p-5'>
          <Skeleton className='h-5 w-28' />
          <div className='grid grid-cols-3 gap-3'>
            <Skeleton className='h-12 w-full' />
            <Skeleton className='h-12 w-full' />
            <Skeleton className='h-12 w-full' />
          </div>
          <Skeleton className='h-[116px] w-full rounded-lg' />
        </div>
      </div>

      <Skeleton className='h-10 w-80 rounded-md' />

      <div className='grid grid-cols-1 gap-4 lg:grid-cols-2'>
        <div className='space-y-3 rounded-xl border bg-card p-5'>
          <Skeleton className='h-5 w-24' />
          <Skeleton className='h-12 w-full' />
          <Skeleton className='h-12 w-full' />
          <Skeleton className='h-12 w-full' />
        </div>
        <div className='space-y-3 rounded-xl border bg-card p-5'>
          <Skeleton className='h-5 w-24' />
          <Skeleton className='h-12 w-full' />
          <Skeleton className='h-12 w-full' />
          <Skeleton className='h-12 w-full' />
        </div>
      </div>
    </div>
  )
}
