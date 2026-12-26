import {
  useEffect,
  useRef,
  useState,
  type ChangeEvent,
  type KeyboardEvent,
} from 'react'
import { Pencil } from 'lucide-react'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'

const TOUCH_TARGET_CLASS =
  'relative min-h-6 min-w-6 pointer-coarse:after:absolute pointer-coarse:after:top-1/2 pointer-coarse:after:left-1/2 pointer-coarse:after:size-full pointer-coarse:after:min-h-11 pointer-coarse:after:min-w-11 pointer-coarse:after:-translate-x-1/2 pointer-coarse:after:-translate-y-1/2'

export function PreviewField({
  value,
  fallback,
  label,
  editable,
  placeholder = false,
  multiline = false,
  maxLength,
  onSave,
}: {
  value: string
  fallback: string
  label: string
  editable: boolean
  placeholder?: boolean
  multiline?: boolean
  maxLength: number
  onSave: (value: string) => void
}) {
  const [input, setInput] = useState<string | null>(null)
  const composing = useRef(false)

  useEffect(() => {
    if (editable) return
    setInput(null)
    composing.current = false
  }, [editable])

  function restoreTriggerFocus() {
    if (
      typeof document === 'undefined' ||
      typeof requestAnimationFrame !== 'function'
    )
      return
    const host = (document.activeElement as HTMLElement | null)?.closest?.(
      '[data-preview-field]'
    )?.parentElement
    requestAnimationFrame(() => {
      host
        ?.querySelector<HTMLButtonElement>('[data-preview-field-trigger]')
        ?.focus({ preventScroll: true })
    })
  }

  function save() {
    if (input === null || composing.current) return
    onSave(input)
    setInput(null)
    restoreTriggerFocus()
  }

  function cancel() {
    setInput(null)
    restoreTriggerFocus()
  }

  function keyDown(
    event: KeyboardEvent<HTMLInputElement | HTMLTextAreaElement>
  ) {
    event.stopPropagation()
    if (
      event.nativeEvent.isComposing ||
      composing.current ||
      event.keyCode === 229
    )
      return
    if (event.key === 'Escape') {
      event.preventDefault()
      cancel()
    } else if (event.key === 'Enter' && !multiline) {
      event.preventDefault()
      save()
    }
  }

  if (!editable) return <>{value || fallback}</>
  if (input === null)
    return (
      <button
        data-preview-field-trigger=''
        type='button'
        aria-label={`编辑${label}`}
        title='点击编辑'
        className={`group -mx-1 inline-flex max-w-[calc(100%+0.5rem)] cursor-text items-center gap-1 rounded-md px-1 text-start whitespace-pre-line decoration-primary/60 decoration-dashed underline-offset-4 transition-colors hover:bg-primary/5 hover:underline focus-visible:underline focus-visible:outline-2 focus-visible:outline-ring ${TOUCH_TARGET_CLASS}`}
        onClick={() => setInput(value)}
      >
        <span>
          {value ||
            (placeholder ? (
              <span className='text-muted-foreground/70 italic'>
                {fallback}
              </span>
            ) : (
              fallback
            ))}
        </span>
        <Pencil
          aria-hidden
          className='pointer-events-none size-3 shrink-0 text-primary/70 opacity-65 transition-opacity group-hover:opacity-100 group-focus-visible:opacity-100 pointer-fine:opacity-0'
        />
      </button>
    )

  const props = {
    'aria-label': label,
    ...NO_AUTOFILL_INPUT_PROPS,
    value: input,
    maxLength,
    autoFocus: true,
    onChange: (event: ChangeEvent<HTMLInputElement | HTMLTextAreaElement>) =>
      setInput(event.target.value),
    onKeyDown: keyDown,
    onCompositionStart: () => {
      composing.current = true
    },
    onCompositionEnd: () => {
      composing.current = false
    },
    className:
      'w-full min-w-0 rounded-md border border-primary/50 bg-background px-2.5 py-1.5 text-sm font-normal text-foreground shadow-xs ring-3 ring-primary/15 outline-none',
  }
  return (
    <span
      data-preview-field={label}
      className='inline-grid w-full min-w-0 gap-1.5'
      onClick={(event) => event.stopPropagation()}
    >
      {multiline ? <textarea {...props} rows={3} /> : <input {...props} />}
      <span className='flex items-center gap-1.5 text-xs font-normal'>
        <button
          type='button'
          className={`rounded-md bg-primary px-2.5 py-1 font-medium text-primary-foreground hover:bg-primary/90 ${TOUCH_TARGET_CLASS}`}
          onClick={save}
        >
          保存
        </button>
        <button
          type='button'
          className={`rounded-md border bg-background px-2.5 py-1 hover:bg-muted ${TOUCH_TARGET_CLASS}`}
          onClick={cancel}
        >
          取消
        </button>
      </span>
    </span>
  )
}
