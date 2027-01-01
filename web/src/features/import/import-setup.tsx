import { useState, useId } from 'react'
import { useMutation } from '@tanstack/react-query'
import { Check } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { useRefreshProxies } from '@/features/proxies/queries'

export function BatchSteps({
  step,
  label = '批量导入进度',
}: {
  step: number
  label?: string
}) {
  return (
    <ol
      aria-label={label}
      className='grid grid-cols-4 gap-1 rounded-lg border bg-card p-1 text-xs sm:text-sm'
    >
      {['账号', '代理和规格', '登录', '上线验证'].map((label, i) => (
        <li
          key={label}
          aria-current={step === i + 1 ? 'step' : undefined}
          className='flex flex-col items-center justify-center gap-1 rounded-md px-1 py-2 text-muted-foreground aria-[current=step]:bg-accent aria-[current=step]:font-medium aria-[current=step]:text-accent-foreground sm:flex-row sm:gap-2'
        >
          <span className='inline-flex size-5 items-center justify-center rounded-full border bg-background text-foreground'>
            {step > i + 1 ? <Check className='size-3.5' aria-hidden /> : i + 1}
          </span>
          {label}
        </li>
      ))}
    </ol>
  )
}

export function AddProxy({ disabled }: { disabled: boolean }) {
  const id = useId()
  const [text, setText] = useState('')
  const refresh = useRefreshProxies()
  const add = useMutation({
    gcTime: 0,
    mutationFn: async () => {
      const result = await api<{ added?: number; skipped?: number }>(
        '/api/panel/proxies/import',
        { method: 'POST', body: JSON.stringify({ text: text.trim() }) }
      )
      await refresh()
      if (!result.added)
        throw new Error('未添加代理，请检查格式或是否已在代理池中')
      setText('')
      toast.success(`已添加 ${result.added} 条代理，请确认可用名额`)
    },
  })
  return (
    <div className='space-y-2'>
      <Label htmlFor={id}>粘贴添加代理（SOCKS5 / HTTP）</Label>
      <Textarea
        id={id}
        value={text}
        onChange={(e) => setText(e.target.value)}
        rows={2}
        spellCheck={false}
        autoComplete='off'
        placeholder='每行一条代理地址'
        disabled={disabled || add.isPending}
      />
      <Button
        type='button'
        variant='outline'
        disabled={disabled || !text.trim() || add.isPending}
        onClick={() => add.mutate()}
      >
        添加到代理池
      </Button>
      {add.error ? <p role='alert'>{add.error.message}</p> : null}
    </div>
  )
}
