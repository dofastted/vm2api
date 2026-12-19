import * as React from 'react'
import * as TabsPrimitive from '@radix-ui/react-tabs'
import { cn } from '@/lib/utils'

function Tabs({
  className,
  ...props
}: React.ComponentProps<typeof TabsPrimitive.Root>) {
  return (
    <TabsPrimitive.Root
      data-slot='tabs'
      className={cn('flex flex-col gap-2', className)}
      {...props}
    />
  )
}

function TabsList({
  className,
  style,
  ...props
}: React.ComponentProps<typeof TabsPrimitive.List>) {
  // Pure CSS scroll shadows when overflowing horizontally (local covers scroll gradients until scrolled).
  const scrollShadowStyle =
    className && /\bbg-(?!muted(?:\s|$))/.test(className)
      ? style
      : {
          background:
            'linear-gradient(90deg,var(--muted) 30%,#0000) 0/2rem 100% no-repeat local,linear-gradient(270deg,var(--muted) 30%,#0000) 100%/2rem 100% no-repeat local,radial-gradient(at 0,rgb(0 0 0/.18),#0000) 0/.75rem 100% no-repeat scroll,radial-gradient(at 100%,rgb(0 0 0/.18),#0000) 100%/.75rem 100% no-repeat scroll var(--muted)',
          ...style,
        }
  return (
    <TabsPrimitive.List
      data-slot='tabs-list'
      style={scrollShadowStyle}
      className={cn(
        'inline-flex h-9 w-fit max-w-full scroll-px-5 [scrollbar-width:none] items-center justify-start overflow-x-auto overscroll-x-contain rounded-lg bg-muted p-0.75 text-muted-foreground sm:justify-center [&::-webkit-scrollbar]:hidden',
        className
      )}
      {...props}
    />
  )
}

function TabsTrigger({
  className,
  ...props
}: React.ComponentProps<typeof TabsPrimitive.Trigger>) {
  return (
    <TabsPrimitive.Trigger
      data-slot='tabs-trigger'
      className={cn(
        "inline-flex h-[calc(100%-1px)] flex-1 shrink-0 items-center justify-center gap-1.5 rounded-md border border-transparent px-2 py-1 text-sm font-medium whitespace-nowrap text-foreground transition-[color,box-shadow] focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-1 focus-visible:outline-ring disabled:pointer-events-none disabled:opacity-50 data-[state=active]:border-b-primary data-[state=active]:bg-background data-[state=active]:shadow-sm dark:text-muted-foreground dark:data-[state=active]:border-input dark:data-[state=active]:border-b-primary dark:data-[state=active]:bg-input/30 dark:data-[state=active]:text-foreground forced-colors:data-[state=active]:border-[Highlight] [&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
        className
      )}
      {...props}
    />
  )
}

function TabsContent({
  className,
  ...props
}: React.ComponentProps<typeof TabsPrimitive.Content>) {
  return (
    <TabsPrimitive.Content
      data-slot='tabs-content'
      className={cn('flex-1 outline-none', className)}
      {...props}
    />
  )
}

export { Tabs, TabsList, TabsTrigger, TabsContent }
