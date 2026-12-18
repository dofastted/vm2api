import type { ComputerDatabaseKind } from '@/types/panel-computer-specs'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'

function MenuMoreIcon() {
  return (
    <svg
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='lucide lucide-more-horizontal size-3.5'
      aria-hidden='true'
    >
      <circle cx='12' cy='12' r='1' />
      <circle cx='19' cy='12' r='1' />
      <circle cx='5' cy='12' r='1' />
    </svg>
  )
}

function MenuResetIcon() {
  return (
    <svg
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='lucide lucide-rotate-ccw size-3.5'
      aria-hidden='true'
    >
      <path d='M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8' />
      <path d='M3 3v5h5' />
    </svg>
  )
}

export default function DatabaseClearMenu({
  secondaryKind,
  kindLabel,
  defaultOpen = true,
  onClear,
}: {
  secondaryKind: ComputerDatabaseKind
  kindLabel: string
  defaultOpen?: boolean
  onClear: (kind: ComputerDatabaseKind | 'all') => void
}) {
  return (
    <DropdownMenu defaultOpen={defaultOpen}>
      <DropdownMenuTrigger asChild>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          aria-label='更多清空操作'
        >
          <MenuMoreIcon />
          更多
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align='end'>
        <DropdownMenuItem onSelect={() => onClear(secondaryKind)}>
          <MenuResetIcon />
          清空 {kindLabel}
        </DropdownMenuItem>
        <DropdownMenuSeparator />
        <DropdownMenuItem variant='destructive' onSelect={() => onClear('all')}>
          <MenuResetIcon />
          清空全部模板
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
