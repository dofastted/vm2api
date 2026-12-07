import { SearchIcon } from 'lucide-react'
import { cn } from '@/lib/utils'
import { useSearch } from '@/context/search-provider'
import { Button } from './ui/button'

export function Search({
  className = '',
  placeholder = 'Search',
  'aria-label': ariaLabel,
  title,
  ...props
}: React.ComponentProps<'button'> & { placeholder?: string }) {
  const { setOpen } = useSearch()
  return (
    <Button
      {...props}
      variant='outline'
      aria-label={ariaLabel ?? placeholder}
      title={title ?? placeholder}
      className={cn(
        'group relative size-8 shrink-0 justify-center rounded-md bg-muted/25 p-0 text-sm font-normal text-muted-foreground shadow-none hover:bg-accent md:h-8 md:w-40 md:flex-none md:justify-start md:px-4 md:py-2 md:pe-12 lg:w-52 xl:w-64 pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2',
        className
      )}
      aria-keyshortcuts='Meta+K Control+K'
      onClick={() => setOpen(true)}
    >
      <SearchIcon
        aria-hidden='true'
        className='md:absolute md:inset-s-1.5 md:top-1/2 md:-translate-y-1/2'
        size={16}
      />
      <span className='hidden md:ms-4 md:inline'>{placeholder}</span>
      <kbd className='pointer-events-none absolute inset-e-[0.3rem] top-[0.3rem] hidden h-5 items-center gap-1 rounded border bg-muted px-1.5 font-mono text-[10px] font-medium opacity-100 select-none group-hover:bg-accent md:flex'>
        <span className='text-xs'>⌘</span>K
      </kbd>
    </Button>
  )
}
