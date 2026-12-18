import { useState } from 'react'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'

export default function EndpointOverflowMenu({
  ariaLabel,
  canResume,
  resuming,
  busy,
  onResume,
  onQuota,
  moreIcon,
}: {
  ariaLabel: string
  canResume: boolean
  resuming: boolean
  busy: boolean
  onResume: () => void
  onQuota: () => void
  moreIcon: React.ReactNode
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
              size='icon'
              aria-label={ariaLabel}
            >
              {moreIcon}
            </Button>
          </DropdownMenuTrigger>
        </TooltipTrigger>
        <TooltipContent>更多连接与额度操作</TooltipContent>
      </Tooltip>
      <DropdownMenuContent align='end'>
        <DropdownMenuItem disabled={!canResume || resuming} onSelect={onResume}>
          恢复调用
        </DropdownMenuItem>
        <DropdownMenuItem disabled={busy} onSelect={onQuota}>
          检查剩余额度
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  )
}
