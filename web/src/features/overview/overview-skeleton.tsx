import type { ReactNode } from 'react'
import { Card, CardContent } from '@/components/ui/card'

function Sk({ className }: { className: string }) {
  return <div aria-hidden className={`rounded-md bg-accent ${className}`} />
}

function SkPanel({
  metaWidth = 'w-12',
  right,
  children,
}: {
  metaWidth?: string
  right?: ReactNode
  children: ReactNode
}) {
  return (
    <Card className='gap-0 overflow-hidden py-0 shadow-none'>
      <div className='flex min-h-11 items-center justify-between gap-2 border-b px-4 py-2'>
        <div className='flex items-center gap-2'>
          <Sk className='h-4 w-16' />
          <Sk className={`h-3 ${metaWidth}`} />
        </div>
        {right}
      </div>
      {children}
    </Card>
  )
}

const repeat = <T,>(n: number, fn: (i: number) => T) =>
  Array.from({ length: n }, (_, i) => fn(i))

/**
 * 总览页首屏骨架。与实际结构对应：hero（gauge + 健康条/图例 + 主机列）→
 * 号池额度 → KPI 行 → 服务质量 / 模型家族面板 → 错误集合，避免灰条跳内容。
 * 占位块为静态元素，不带无限脉冲动画，满足减弱动效要求。
 */
export function OverviewSkeleton() {
  return (
    <div className='space-y-3'>
      <Card className='shadow-none'>
        <CardContent className='flex flex-wrap items-center gap-6 pt-6'>
          <Sk className='size-[92px] shrink-0 rounded-full' />
          <div className='min-w-[min(100%,240px)] flex-1 space-y-2.5'>
            <Sk className='h-2.5 w-full max-w-md rounded-full' />
            <Sk className='h-5 w-40' />
            <div className='flex flex-wrap items-center gap-2'>
              <Sk className='h-6 w-44' />
              <Sk className='h-6 w-40' />
              <Sk className='h-6 w-40' />
            </div>
            <Sk className='h-8 w-32 rounded-full' />
          </div>
          <div className='flex w-full shrink-0 flex-col gap-2 border-t pt-3 @2xl/content:w-[220px] @2xl/content:border-t-0 @2xl/content:border-l @2xl/content:pt-0 @2xl/content:pl-5'>
            {repeat(3, (i) => (
              <Sk key={i} className='h-4 w-full' />
            ))}
          </div>
        </CardContent>
      </Card>
      <SkPanel metaWidth='w-40'>
        <div className='grid gap-px bg-border/60 sm:grid-cols-3'>
          {repeat(3, (i) => (
            <div key={i} className='bg-card px-4 py-3'>
              <Sk className='h-4 w-16' />
              <Sk className='mt-0.5 h-6 w-24' />
              <Sk className={i < 2 ? 'mt-0.5 h-4 w-32' : 'mt-0.5 h-4 w-24'} />
              <Sk className='mt-2 h-9 w-full' />
            </div>
          ))}
        </div>
      </SkPanel>
      <div className='grid grid-cols-2 gap-3 @4xl/content:grid-cols-4'>
        {repeat(4, (i) => (
          <Sk key={i} className='h-24 rounded-xl' />
        ))}
      </div>
      <SkPanel>
        <div className='grid grid-cols-2 gap-px bg-border/60 xl:grid-cols-5'>
          {repeat(10, (i) => (
            <div key={i} className='bg-card px-4 py-3'>
              <Sk className='h-4 w-14' />
              <Sk className='mt-0.5 h-6 w-16' />
              <Sk className='mt-0.5 h-4 w-24' />
            </div>
          ))}
        </div>
      </SkPanel>
      <SkPanel>
        <div className='px-4 py-3'>
          <Sk className='h-38 w-full' />
        </div>
      </SkPanel>
      <SkPanel metaWidth='w-20' right={<Sk className='h-8 w-28' />}>
        <div className='px-4 py-3'>
          <Sk className='h-12 w-full' />
        </div>
      </SkPanel>
    </div>
  )
}
