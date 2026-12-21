import { ArrowRight, SlidersHorizontal } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogTrigger,
  DialogTitle,
  DialogDescription,
} from '@/components/ui/dialog'
import {
  defaultPreferences,
  listColumns,
  type ListPreferences,
} from './vm-list-columns'
import type { VmKindFilter } from './vm-table'

export function VmListSettings({
  kind,
  value,
  onChange,
}: {
  kind: VmKindFilter
  value: ListPreferences
  onChange: (next: ListPreferences) => void
}) {
  function move(index: number, delta: number) {
    const order = [...value.order]
    const [id] = order.splice(index, 1)
    order.splice(index + delta, 0, id)
    onChange({ ...value, order })
  }
  return (
    <Dialog>
      <DialogTrigger asChild>
        <Button
          variant='outline'
          size='icon'
          className='hidden sm:inline-flex'
          aria-label='列表设置'
          title='列表设置'
        >
          <SlidersHorizontal />
        </Button>
      </DialogTrigger>
      <DialogContent className='gap-3 text-sm sm:max-w-md'>
        <DialogTitle>列表设置</DialogTitle>
        <DialogDescription>
          当前分栏单独保存。列宽和顺序用于桌面列表。
        </DialogDescription>
        <div className='flex items-center justify-between'>
          <label className='flex items-center gap-2'>
            <Checkbox
              checked={value.showCode}
              onCheckedChange={(checked) =>
                onChange({ ...value, showCode: checked === true })
              }
            />
            显示槽位编号
          </label>
          <Button
            variant='ghost'
            size='sm'
            onClick={() => onChange(defaultPreferences(kind))}
          >
            恢复默认
          </Button>
        </div>
        <div className='flex justify-between border-t pt-3 text-xs text-muted-foreground'>
          <span>列名</span>
          <span>相对宽度</span>
          <span>调整顺序</span>
        </div>
        {listColumns(value).map(({ id, label, scale }) => {
          const index = value.order.indexOf(id)
          return (
            <div
              key={id}
              className='grid grid-cols-[1fr_88px_40px_64px] items-center gap-2 text-xs'
            >
              {label}
              <input
                type='range'
                min={60}
                max={180}
                step={10}
                value={scale}
                aria-label={`${label}相对宽度`}
                aria-valuetext={`${scale}%`}
                className='w-full accent-primary'
                onChange={(event) =>
                  onChange({
                    ...value,
                    widths: {
                      ...value.widths,
                      [id]: event.target.valueAsNumber,
                    },
                  })
                }
              />
              <span className='text-end tabular-nums'>{scale}%</span>
              {index < 0 ? (
                <span className='text-center text-muted-foreground'>固定</span>
              ) : (
                <div className='flex'>
                  <Button
                    variant='ghost'
                    size='icon'
                    className='size-8'
                    aria-label={`左移${label}`}
                    disabled={index === 0}
                    onClick={() => move(index, -1)}
                  >
                    <ArrowRight className='rotate-180' />
                  </Button>
                  <Button
                    variant='ghost'
                    size='icon'
                    className='size-8'
                    aria-label={`右移${label}`}
                    disabled={index === value.order.length - 1}
                    onClick={() => move(index, 1)}
                  >
                    <ArrowRight />
                  </Button>
                </div>
              )}
            </div>
          )
        })}
      </DialogContent>
    </Dialog>
  )
}
