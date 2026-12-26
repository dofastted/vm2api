import type { PolicyPrice } from '@/types/panel-pricing'
import { Badge } from '@/components/ui/badge'
import { Checkbox } from '@/components/ui/checkbox'
import { Label } from '@/components/ui/label'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import { PriceSummary } from './model-parts'
import type { ImageToolModel } from './policy'
import { fmtImageRates } from './price-display'

type Props = {
  models: ImageToolModel[]
  /** Draft switches; a model missing here shows its saved state. */
  enabled: Record<string, { enabled: boolean }> | undefined
  pricing: Record<string, PolicyPrice | null> | undefined
  onToggle: (id: string, on: boolean) => void
}

export function ImageToolSection({
  models,
  enabled,
  pricing,
  onToggle,
}: Props) {
  if (!models.length) return null
  return (
    <section className='min-w-0 space-y-3 rounded-2xl border border-border/70 bg-card p-4 shadow-sm'>
      <div className='max-w-3xl min-w-0 space-y-1'>
        <h3 className='font-semibold'>图像模型</h3>
        <p className='text-sm leading-6 break-words text-muted-foreground'>
          两种用法：<span className='font-mono'>/v1/images/generations</span>、
          <span className='font-mono'>/v1/images/edits</span> 的{' '}
          <span className='font-mono'>model</span>，或 Responses{' '}
          <span className='font-mono'>image_generation</span> 工具的{' '}
          <span className='font-mono'>model</span>。启用后列入{' '}
          <span className='font-mono'>/v1/models</span>
          ；停用后带该模型的请求在网关本地被拒绝。Free 套餐账号不接 Images
          端点。生图专属密钥还受所选模型和账号池限制，仅支持直接生图和受限桥接，禁止工具调用。
        </p>
      </div>
      <div className='grid gap-3 md:grid-cols-2 xl:grid-cols-3'>
        {models.map((m) => {
          const on = enabled?.[m.id]?.enabled ?? m.enabled
          const price = pricing?.[m.id]
          const checkId = `image-tool-${m.id}`
          return (
            <div
              key={m.id}
              className='flex h-full min-w-0 flex-col gap-3 rounded-xl border border-border/70 bg-background/60 p-3.5 text-sm'
            >
              <div className='flex min-w-0 items-start gap-3'>
                <div className='mt-0.5 grid size-9 shrink-0 place-items-center rounded-lg bg-muted/70 ring-1 ring-border/60'>
                  <ModelVendorIcon modelId={m.id} className='size-5' />
                </div>
                <div className='min-w-0 flex-1'>
                  <div className='flex flex-wrap items-center gap-1.5'>
                    <h4 className='truncate font-semibold'>{m.display_name}</h4>
                    <Badge variant='outline'>图像</Badge>
                    {m.upstream_default ? (
                      <Badge variant='secondary'>上游默认</Badge>
                    ) : null}
                    {on ? null : <Badge variant='outline'>停用</Badge>}
                  </div>
                  <p className='mt-0.5 truncate font-mono text-[11px] text-muted-foreground'>
                    {m.id}
                    {m.snapshots.length ? ` · ${m.snapshots.join(', ')}` : ''}
                  </p>
                </div>
                <Label
                  htmlFor={checkId}
                  className='flex min-h-7 shrink-0 cursor-pointer items-center gap-1.5 rounded-lg border border-border/60 bg-background/70 px-2 py-1 text-xs font-normal text-muted-foreground pointer-coarse:min-h-11'
                >
                  <Checkbox
                    id={checkId}
                    checked={on}
                    onCheckedChange={(next) => onToggle(m.id, next === true)}
                    aria-label={`启用 ${m.display_name}`}
                  />
                  <span>启用</span>
                </Label>
              </div>
              <PriceSummary price={price?.effective} source={price?.source} />
              <div className='flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1 text-xs'>
                <span className='text-muted-foreground'>图像 token / 1M</span>
                <span className='font-mono tabular-nums'>
                  {fmtImageRates(price?.effective)}
                </span>
              </div>
            </div>
          )
        })}
      </div>
    </section>
  )
}
