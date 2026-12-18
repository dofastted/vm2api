import { Fragment, useState, type ReactNode } from 'react'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'

export type WrapOverflowAction = {
  key: string
  label: string
  icon?: ReactNode
  disabled?: boolean
  danger?: boolean
  onSelect: () => void
}

export default function WrapOverflowMenu({
  ariaLabel,
  tooltipText,
  buttonSize,
  buttonClassName,
  disabled,
  dotsIcon,
  actions,
}: {
  ariaLabel: string
  tooltipText: string
  buttonSize: 'sm' | 'icon'
  buttonClassName?: string
  disabled?: boolean
  dotsIcon: ReactNode
  actions: WrapOverflowAction[]
}) {
  const [open, setOpen] = useState(true)
  return (
    <DropdownMenu open={open} onOpenChange={setOpen}>
      <Tooltip>
        <TooltipTrigger asChild>
          <DropdownMenuTrigger asChild>
            <Button
              type='button'
              variant='outline'
              size={buttonSize}
              className={buttonClassName}
              disabled={disabled}
              aria-label={ariaLabel}
            >
              {dotsIcon}
            </Button>
          </DropdownMenuTrigger>
        </TooltipTrigger>
        <TooltipContent>{tooltipText}</TooltipContent>
      </Tooltip>
      <DropdownMenuContent align='end'>
        {actions.map((act, idx) => (
          <Fragment key={act.key}>
            {act.danger && idx > 0 ? <DropdownMenuSeparator /> : null}
            <DropdownMenuItem
              variant={act.danger ? 'destructive' : 'default'}
              disabled={act.disabled}
              onSelect={act.onSelect}
            >
              {act.icon}
              {act.label}
            </DropdownMenuItem>
          </Fragment>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
