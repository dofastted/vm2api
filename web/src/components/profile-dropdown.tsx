import { Link } from '@tanstack/react-router'
import { hasPanelView } from '@/config/nav'
import { useAuthStore } from '@/stores/auth-store'
import { getDisplayNameInitials } from '@/lib/utils'
import useDialogState from '@/hooks/use-dialog-state'
import { Avatar, AvatarFallback } from '@/components/ui/avatar'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { SignOutDialog } from '@/components/sign-out-dialog'

export function ProfileDropdown() {
  const [open, setOpen] = useDialogState()
  const user = useAuthStore((s) => s.user) || 'admin'
  const role = useAuthStore((s) => s.me?.role) || ''
  const me = useAuthStore((s) => s.me)
  // `/me` 未返回前不放出任何管理入口。
  const canSettings = me != null && hasPanelView(me.views, 'settings')
  const canUsers = me != null && hasPanelView(me.views, 'users')
  return (
    <>
      <DropdownMenu modal={false}>
        <Tooltip>
          <DropdownMenuTrigger asChild>
            <TooltipTrigger asChild>
              <Button
                variant='ghost'
                aria-label='账号菜单'
                className='relative h-8 w-8 rounded-full pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'
              >
                <Avatar className='h-8 w-8'>
                  <AvatarFallback>
                    {getDisplayNameInitials(user)}
                  </AvatarFallback>
                </Avatar>
              </Button>
            </TooltipTrigger>
          </DropdownMenuTrigger>
          <TooltipContent>账号菜单</TooltipContent>
        </Tooltip>
        <DropdownMenuContent className='w-56' align='end' forceMount>
          <DropdownMenuLabel className='font-normal'>
            <div className='flex flex-col gap-1.5'>
              <p className='text-sm leading-none font-medium'>{user}</p>
              <p className='text-xs leading-none text-muted-foreground'>
                {role || '已登录'}
              </p>
            </div>
          </DropdownMenuLabel>
          <DropdownMenuSeparator />
          <DropdownMenuItem asChild>
            <Link to='/account'>账号安全</Link>
          </DropdownMenuItem>
          {canSettings && (
            <>
              <DropdownMenuItem asChild>
                <Link to='/settings/$tab' params={{ tab: 'sticky' }}>
                  设置
                </Link>
              </DropdownMenuItem>
              <DropdownMenuItem asChild>
                <Link to='/settings/$tab' params={{ tab: 'about' }}>
                  关于 / 更新
                </Link>
              </DropdownMenuItem>
            </>
          )}
          {canUsers && (
            <DropdownMenuItem asChild>
              <Link to='/users'>用户</Link>
            </DropdownMenuItem>
          )}
          <DropdownMenuSeparator />
          <DropdownMenuItem variant='destructive' onClick={() => setOpen(true)}>
            退出
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      <SignOutDialog open={!!open} onOpenChange={setOpen} />
    </>
  )
}
