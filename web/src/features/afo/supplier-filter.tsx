import type { Vm } from '@/types/panel-vm'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { buildSupplierFilterOptions, type SupplierFilterValue } from './types'

export function SupplierFilterSelect({
  slots,
  value,
  onChange,
  forceShow = false,
}: {
  slots: Vm[]
  value: SupplierFilterValue
  onChange: (next: SupplierFilterValue) => void
  forceShow?: boolean
}) {
  const { options, untaggedCount, hasAnyTagged } =
    buildSupplierFilterOptions(slots)
  if (!forceShow && !hasAnyTagged && value === 'all') return null

  return (
    <Select value={value} onValueChange={onChange}>
      <SelectTrigger
        size='sm'
        className='h-8 w-full sm:w-40'
        aria-label='按供应商筛选'
      >
        <SelectValue placeholder='全部供应商' />
      </SelectTrigger>
      <SelectContent align='start'>
        <SelectItem value='all'>全部供应商 ({slots.length})</SelectItem>
        {options.map((opt) => (
          <SelectItem key={opt.id} value={opt.id}>
            {opt.label} ({opt.count})
          </SelectItem>
        ))}
        <SelectItem value='untagged'>未标记 ({untaggedCount})</SelectItem>
      </SelectContent>
    </Select>
  )
}
