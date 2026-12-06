import * as React from 'react'
import { Eye, EyeOff } from 'lucide-react'
import { NO_AUTOFILL_MASKED_PROPS } from '@/lib/autofill'
import { cn } from '@/lib/utils'
import { Button } from './ui/button'

type PasswordInputProps = Omit<
  React.InputHTMLAttributes<HTMLInputElement>,
  'type'
> & {
  ref?: React.Ref<HTMLInputElement>
  /** 仅鉴权登录表单显式开启；其余页面默认禁止 Chrome 密码管理器自动填充。 */
  allowAutofill?: boolean
}

export function PasswordInput({
  className,
  disabled,
  ref,
  allowAutofill = false,
  autoComplete,
  autoCorrect,
  autoCapitalize,
  spellCheck,
  ...props
}: PasswordInputProps) {
  const [showPassword, setShowPassword] = React.useState(false)
  const masked = !allowAutofill && !showPassword
  const resolvedType = allowAutofill
    ? showPassword
      ? 'text'
      : 'password'
    : 'text'
  const autofillProps = allowAutofill
    ? { autoComplete, autoCorrect, autoCapitalize, spellCheck }
    : NO_AUTOFILL_MASKED_PROPS

  return (
    <div className={cn('relative rounded-md', className)}>
      <input
        type={resolvedType}
        data-masked={masked ? 'true' : undefined}
        className={cn(
          'flex h-9 w-full rounded-md border border-input bg-transparent px-3 py-1 text-sm shadow-xs transition-colors file:border-0 file:bg-transparent file:text-sm file:font-medium placeholder:text-muted-foreground focus-visible:ring-1 focus-visible:ring-ring focus-visible:outline-hidden disabled:cursor-not-allowed disabled:opacity-50',
          masked && 'masked-input'
        )}
        ref={ref}
        disabled={disabled}
        {...props}
        {...autofillProps}
      />
      <Button
        type='button'
        size='icon'
        variant='ghost'
        disabled={disabled}
        className='absolute inset-e-1 top-1/2 h-6 w-6 -translate-y-1/2 rounded-md text-muted-foreground'
        onClick={() => setShowPassword((prev) => !prev)}
      >
        {showPassword ? <Eye size={18} /> : <EyeOff size={18} />}
        <span className='sr-only'>
          {showPassword ? 'Hide password' : 'Show password'}
        </span>
      </Button>
    </div>
  )
}
