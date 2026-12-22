import { ArrowLeft, ArrowRight, Columns3 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { moveCol } from './vm-table-columns'

/** 列显隐与顺序；列宽仍在表头上拖动，或聚焦把手后按 ←/→。 */
export function VmColumnSettings({
  columns,
  order,
  hidden,
  onOrderChange,
  onHiddenChange,
  onReset,
}: {
  /** 当前可设置的列，已按显示顺序排好。 */
  columns: readonly { id: string; label: string }[]
  order: string[]
  hidden: readonly string[]
  onOrderChange: (next: string[]) => void
  onHiddenChange: (next: string[]) => void
  /** 列序、显隐或列宽改过时才传。 */
  onReset?: () => void
}) {
  return (
    <Popover>
      <PopoverTrigger asChild>
        <Button type='button' size='sm' variant='outline'>
          <Columns3 />
          列设置{hidden.length ? `（隐藏 ${hidden.length}）` : ''}
        </Button>
      </PopoverTrigger>
      <PopoverContent
        align='end'
        aria-label='列设置'
        className='vm-ed max-h-[min(28rem,var(--radix-popover-content-available-height))] w-72 overflow-y-auto p-2'
      >
        <p className='px-1 pb-2 text-xs text-muted-foreground'>
          勾选要显示的列，箭头调整顺序；列宽在表头边缘拖动。
        </p>
        <ul>
          {columns.map(({ id, label }, index) => (
            <li key={id} className='flex items-center gap-1'>
              <label className='flex min-h-8 min-w-0 flex-1 cursor-pointer items-center gap-2 rounded px-1 text-sm hover:bg-muted'>
                <Checkbox
                  checked={!hidden.includes(id)}
                  onCheckedChange={(checked) =>
                    onHiddenChange(
                      checked === true
                        ? hidden.filter((key) => key !== id)
                        : [...hidden, id]
                    )
                  }
                />
                <span className='truncate'>{label}</span>
              </label>
              {([-1, 1] as const).map((step) => {
                const neighbor = columns[index + step]
                const Icon = step < 0 ? ArrowLeft : ArrowRight
                return (
                  <Button
                    key={step}
                    type='button'
                    size='icon'
                    variant='ghost'
                    className='size-7'
                    aria-label={`${label}${step < 0 ? '左移' : '右移'}`}
                    disabled={!neighbor}
                    onClick={() =>
                      neighbor &&
                      onOrderChange(
                        moveCol(
                          order,
                          id,
                          neighbor.id,
                          step < 0 ? 'before' : 'after'
                        )
                      )
                    }
                  >
                    <Icon className='size-3.5' />
                  </Button>
                )
              })}
            </li>
          ))}
        </ul>
        {onReset ? (
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='mt-1 w-full'
            onClick={onReset}
          >
            恢复默认列
          </Button>
        ) : null}
      </PopoverContent>
    </Popover>
  )
}
