import { useEffect, useRef, useState } from 'react'
import { Check, Copy } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'

const COARSE_TARGET_CLASS =
  'pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'

async function writeClipboardText(text: string): Promise<boolean> {
  if (!text) return false
  if (window.isSecureContext && navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text)
      return true
    } catch {
      // Permission denied or activation lost: try the selection path below.
    }
  }
  const active = document.activeElement as HTMLElement | null
  const host = active?.closest<HTMLElement>('[role="dialog"]') ?? document.body
  const area = document.createElement('textarea')
  area.value = text
  area.setAttribute('readonly', '')
  area.setAttribute('aria-hidden', 'true')
  Object.assign(area.style, {
    position: 'fixed',
    top: '0',
    left: '0',
    width: '1px',
    height: '1px',
    opacity: '0',
    pointerEvents: 'none',
  })
  host.appendChild(area)
  area.focus({ preventScroll: true })
  area.select()
  area.setSelectionRange(0, text.length)
  let ok = false
  try {
    ok = document.execCommand('copy')
  } catch {
    ok = false
  }
  area.remove()
  active?.focus?.({ preventScroll: true })
  return ok
}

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
    const ok = await writeClipboardText(text)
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
        'group relative inline-flex max-w-full min-w-0 cursor-pointer items-center gap-1.5 rounded-md border bg-background px-2 py-1 text-xs transition-colors duration-200 hover:bg-muted focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none motion-reduce:transition-none',
        COARSE_TARGET_CLASS,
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
  const [tipOpen, setTipOpen] = useState(false)
  const pointerDownRef = useRef(false)
  const tipText = done ? '已复制' : label
  return (
    <span className={cn('relative inline-flex', className)}>
      <button
        type='button'
        aria-label={label}
        className={cn(
          'relative inline-flex size-8 cursor-pointer items-center justify-center rounded-md text-muted-foreground transition-colors duration-200 hover:bg-muted hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none motion-reduce:transition-none',
          COARSE_TARGET_CLASS
        )}
        onPointerDown={() => {
          pointerDownRef.current = true
        }}
        onPointerEnter={() => setTipOpen(true)}
        onPointerLeave={() => {
          pointerDownRef.current = false
          setTipOpen(false)
        }}
        onFocus={() => {
          if (!pointerDownRef.current) setTipOpen(true)
          pointerDownRef.current = false
        }}
        onBlur={() => setTipOpen(false)}
        onKeyDown={(event) => {
          if (event.key === 'Escape') setTipOpen(false)
        }}
        onClick={() => void copy(text)}
      >
        {done ? (
          <Check className='size-3.5 text-primary' aria-hidden='true' />
        ) : (
          <Copy className='size-3.5' aria-hidden='true' />
        )}
      </button>
      {tipOpen ? (
        <span
          role='tooltip'
          className='pointer-events-none absolute end-0 top-full z-50 mt-1.5 rounded-md bg-primary px-2.5 py-1 text-xs whitespace-nowrap text-primary-foreground shadow-sm'
        >
          {tipText}
        </span>
      ) : null}
    </span>
  )
}
