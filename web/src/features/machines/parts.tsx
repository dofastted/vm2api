import { useState, type ReactNode } from 'react'
import {
  ChevronDown,
  CircleHelp,
  FileCode2,
  Globe,
  Loader2,
  Plug,
  SquareTerminal,
  Unplug,
  UserRound,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { CopyButton } from '@/components/copy-chip'
import type { Guide, GuideStep } from './guide'

/** 一条命令：整条显示，长了就换行，右边复制。 */
export function Command({ text, label }: { text: string; label: string }) {
  return (
    <div className='flex min-w-0 items-start gap-1 rounded-md border bg-muted/50 py-1 ps-3 pe-1 dark:bg-muted/30'>
      <code className='min-w-0 flex-1 py-1 font-mono text-[13px] leading-6 break-all select-all'>
        {text}
      </code>
      <CopyButton text={text} label={label} />
    </div>
  )
}

export function FieldError({ children }: { children: ReactNode }) {
  return children ? (
    <p role='alert' className='text-sm break-words text-destructive'>
      {children}
    </p>
  ) : null
}

/** 正在进行的一句话。 */
export function Working({
  children,
  className,
}: {
  children: ReactNode
  className?: string
}) {
  return (
    <p
      role='status'
      className={cn(
        'flex min-w-0 items-start gap-1.5 text-sm text-[color:var(--select-fg)]',
        className
      )}
    >
      <Loader2
        className='mt-0.5 size-4 shrink-0 animate-spin motion-reduce:animate-none'
        aria-hidden='true'
      />
      <span className='min-w-0 break-words'>{children}</span>
    </p>
  )
}

/** 收起来的一段，打开才渲染里面的内容。 */
export function Fold({
  title,
  icon,
  open = false,
  children,
}: {
  title: ReactNode
  icon?: ReactNode
  /** 变成 true 时自动打开；变回 false 不收起，免得正在改的内容忽然不见。 */
  open?: boolean
  children: ReactNode
}) {
  const [shown, setShown] = useState(open)
  const [asked, setAsked] = useState(open)
  if (asked !== open) {
    setAsked(open)
    if (open) setShown(true)
  }
  return (
    <Collapsible open={shown} onOpenChange={setShown}>
      <CollapsibleTrigger className='flex min-h-9 w-full cursor-pointer items-center gap-2 rounded-md py-1.5 text-start text-sm text-muted-foreground transition-colors outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:min-h-11'>
        {icon}
        {title}
        <ChevronDown
          className={cn(
            'size-4 shrink-0 transition-transform motion-reduce:transition-none',
            shown && 'rotate-180'
          )}
          aria-hidden='true'
        />
      </CollapsibleTrigger>
      <CollapsibleContent className='pt-2 pb-3'>{children}</CollapsibleContent>
    </Collapsible>
  )
}

const ICON: Record<GuideStep['icon'], typeof Globe> = {
  web: Globe,
  plug: Plug,
  terminal: SquareTerminal,
  file: FileCode2,
  user: UserRound,
  off: Unplug,
}

const WAITING = {
  boot: '系统正在启动。SSH 有响应后，登录命令会出现在这里，不用刷新。',
  unread: 'SSH 有响应后，这里会给出登录命令。',
}

/** 建好后怎么用：命令和地址都能直接复制，常见问题收在下面。 */
export function HowTo({ guide, wide }: { guide: Guide; wide?: boolean }) {
  return (
    <div className='space-y-4'>
      {guide.waiting === 'stuck' ? (
        <p
          role='status'
          className='text-sm text-pretty text-[color:var(--status-caution)]'
        >
          开机超过 5 分钟，SSH
          还没响应，所以先不给登录命令。看看日志里有没有报错，或者重启试试。
        </p>
      ) : guide.waiting ? (
        <Working>{WAITING[guide.waiting]}</Working>
      ) : null}
      <ul
        className={cn(
          'grid gap-x-10 gap-y-5',
          wide && guide.steps.length > 1 && '@5xl/content:grid-cols-2'
        )}
      >
        {guide.steps.map((s) => {
          const Icon = ICON[s.icon]
          return (
            <li key={s.title + s.copy} className='flex min-w-0 gap-3'>
              <Icon
                className='mt-0.5 size-4 shrink-0 text-[color:var(--m-mem)]'
                aria-hidden='true'
              />
              <div className='min-w-0 flex-1 space-y-1.5'>
                <p className='text-sm font-medium'>{s.title}</p>
                {s.copy ? (
                  <Command
                    text={s.copy}
                    label={
                      s.icon === 'terminal' || s.icon === 'file'
                        ? '复制命令'
                        : '复制地址'
                    }
                  />
                ) : null}
                {s.text ? (
                  <p className='text-sm text-muted-foreground'>{s.text}</p>
                ) : null}
              </div>
            </li>
          )
        })}
      </ul>
      {guide.help.length ? (
        <div>
          {guide.help.map((h) => (
            <Fold
              key={h.q}
              title={h.q}
              icon={<CircleHelp className='size-4' aria-hidden='true' />}
            >
              <p className='text-sm text-muted-foreground'>{h.a}</p>
            </Fold>
          ))}
        </div>
      ) : null}
    </div>
  )
}
