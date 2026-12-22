import { Skeleton } from '@/components/ui/skeleton'

/** 对应：平台分段 → 三段态势 → 工具栏 → 一组槽位。 */
export function VmListSkeleton() {
  return (
    <div>
      <div className='ve-tabs'>
        {Array.from({ length: 4 }, (_, i) => (
          <Skeleton key={i} className='h-16' />
        ))}
      </div>
      <div className='ve-pos'>
        {Array.from({ length: 3 }, (_, i) => (
          <section key={i}>
            <Skeleton className='h-36' />
          </section>
        ))}
      </div>
      <div className='ve-tool'>
        <Skeleton className='h-8 w-64' />
        <Skeleton className='h-8 w-44' />
        <Skeleton className='ms-auto h-8 w-24' />
      </div>
      <Skeleton className='h-[420px] rounded-[14px]' />
    </div>
  )
}
