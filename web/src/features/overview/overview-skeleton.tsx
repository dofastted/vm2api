import { Card, CardContent } from '@/components/ui/card'
import { HERO_HOST_COL_CLASS } from '@/features/overview/host-column'
import { PanelCard } from '@/features/overview/panel-card'

function Sk({ className }: { className: string }) {
  return <div className={`rounded-md bg-accent ${className}`} />
}

const repeat = <T,>(n: number, fn: (i: number) => T) =>
  Array.from({ length: n }, (_, i) => fn(i))

/**
 * 总览页首屏骨架。与实际结构对应：hero（gauge + 健康条/图例 + 主机列）→
 * 号池额度 → KPI 行 → 服务质量 / 模型家族面板 → 错误集合，避免灰条跳内容。
 * 占位块为静态元素，不带无限脉冲动画，满足减弱动效要求。
 */
export function OverviewSkeleton() {
  const skTitle = <Sk className='h-4 w-16' />
  const skMeta = <Sk className='h-3 w-12' />
  return (
    <div aria-hidden className='space-y-3'>
      <Card className='shadow-none'>
        <CardContent className='flex flex-wrap items-center gap-6 pt-6'>
          <Sk className='size-[92px] shrink-0 rounded-full' />
          <div className='min-w-[min(100%,15rem)] flex-1 space-y-2.5'>
            <Sk className='h-2.5 w-full max-w-md rounded-full' />
            <Sk className='h-5 w-40' />
            <div className='flex flex-wrap items-center gap-2'>
              <Sk className='h-6 w-44 max-w-full' />
              <Sk className='h-6 w-40 max-w-full' />
              <Sk className='h-6 w-40 max-w-full' />
            </div>
            <Sk className='h-8 w-32 rounded-full' />
          </div>
          <div className={HERO_HOST_COL_CLASS}>
            {repeat(3, (i) => (
              <Sk key={i} className='h-4 w-full' />
            ))}
            <Sk className='h-3.5 w-4/5' />
          </div>
        </CardContent>
      </Card>
      <PanelCard title={skTitle} meta={<Sk className='h-3 w-40' />}>
        <div className='grid gap-px bg-border/60 sm:grid-cols-3'>
          {repeat(3, (i) => (
            <div key={i} className='bg-card px-4 py-3'>
              <Sk className='h-4 w-16' />
              <Sk className='mt-0.5 h-6 w-24' />
              <Sk className='mt-0.5 h-4 w-28' />
              <Sk className='mt-2 h-9 w-full' />
            </div>
          ))}
        </div>
      </PanelCard>
      <div className='grid grid-cols-1 gap-3 min-[420px]:grid-cols-2 xl:grid-cols-4'>
        {repeat(4, (i) => (
          <Sk key={i} className='h-32 rounded-xl min-[440px]:h-24' />
        ))}
      </div>
      <PanelCard title={skTitle} meta={skMeta}>
        <div className='grid grid-cols-2 gap-px bg-border/60 xl:grid-cols-5'>
          {repeat(10, (i) => (
            <div key={i} className='bg-card px-4 py-3'>
              <Sk className='h-4 w-14' />
              <Sk className='mt-0.5 h-6 w-16' />
              <Sk className='mt-0.5 h-4 w-24' />
            </div>
          ))}
        </div>
      </PanelCard>
      <PanelCard title={skTitle} meta={skMeta}>
        <div className='px-4 py-3'>
          <Sk className='h-40 w-full' />
        </div>
      </PanelCard>
      <PanelCard
        title={skTitle}
        meta={<Sk className='h-3 w-20' />}
        action={<Sk className='h-8 w-28' />}
      >
        <div className='px-4 py-3'>
          <Sk className='h-12 w-full' />
        </div>
      </PanelCard>
    </div>
  )
}
