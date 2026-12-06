import * as React from 'react'
import {
  isAutofillableInputType,
  NO_AUTOFILL_INPUT_PROPS,
  NO_AUTOFILL_MASKED_PROPS,
} from '@/lib/autofill'
import { cn } from '@/lib/utils'

type InputProps = React.ComponentProps<'input'> & {
  /** 仅鉴权登录表单显式开启；其余页面默认禁止 Chrome 自动填充。 */
  allowAutofill?: boolean
}

function Input({
  className,
  type,
  allowAutofill = false,
  autoComplete,
  autoCorrect,
  autoCapitalize,
  spellCheck,
  ...props
}: InputProps) {
  const masked = !allowAutofill && type === 'password'
  const resolvedType = masked ? 'text' : type
  const autofillProps = allowAutofill
    ? { autoComplete, autoCorrect, autoCapitalize, spellCheck }
    : masked
      ? NO_AUTOFILL_MASKED_PROPS
      : isAutofillableInputType(type)
        ? {
            autoCorrect,
            autoCapitalize,
            spellCheck,
            ...NO_AUTOFILL_INPUT_PROPS,
          }
        : { autoComplete, autoCorrect, autoCapitalize, spellCheck }

  return (
    <input
      type={resolvedType}
      data-slot='input'
      data-masked={masked ? 'true' : undefined}
      className={cn(
        'flex h-9 w-full min-w-0 rounded-md border border-input bg-transparent px-3 py-1 text-base shadow-xs transition-[color,box-shadow] outline-none selection:bg-primary selection:text-primary-foreground file:inline-flex file:h-7 file:border-0 file:bg-transparent file:text-sm file:font-medium file:text-foreground placeholder:text-muted-foreground disabled:pointer-events-none disabled:cursor-not-allowed disabled:opacity-50 md:text-sm dark:bg-input/30',
        'focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50',
        'aria-invalid:border-destructive aria-invalid:ring-destructive/20 dark:aria-invalid:ring-destructive/40',
        masked && 'masked-input',
        className
      )}
      {...props}
      {...autofillProps}
    />
  )
}

export { Input }
