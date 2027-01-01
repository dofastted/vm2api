import type { RefObject } from 'react'
import type { ComputerDatabaseKind } from '@/types/panel-computer-specs'
import { RotateCcw } from 'lucide-react'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { MoreHorizontalIcon } from './spec-icons'

export default function DatabaseClearMenu({
  secondaryKind,
  secondaryKinds,
  kindLabel,
  defaultOpen = false,
  triggerRef,
  onClear,
}: {
  secondaryKind?: ComputerDatabaseKind
  secondaryKinds?: readonly ComputerDatabaseKind[]
  kindLabel: string | ((kind: ComputerDatabaseKind) => string)
  defaultOpen?: boolean
  triggerRef?: RefObject<HTMLButtonElement | null>
  onClear: (kind: ComputerDatabaseKind | 'all') => void
}) {
  const kinds = secondaryKinds?.length
    ? secondaryKinds
    : secondaryKind
      ? [secondaryKind]
      : []
  const labelFor = (k: ComputerDatabaseKind) =>
    typeof kindLabel === 'function' ? kindLabel(k) : kindLabel
  return (
    <DropdownMenu defaultOpen={defaultOpen}>
      <DropdownMenuTrigger asChild>
        <Button
          ref={triggerRef}
          type='button'
          size='sm'
          variant='ghost'
          aria-label='更多清空操作'
        >
          <MoreHorizontalIcon className='size-3.5' />
          更多
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align='end'>
        <DropdownMenuSeparator />
        {kinds.map((k) => (
          <DropdownMenuItem
            key={k}
            variant='destructive'
            onSelect={() => onClear(k)}
          >
            <RotateCcw className='size-3.5' aria-hidden='true' />
            清空 {labelFor(k)}
          </DropdownMenuItem>
        ))}
        <DropdownMenuSeparator />
        <DropdownMenuItem variant='destructive' onSelect={() => onClear('all')}>
          <RotateCcw className='size-3.5' aria-hidden='true' />
          清空全部模板
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
