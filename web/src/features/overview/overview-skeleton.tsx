import { Card, CardContent } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { SectionSkeleton } from '@/components/page-skeletons'

/**
 * 总览页首屏骨架。与实际结构对应：hero（gauge + 健康条/图例 + 主机列）→
 * 号池额度 → KPI 行 → 服务质量 / 模型家族面板 → 错误集合，避免灰条跳内容。
 */
export function OverviewSkeleton() {
  return (
    <div className='space-y-3'>
      <Card className='shadow-none'>
        <CardContent className='flex flex-wrap items-center gap-6 pt-6'>
          <Skeleton className='size-[92px] shrink-0 rounded-full' />
          <div className='flex-1 space-y-2'>
            <Skeleton className='h-2.5 w-full max-w-md rounded-full' />
            <Skeleton className='h-4 w-56' />
            <Skeleton className='h-5 w-72' />
          </div>
          <div className='flex w-full flex-col gap-2 sm:w-[220px]'>
            <Skeleton className='h-3 w-full' />
            <Skeleton className='h-3 w-full' />
            <Skeleton className='h-3 w-full' />
          </div>
        </CardContent>
      </Card>
      <Card className='gap-0 overflow-hidden py-0 shadow-none'>
        <div className='flex min-h-11 items-center gap-2 border-b px-4 py-2'>
          <Skeleton className='h-4 w-16' />
          <Skeleton className='h-3 w-40' />
        </div>
        <div className='grid gap-px bg-border/60 sm:grid-cols-3'>
          {Array.from({ length: 3 }).map((_, i) => (
            <div key={i} className='space-y-2 bg-card px-4 py-3'>
              <Skeleton className='h-3.5 w-16' />
              <Skeleton className='h-6 w-24' />
              <Skeleton className='h-9 w-full' />
            </div>
          ))}
        </div>
      </Card>
      <div className='grid grid-cols-2 gap-3 lg:grid-cols-4'>
        {Array.from({ length: 4 }).map((_, i) => (
          <Skeleton key={i} className='h-[86px] rounded-xl' />
        ))}
      </div>
      <Skeleton className='h-[210px] rounded-xl' />
      <Skeleton className='h-[220px] rounded-xl' />
      <SectionSkeleton titleWidth='w-24' showDescription={false} rows={2} />
    </div>
  )
}
