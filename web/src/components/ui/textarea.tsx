import * as React from 'react'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import { cn } from '@/lib/utils'

type TextareaProps = React.ComponentProps<'textarea'> & {
  /** 仅鉴权表单显式开启；其余页面默认禁止 Chrome 自动填充。 */
  allowAutofill?: boolean
}

function Textarea({
  className,
  allowAutofill = false,
  autoComplete,
  ...props
}: TextareaProps) {
  return (
    <textarea
      data-slot='textarea'
      className={cn(
        'flex field-sizing-content min-h-16 w-full rounded-md border border-input bg-transparent px-3 py-2 text-base shadow-xs transition-[color,box-shadow] outline-none placeholder:text-muted-foreground focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50 aria-invalid:border-destructive aria-invalid:ring-destructive/20 md:text-sm dark:bg-input/30 dark:aria-invalid:ring-destructive/40',
        className
      )}
      {...props}
      {...(allowAutofill ? { autoComplete } : NO_AUTOFILL_INPUT_PROPS)}
    />
  )
}

export { Textarea }
