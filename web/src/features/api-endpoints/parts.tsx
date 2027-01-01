import {
  createContext,
  type ReactNode,
  useContext,
  useEffect,
  useMemo,
  useState,
} from 'react'
import type { VmProxySnap } from '@/types/panel-vm'
import { ChevronDown, CircleAlert, Copy, Loader2 } from 'lucide-react'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { cn } from '@/lib/utils'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { KeyPlatformIcon } from '@/features/keys/key-icons'
import type { ProxyAction, ProxyChoice } from '@/features/proxies/proxy-choices'
import { ProxySelect } from '@/features/proxies/proxy-select'
import {
  channelProxyChoices,
  clockText,
  CUSTOM,
  DIRECT,
  type KeyProxy,
  type Protocol,
  PROTOCOLS,
  proxyValue,
  type Status,
  type Tone,
} from './channel-model'
import { clientConfigs } from './client-config'
import { type Failure, FAILS, SOFT_FAILS } from './failures'

const TONES: Record<Tone, string> = {
  ok: 'bg-[var(--status-ok-bg)] text-[var(--status-ok)]',
  warn: 'bg-[var(--status-warn-bg)] text-[var(--status-warn)]',
  caution: 'bg-[var(--status-caution-bg)] text-[var(--status-caution)]',
  bad: 'bg-[var(--status-bad-bg)] text-[var(--status-bad)]',
  none: 'bg-[var(--status-none-bg)] text-[var(--status-none)]',
}

const BRANDS: Record<Protocol, string> = {
  anthropic: 'text-[var(--vendor-anthropic)]',
  openai: 'text-foreground',
  gemini: 'text-[var(--vendor-google)]',
}

export function ProtocolIcon({
  protocol,
  className,
}: {
  protocol: Protocol
  className?: string
}) {
  return (
    <KeyPlatformIcon
      platform={PROTOCOLS[protocol].platform}
      className={cn('size-4 shrink-0', BRANDS[protocol], className)}
    />
  )
}

export function Spinner() {
  return (
    <Loader2
      aria-hidden
      className='size-4 animate-spin motion-reduce:animate-none'
    />
  )
}

function Countdown({ until }: { until: number }) {
  const now = useNow(1000)
  return <span className='tabular-nums'>{clockText(until - now)}</span>
}

export function StatusTag({ status }: { status: Status }) {
  return (
    <span
      className={cn(
        'inline-flex w-fit items-center gap-1 rounded-sm px-1.5 py-0.5 text-xs font-medium whitespace-nowrap',
        TONES[status.tone]
      )}
    >
      {status.label}
      {status.until ? <Countdown until={status.until} /> : null}
    </span>
  )
}

export function TextButton({
  className,
  ...props
}: React.ComponentProps<'button'>) {
  return (
    <button
      type='button'
      className={cn(
        'relative rounded-sm font-medium text-select-fg underline decoration-current/35 underline-offset-[3px] outline-none hover:decoration-current focus-visible:ring-2 focus-visible:ring-ring disabled:opacity-50 pointer-coarse:after:absolute pointer-coarse:after:inset-x-0 pointer-coarse:after:-inset-y-3',
        className
      )}
      {...props}
    />
  )
}

export function FieldError({
  id,
  children,
}: {
  id?: string
  children: ReactNode
}) {
  return (
    <p
      id={id}
      className='flex items-start gap-1 text-xs text-[var(--status-bad)] max-md:text-[13px]'
    >
      <CircleAlert aria-hidden className='mt-px size-3.5 shrink-0' />
      <span>{children}</span>
    </p>
  )
}

export function Field({
  id,
  label,
  hint,
  error,
  className,
  children,
}: {
  id: string
  label: string
  hint?: ReactNode
  error?: string
  className?: string
  children: ReactNode
}) {
  return (
    <div className={cn('grid min-w-0 content-start gap-1.5', className)}>
      <Label htmlFor={id} className='text-xs max-md:text-[13px]'>
        {label}
      </Label>
      {children}
      {error ? (
        <FieldError id={`${id}-note`}>{error}</FieldError>
      ) : hint ? (
        <p
          id={`${id}-note`}
          className='text-xs text-muted-foreground max-md:text-[13px]'
        >
          {hint}
        </p>
      ) : null}
    </div>
  )
}

export function TextInput({
  id,
  invalid,
  className,
  ...props
}: React.ComponentProps<typeof Input> & { id: string; invalid?: boolean }) {
  return (
    <Input
      id={id}
      spellCheck={false}
      aria-invalid={invalid || undefined}
      aria-describedby={`${id}-note`}
      className={cn('max-md:h-11', className)}
      {...props}
    />
  )
}

export function Picker({
  id,
  value,
  onChange,
  options,
  placeholder,
  disabled,
  invalid,
  label,
  className,
}: {
  id?: string
  value: string
  onChange: (value: string) => void
  options: { value: string; label: string; disabled?: boolean }[]
  placeholder?: string
  disabled?: boolean
  invalid?: boolean
  label?: string
  className?: string
}) {
  return (
    <Select value={value} onValueChange={onChange} disabled={disabled}>
      <SelectTrigger
        id={id}
        aria-label={label}
        aria-invalid={invalid || undefined}
        className={cn(
          'w-full min-w-0 max-md:h-11! [&>span]:truncate',
          className
        )}
      >
        <SelectValue placeholder={placeholder} />
      </SelectTrigger>
      <SelectContent className='max-w-[calc(100vw-2rem)]'>
        {options.map((o) => (
          <SelectItem
            key={o.value}
            value={o.value}
            disabled={o.disabled}
            className='max-md:min-h-11'
          >
            {o.label}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  )
}

type ChannelPool = {
  choices: ProxyChoice[]
  status: 'pending' | 'error' | 'success'
}
const PoolContext = createContext<ChannelPool>({
  choices: [],
  status: 'pending',
})

export function ChannelProxyProvider({
  proxies,
  status,
  children,
}: {
  proxies?: VmProxySnap[]
  status: ChannelPool['status']
  children: ReactNode
}) {
  const value = useMemo(
    () => ({ choices: channelProxyChoices(proxies), status }),
    [proxies, status]
  )
  return <PoolContext value={value}>{children}</PoolContext>
}

export function ProxyPicker({
  current,
  label = '走哪个代理',
  onChange,
  ...props
}: {
  current: KeyProxy
  onChange: (proxyId: string) => void
  id?: string
  label?: string
  disabled?: boolean
  className?: string
}) {
  const { choices, status } = useContext(PoolContext)
  const actions: ProxyAction[] = [{ id: DIRECT, label: '直连' }]
  const value = proxyValue(current)
  if (current.kind === 'custom')
    actions.push({ id: CUSTOM, label: '自定义地址' })
  if (current.kind === 'gone')
    actions.push({ id: value, label: '已删除的代理', reason: '请重新选择' })
  if (current.kind === 'off' && !choices.some((p) => p.id === value))
    actions.push({ id: value, label: current.label, reason: '已停用' })
  return (
    <ProxySelect
      label={label}
      value={value}
      currentId={value}
      choices={choices}
      actions={actions}
      status={status}
      onChange={(next) => {
        if (next !== value && next !== CUSTOM)
          onChange(next === DIRECT ? '' : next)
      }}
      {...props}
    />
  )
}

function RawText({ text }: { text: string }) {
  return (
    <details className='group text-xs'>
      <summary className='inline-flex min-h-6 cursor-pointer list-none items-center gap-1 rounded-sm underline underline-offset-[3px] outline-none focus-visible:ring-2 focus-visible:ring-ring max-md:min-h-11 [&::-webkit-details-marker]:hidden'>
        看原始返回
        <ChevronDown
          aria-hidden
          className='size-3.5 transition-transform group-open:rotate-180 motion-reduce:transition-none'
        />
      </summary>
      <pre className='mt-1 rounded-md bg-card p-2 font-mono text-xs wrap-anywhere whitespace-pre-wrap'>
        {text}
      </pre>
    </details>
  )
}

export function FailureNote({
  failure,
  host,
  lead,
  children,
}: {
  failure: Failure
  host: string
  lead?: string
  children?: ReactNode
}) {
  const text = FAILS[failure.kind]
  const soft = SOFT_FAILS.includes(failure.kind)
  return (
    <div
      role='alert'
      className={cn(
        'grid gap-2.5 rounded-md px-3.5 py-3',
        soft ? 'bg-[var(--status-caution-bg)]' : 'bg-[var(--status-bad-bg)]'
      )}
    >
      <div className='flex gap-2.5'>
        <CircleAlert
          aria-hidden
          className={cn(
            'mt-0.5 size-4 shrink-0',
            soft ? 'text-[var(--status-caution)]' : 'text-[var(--status-bad)]'
          )}
        />
        <div className='grid min-w-0 gap-1'>
          <h3 className='font-semibold'>{text.title}</h3>
          {lead || text.why(host) ? (
            <p>
              {lead}
              {text.why(host)}
            </p>
          ) : null}
          {failure.kind === 'other' ? (
            <p className='wrap-anywhere'>返回的是：{failure.raw}</p>
          ) : (
            <p className='font-medium'>{text.todo}</p>
          )}
        </div>
      </div>
      {children ? (
        <div className='flex flex-wrap items-center gap-2'>{children}</div>
      ) : null}
      {failure.kind === 'other' ? null : <RawText text={failure.raw} />}
    </div>
  )
}

export function ClientConfigBox(props: {
  protocol: Protocol
  gateway: string
  secret: string
  model: string
}) {
  const configs = clientConfigs(props)
  const [tab, setTab] = useState(configs[0].id)
  const current = configs.find((c) => c.id === tab) ?? configs[0]
  useEffect(() => {
    if (current.id !== tab) setTab(current.id)
  }, [current.id, tab])
  const what = current.id === 'other' ? '这三项' : ` ${current.label} 配置`
  return (
    <Tabs
      value={current.id}
      onValueChange={setTab}
      className='min-w-0 gap-0 overflow-hidden rounded-md border bg-card'
    >
      <TabsList
        aria-label='客户端'
        className='h-auto w-full rounded-none border-b sm:justify-start'
      >
        {configs.map((c) => (
          <TabsTrigger
            key={c.id}
            value={c.id}
            className='min-h-8 flex-none px-3 text-[13px] max-md:min-h-11'
          >
            {c.label}
          </TabsTrigger>
        ))}
      </TabsList>
      {configs.map((c) => (
        <TabsContent key={c.id} value={c.id} className='grid gap-2 p-3'>
          <p className='text-xs text-muted-foreground max-md:text-[13px]'>
            {c.where}
          </p>
          <pre
            tabIndex={0}
            className='rounded-sm font-mono text-xs leading-relaxed wrap-anywhere whitespace-pre-wrap outline-none focus-visible:ring-2 focus-visible:ring-ring'
          >
            {c.code}
          </pre>
        </TabsContent>
      ))}
      <Button
        type='button'
        className='mx-3 mb-3 w-fit max-md:h-11'
        onClick={async () => {
          if (await copyText(current.code))
            toast.success(
              current.id === 'other'
                ? '三项已复制'
                : `${current.label} 配置已复制`
            )
          else toast.error('浏览器不让写剪贴板，请选中上面的文字复制')
        }}
      >
        <Copy aria-hidden />
        复制{what}
      </Button>
    </Tabs>
  )
}
