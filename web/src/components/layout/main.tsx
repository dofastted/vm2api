import { cn } from '@/lib/utils'

type MainProps = React.HTMLAttributes<HTMLElement> & {
  fixed?: boolean
  fluid?: boolean
  ref?: React.Ref<HTMLElement>
}

export function Main({
  fixed,
  className,
  fluid,
  id,
  tabIndex,
  ...props
}: MainProps) {
  return (
    <main
      id={id ?? 'main-content'}
      tabIndex={tabIndex ?? -1}
      data-layout={fixed ? 'fixed' : 'auto'}
      className={cn(
        'min-w-0 px-3 pt-4 pb-[calc(1rem+env(safe-area-inset-bottom,0px))] outline-none sm:px-4 sm:pt-6 sm:pb-[calc(1.5rem+env(safe-area-inset-bottom,0px))]',

        // If layout is fixed, make the main container flex and grow
        fixed && 'flex grow flex-col overflow-hidden',

        // If layout is not fluid, set the max-width
        !fluid &&
          '@7xl/content:mx-auto @7xl/content:w-full @7xl/content:max-w-7xl',
        className
      )}
      {...props}
    />
  )
}
