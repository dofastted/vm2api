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
          <div className='min-w-0 flex-1 space-y-2.5'>
            <Skeleton className='h-2.5 w-full max-w-md rounded-full' />
            <Skeleton className='h-5 w-40' />
            <div className='flex flex-wrap items-center gap-2'>
              <Skeleton className='h-[23px] w-40' />
              <Skeleton className='h-[23px] w-[148px]' />
              <Skeleton className='h-[23px] w-[148px]' />
            </div>
            <Skeleton className='h-[31px] w-32 rounded-full' />
          </div>
          <div className='flex w-full shrink-0 flex-col gap-2 border-t pt-3 sm:w-[220px] sm:border-t-0 sm:border-l sm:pt-0 sm:pl-5'>
            <Skeleton className='h-[17px] w-full' />
            <Skeleton className='h-[17px] w-full' />
            <Skeleton className='h-[17px] w-full' />
          </div>
        </CardContent>
      </Card>
      <Card className='gap-0 overflow-hidden py-0 shadow-none'>
        <div className='flex min-h-11 items-center gap-2 border-b px-4 py-2'>
          <Skeleton className='h-4 w-16' />
          <Skeleton className='h-3 w-40' />
        </div>
        <div className='grid gap-px bg-border/60 sm:grid-cols-3'>
          {Array.from({ length: 3 }, (_, i) => (
            <div key={i} className='bg-card px-4 py-3'>
              <Skeleton className='h-[17px] w-16' />
              <Skeleton className='mt-0.5 h-[25px] w-24' />
              {i < 2 ? (
                <>
                  <Skeleton className='mt-0.5 h-4 w-32' />
                  <Skeleton className='mt-2 h-9 w-full' />
                </>
              ) : (
                <Skeleton className='mt-0.5 h-4 w-24' />
              )}
            </div>
          ))}
        </div>
      </Card>
      <div className='grid grid-cols-2 gap-3 lg:grid-cols-4'>
        {Array.from({ length: 4 }, (_, i) => (
          <Card key={i} className='gap-0 py-0 shadow-none'>
            <CardContent className='flex h-full items-center gap-3 px-4 py-3.5'>
              <Skeleton className='hidden size-9 shrink-0 rounded-lg sm:block' />
              <div className='min-w-0 flex-1'>
                <Skeleton className='h-4 w-20' />
                <Skeleton className='mt-0.5 h-[30px] w-16' />
                <Skeleton className='mt-0.5 h-[15px] w-24' />
              </div>
              <Skeleton className='size-11 shrink-0 rounded-full' />
            </CardContent>
          </Card>
        ))}
      </div>
      <Card className='gap-0 overflow-hidden py-0 shadow-none'>
        <div className='flex min-h-11 items-center gap-2 border-b px-4 py-2'>
          <Skeleton className='h-4 w-16' />
          <Skeleton className='h-3 w-12' />
        </div>
        <div className='grid grid-cols-2 gap-px bg-border/60 xl:grid-cols-5'>
          {Array.from({ length: 10 }, (_, i) => (
            <div key={i} className='bg-card px-4 py-3'>
              <Skeleton className='h-[17px] w-14' />
              <Skeleton className='mt-0.5 h-[25px] w-16' />
              <Skeleton className='mt-0.5 h-4 w-24' />
            </div>
          ))}
        </div>
      </Card>
      <Card className='gap-0 overflow-hidden py-0 shadow-none'>
        <div className='flex min-h-11 items-center gap-2 border-b px-4 py-2'>
          <Skeleton className='h-4 w-16' />
          <Skeleton className='h-3 w-12' />
        </div>
        <div className='flex h-8 items-center bg-muted/30 px-4'>
          <Skeleton className='h-3 w-24' />
        </div>
        {Array.from({ length: 4 }, (_, i) => (
          <div
            key={i}
            className='flex h-9 items-center justify-between border-t px-4'
          >
            <Skeleton className='h-3.5 w-14' />
            <Skeleton className='h-3.5 w-36' />
          </div>
        ))}
      </Card>
      <SectionSkeleton titleWidth='w-24' showDescription={false} rows={2} />
    </div>
  )
}
