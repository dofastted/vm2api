import { useEffect, useState } from 'react'
import { cn } from '@/lib/utils'
import { Separator } from '@/components/ui/separator'
import { SidebarTrigger } from '@/components/ui/sidebar'

type HeaderProps = React.HTMLAttributes<HTMLElement> & {
  fixed?: boolean
  ref?: React.Ref<HTMLElement>
}

export function Header({ className, fixed, children, ...props }: HeaderProps) {
  const [scrolled, setScrolled] = useState(false)

  useEffect(() => {
    let prev = false
    const onScroll = () => {
      const next =
        (document.body.scrollTop || document.documentElement.scrollTop) > 10
      if (next === prev) return
      prev = next
      setScrolled(next)
    }

    onScroll()
    // Add scroll listener to the body
    document.addEventListener('scroll', onScroll, { passive: true })

    // Clean up the event listener on unmount
    return () => document.removeEventListener('scroll', onScroll)
  }, [])

  return (
    <header
      className={cn(
        'z-50 h-[var(--app-header-height)] md:h-16',
        fixed &&
          'header-fixed peer/header sticky top-0 w-full border-b border-border/60 bg-background/95 backdrop-blur-sm md:w-[inherit] md:border-b-0 md:bg-transparent md:backdrop-blur-none',
        scrolled && fixed ? 'shadow-xs md:shadow' : 'shadow-none',
        className
      )}
      {...props}
    >
      <div
        className={cn(
          'relative flex h-full items-center gap-2 px-3 py-2 sm:gap-3 md:gap-4 md:p-4',
          scrolled &&
            fixed &&
            'md:after:absolute md:after:inset-0 md:after:-z-10 md:after:border-b md:after:border-border/50 md:after:bg-background/90 md:after:backdrop-blur-md'
        )}
      >
        <SidebarTrigger variant='outline' />
        <Separator orientation='vertical' className='h-5 md:h-6' />
        {children}
      </div>
    </header>
  )
}
