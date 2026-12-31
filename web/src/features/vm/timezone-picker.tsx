import { useState } from 'react'
import { validTimezone, zoneNowLabel } from '@/lib/timezone'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  VM_TIMEZONE_CUSTOM,
  VM_TIMEZONES,
  resolveTimezonePickerState,
} from '@/features/vm/create-options'

type TimezonePickerProps = {
  id?: string
  value: string
  onChange: (value: string) => void
  disabled?: boolean
  className?: string
}

export function TimezonePicker({
  id,
  value,
  onChange,
  disabled,
  className,
}: TimezonePickerProps) {
  const [custom, setCustom] = useState(false)
  const { selectValue, showCustom } = resolveTimezonePickerState(value, custom)
  const now = showCustom ? zoneNowLabel(value) : ''

  return (
    <div className='space-y-1'>
      <Select
        value={selectValue}
        disabled={disabled}
        onValueChange={(next) => {
          if (next === VM_TIMEZONE_CUSTOM) {
            setCustom(true)
            return
          }
          setCustom(false)
          onChange(next)
        }}
      >
        <SelectTrigger id={id} className={className} aria-label='时区'>
          <SelectValue placeholder='选择时区' />
        </SelectTrigger>
        <SelectContent>
          {VM_TIMEZONES.map(([id, label]) => (
            <SelectItem key={id} value={id}>
              {label}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {showCustom ? (
        <div className='flex items-center gap-2'>
          <Input
            autoFocus
            spellCheck={false}
            autoComplete='off'
            placeholder='Asia/Tokyo'
            aria-label='自定义时区'
            disabled={disabled}
            value={value}
            onChange={(e) => {
              if (!custom) setCustom(true)
              onChange(e.target.value)
            }}
          />
          <span className='w-28 shrink-0 text-xs text-muted-foreground'>
            {now || (validTimezone(value) ? '' : '无效时区')}
          </span>
        </div>
      ) : null}
    </div>
  )
}
