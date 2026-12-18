import type { ReactNode } from 'react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'

type SettingsDialogProps = {
  open: boolean
  title: string
  saving: boolean
  onClose: () => void
  onCloseAutoFocus: (event: Event) => void
  onApply?: () => void
  applyDisabled?: boolean
  className?: string
  children: ReactNode
}

export function SettingsDialog({
  open,
  title,
  saving,
  onClose,
  onCloseAutoFocus,
  onApply,
  applyDisabled,
  className,
  children,
}: SettingsDialogProps) {
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && !saving) onClose()
      }}
    >
      <DialogContent
        showCloseButton={!saving}
        onCloseAutoFocus={onCloseAutoFocus}
        className={cn('flex flex-col overflow-hidden sm:max-w-2xl', className)}
      >
        <DialogHeader className='shrink-0'>
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>
            {onApply
              ? '应用到草稿后，点击页面底部的「保存」使设置生效。'
              : '账号状态来自实时 VM 数据。'}
          </DialogDescription>
        </DialogHeader>
        {/* 由普通容器负责滚动，避免 fieldset 的内部布局把控件挤到页脚下方。 */}
        <div
          role='region'
          aria-label={title}
          tabIndex={0}
          className='-mx-1 min-h-0 min-w-0 flex-auto overflow-y-auto overscroll-contain rounded-sm p-1 focus-visible:ring-2 focus-visible:ring-ring'
        >
          <fieldset disabled={saving} className='min-w-0 space-y-4'>
            {children}
          </fieldset>
        </div>
        <DialogFooter className='shrink-0'>
          <Button
            type='button'
            variant='outline'
            disabled={saving}
            className='min-h-11'
            onClick={onClose}
          >
            {onApply ? '取消' : '关闭'}
          </Button>
          {onApply && (
            <Button
              type='button'
              disabled={saving || applyDisabled}
              className='min-h-11'
              onClick={() => {
                onApply()
                onClose()
              }}
            >
              应用到草稿
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
