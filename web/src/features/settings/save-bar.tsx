import { CircleAlert } from 'lucide-react'
import { Button } from '@/components/ui/button'

export function SaveBar({
  blockedReason,
  summary,
  saving,
  onSave,
  onDiscard,
}: {
  blockedReason?: string
  summary?: string
  saving: boolean
  onSave: () => void
  onDiscard: () => void
}) {
  return (
    <div
      data-slot='save-bar'
      className='pointer-events-none fixed inset-x-0 bottom-4 z-40 flex justify-center px-4 max-md:bottom-[calc(1rem+var(--bottom-inset))] max-md:mb-0!'
    >
      <div
        role='status'
        className='animate-save-bar-in pointer-events-auto flex max-w-full items-center gap-3 rounded-xl border bg-popover px-4 py-2 shadow-lg'
      >
        {blockedReason ? (
          <span className='flex min-w-0 items-center gap-1.5 text-sm text-destructive'>
            <CircleAlert className='size-4 shrink-0' aria-hidden />
            <span className='truncate'>{blockedReason}</span>
          </span>
        ) : (
          <span className='truncate text-sm text-muted-foreground'>
            {summary || '有未保存的更改'}
          </span>
        )}
        <div className='flex shrink-0 items-center gap-2'>
          <Button
            size='sm'
            variant='ghost'
            onClick={onDiscard}
            disabled={saving}
          >
            放弃
          </Button>
          <Button
            size='sm'
            onClick={onSave}
            disabled={saving || !!blockedReason}
            loading={saving}
          >
            保存
          </Button>
        </div>
      </div>
    </div>
  )
}
