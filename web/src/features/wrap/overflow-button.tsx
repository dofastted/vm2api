import { Suspense, lazy, useState, type ReactNode } from 'react'
import { Button } from '@/components/ui/button'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import type { WrapOverflowAction } from './overflow-menu'

const LazyWrapOverflowMenu = lazy(() => import('./overflow-menu'))

function MoreDotsIcon() {
  return (
    <svg
      aria-hidden='true'
      viewBox='0 0 24 24'
      fill='none'
      stroke='currentColor'
      strokeWidth='2'
      strokeLinecap='round'
      strokeLinejoin='round'
      className='lucide lucide-ellipsis size-4'
    >
      <circle cx='12' cy='12' r='1' />
      <circle cx='19' cy='12' r='1' />
      <circle cx='5' cy='12' r='1' />
    </svg>
  )
}

export function WrapOverflowButton({
  ariaLabel,
  tooltipText,
  buttonSize,
  buttonClassName,
  disabled,
  actions,
}: {
  ariaLabel: string
  tooltipText: string
  buttonSize: 'sm' | 'icon'
  buttonClassName?: string
  disabled?: boolean
  actions: WrapOverflowAction[]
}) {
  const [activated, setActivated] = useState(false)
  const dotsIcon: ReactNode = <MoreDotsIcon />
  const fallbackTrigger = (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button
          type='button'
          variant='outline'
          size={buttonSize}
          className={buttonClassName}
          disabled={disabled}
          aria-label={ariaLabel}
          aria-haspopup='menu'
          aria-expanded={false}
          onClick={() => setActivated(true)}
        >
          {dotsIcon}
        </Button>
      </TooltipTrigger>
      <TooltipContent>{tooltipText}</TooltipContent>
    </Tooltip>
  )
  if (!activated) return fallbackTrigger
  return (
    <Suspense fallback={fallbackTrigger}>
      <LazyWrapOverflowMenu
        ariaLabel={ariaLabel}
        tooltipText={tooltipText}
        buttonSize={buttonSize}
        buttonClassName={buttonClassName}
        disabled={disabled}
        dotsIcon={dotsIcon}
        actions={actions}
      />
    </Suspense>
  )
}
