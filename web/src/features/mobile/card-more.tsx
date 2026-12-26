import { useState } from 'react'
import { ChevronDown } from 'lucide-react'
import { useIsMobile } from '@/hooks/use-mobile'

/**
 * `.m-cards` 表格里每行末尾的「更多」：展开这一行里标了 `data-m='more'` 的格子。
 * 只在手机上渲染，电脑版的列数不变。
 */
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
