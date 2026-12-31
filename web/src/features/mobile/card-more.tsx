import { useState } from 'react'
import { ChevronDown } from 'lucide-react'
import { useIsMobile } from '@/hooks/use-mobile'

export function CardMore({
  label,
  as: Cell = 'td',
}: {
  label: string
  as?: 'td' | 'div'
}) {
  const [open, setOpen] = useState(false)
  const isMobile = useIsMobile()
  if (!isMobile) return null
  return (
    <Cell data-m='toggle' {...(Cell === 'div' ? { role: 'cell' } : {})}>
      <button
        type='button'
        aria-expanded={open}
        onClick={(event) => {
          event.stopPropagation()
          setOpen((value) => !value)
        }}
      >
        {open ? '收起' : '更多'}
        <span className='sr-only'>：{label}</span>
        <ChevronDown aria-hidden />
      </button>
    </Cell>
  )
}
