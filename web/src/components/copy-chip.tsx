import { useEffect, useRef, useState } from 'react'
import { Check, Copy } from 'lucide-react'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { cn } from '@/lib/utils'

function useCopyFeedback() {
  const [done, setDone] = useState(false)
  const timerRef = useRef<number | undefined>(undefined)

  useEffect(() => {
    return () => {
      if (timerRef.current !== undefined) {
        window.clearTimeout(timerRef.current)
      }
    }
  }, [])

  async function copy(text: string) {
    const ok = await copyText(text)
    if (!ok) {
      setDone(false)
      toast.error('复制失败，请手动复制')
      return
    }
    toast.success('已复制')
    setDone(true)
    if (timerRef.current !== undefined) {
      window.clearTimeout(timerRef.current)
    }
    timerRef.current = window.setTimeout(() => setDone(false), 1200)
  }

  return { done, copy }
}

/** Short copyable chip used on entry strips and the welcome snippets. */
export function CopyChip({
  text,
  mono = true,
  className,
}: {
  text: string
  mono?: boolean
  className?: string
}) {
  const { done, copy } = useCopyFeedback()
  return (
    <button
      type='button'
      title={`复制 ${text}`}
      className={cn(
        'group inline-flex max-w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-md border bg-background px-2 py-1 text-xs transition-colors duration-200 hover:bg-muted focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none motion-reduce:transition-none',
        mono && 'font-mono',
        className
      )}
      onClick={() => void copy(text)}
    >
      <span className='truncate'>{text}</span>
      {done ? (
        <Check className='size-3 shrink-0 text-primary' aria-hidden='true' />
      ) : (
        <Copy
          className='size-3 shrink-0 text-muted-foreground group-hover:text-foreground'
          aria-hidden='true'
        />
      )}
    </button>
  )
}

/** Icon-only copy control for multiline snippets. */
export function CopyButton({
  text,
  label,
  className,
}: {
  text: string
  label: string
  className?: string
}) {
  const { done, copy } = useCopyFeedback()
  return (
    <button
      type='button'
      title={label}
      aria-label={label}
      className={cn(
        'inline-flex size-8 cursor-pointer items-center justify-center rounded-md text-muted-foreground transition-colors duration-200 hover:bg-muted hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none motion-reduce:transition-none',
        className
      )}
      onClick={() => void copy(text)}
    >
      {done ? (
        <Check className='size-3.5 text-primary' aria-hidden='true' />
      ) : (
        <Copy className='size-3.5' aria-hidden='true' />
      )}
    </button>
  )
}
