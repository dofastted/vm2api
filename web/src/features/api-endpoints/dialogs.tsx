import { type FormEvent, type ReactNode, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { ApiEndpoint, ApiKeyEntry } from '@/types/panel-api-endpoints'
import type { ApiKeyItem } from '@/types/panel-keys'
import type { VmProxySnap } from '@/types/panel-vm'
import { TriangleAlert } from 'lucide-react'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  agoText,
  channelName,
  droppedText,
  keyProxy,
  keysError,
  keysOf,
  modelNames,
  parseKeys,
  protocolOf,
  PROTOCOLS,
  selectableProxies,
  type TestResult,
} from './channel-model'
import { FAILS, sentence } from './failures'
import {
  ClientConfigBox,
  Field,
  FieldError,
  Picker,
  ProxyPicker,
  Spinner,
  TextInput,
} from './parts'
import { addKeys, failureOf, revealCaller, type TestContent } from './requests'

function Shell({
  title,
  desc,
  wide,
  busy,
  onClose,
  children,
}: {
  title: string
  desc?: string
  wide?: boolean
  /** 正在写入时不让关，免得不知道写到哪了。 */
  busy?: boolean
  onClose: () => void
  children: ReactNode
}) {
  return (
    <Dialog open onOpenChange={(open) => !open && !busy && onClose()}>
      <DialogContent
        className={wide ? 'text-[13px] sm:max-w-xl' : 'text-[13px] sm:max-w-md'}
        {...(desc ? {} : { 'aria-describedby': undefined })}
      >
        <DialogHeader className='text-start'>
          <DialogTitle>{title}</DialogTitle>
          {desc ? <DialogDescription>{desc}</DialogDescription> : null}
        </DialogHeader>
        {children}
      </DialogContent>
    </Dialog>
  )
}

function Warning({ children }: { children: ReactNode }) {
  return (
    <p className='flex gap-2 rounded-md bg-[var(--status-warn-bg)] px-3 py-2.5 text-foreground'>
      <TriangleAlert
        aria-hidden
        className='mt-0.5 size-4 shrink-0 text-[var(--status-warn)]'
      />
      <span>{children}</span>
    </p>
  )
}

/** 一次粘贴多把，逐把添加。中途失败时框里只留下还没加上的。 */
export function AddKeysDialog({
  ep,
  proxies,
  onDone,
  onClose,
}: {
  ep: ApiEndpoint
  proxies: VmProxySnap[] | undefined
  /** 每次真的加上了几把就通知一次，包括中途失败。 */
  onDone: (added: number, dropped: string, finished: boolean) => void
  onClose: () => void
}) {
  const [text, setText] = useState('')
  const [proxyId, setProxyId] = useState('')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const parsed = parseKeys(text)
  const dropped = droppedText(parsed)
  const hint = PROTOCOLS[protocolOf(ep)].keyHint
  const known = new Set(keysOf(ep).map((k) => k.key_suffix))
  const same = parsed.list.map((k) => k.slice(-4)).filter((t) => known.has(t))

  async function submit(event: FormEvent) {
    event.preventDefault()
    if (busy) return
    const bad = keysError(parsed)
    setError(bad)
    if (bad) return
    setBusy(true)
    const { added, error: failed } = await addKeys(ep.id, parsed.list, proxyId)
    setBusy(false)
    if (!failed) return onDone(added, dropped, true)
    const rest = parsed.list.slice(added)
    setText(rest.join('\n'))
    setError(
      `加到第 ${added + 1} 把时失败：${sentence(failureOf(failed).raw)}${
        added ? `前 ${added} 把已经加上，` : ''
      }框里是还没加的 ${rest.length} 把，可以接着加。`
    )
    if (added) onDone(added, dropped, false)
  }

  return (
    <Shell title='添加上游密钥' busy={busy} onClose={onClose}>
      <form
        autoComplete='off'
        className='grid gap-4'
        noValidate
        onSubmit={submit}
      >
        <Field
          id='add-keys'
          label='上游 API Key，一行一把'
          error={error}
          hint={
            parsed.list.length
              ? `认出 ${parsed.list.length} 把${dropped ? `，去掉了 ${dropped}` : ''}${
                  parsed.bad.length
                    ? `，第 ${parsed.bad.join('、')} 行不像密钥`
                    : ''
                }`
              : '可以一次粘贴多把'
          }
        >
          <Textarea
            id='add-keys'
            autoFocus
            rows={5}
            spellCheck={false}
            disabled={busy}
            value={text}
            placeholder={`${hint}\n${hint}`}
            aria-invalid={error ? true : undefined}
            aria-describedby='add-keys-note'
            className='max-h-60 min-h-28 font-mono'
            onChange={(e) => {
              setText(e.target.value)
              setError('')
            }}
          />
        </Field>
        {same.length ? (
          <p className='text-xs text-muted-foreground'>
            {same.length} 把的尾号和已有的一样（{same.join('、')}
            ），可能已经加过，确认一下。
          </p>
        ) : null}
        <Field id='add-proxy' label='这几把走哪个代理' hint='加完可以逐把改'>
          <ProxyPicker
            id='add-proxy'
            disabled={busy}
            current={keyProxy({ proxy_id: proxyId }, proxies)}
            proxies={selectableProxies(proxies)}
            onChange={setProxyId}
          />
        </Field>
        <DialogFooter>
          <Button
            type='button'
            variant='outline'
            className='max-md:h-11'
            disabled={busy}
            onClick={onClose}
          >
            取消
          </Button>
          <Button type='submit' className='max-md:h-11' loading={busy}>
            {parsed.list.length ? `添加 ${parsed.list.length} 把` : '添加'}
          </Button>
        </DialogFooter>
      </form>
    </Shell>
  )
}

export function TestDetailDialog({
  apiKey,
  result,
  now,
  onClose,
}: {
  apiKey: ApiKeyEntry
  result: TestResult
  now: number
  onClose: () => void
}) {
  const rows: [string, string][] = [
    ['时间', agoText(result.at, now)],
    ['模型', result.model],
    ['线路', result.route || '绑定的代理当时不可用'],
    [
      '结果',
      result.ok
        ? `HTTP ${result.status} · ${result.ms} 毫秒`
        : `${FAILS[result.kind ?? 'other'].title}${
            result.status ? ` · HTTP ${result.status}` : ''
          }`,
    ],
  ]
  if (result.ok && result.text) rows.push(['回复', result.text])
  const raw = result.ok ? '' : result.raw
  return (
    <Shell title={`尾号 ${apiKey.key_suffix} 的上次测试`} onClose={onClose}>
      <dl className='grid grid-cols-[3rem_minmax(0,1fr)] gap-x-3 gap-y-1.5'>
        {rows.map(([name, value]) => (
          <div key={name} className='contents'>
            <dt className='text-muted-foreground'>{name}</dt>
            <dd className='wrap-anywhere'>{value}</dd>
          </div>
        ))}
      </dl>
      {raw ? (
        <pre className='rounded-md bg-muted p-2.5 font-mono text-xs wrap-anywhere whitespace-pre-wrap'>
          {raw}
        </pre>
      ) : result.ok && result.text ? null : (
        <p className='text-xs text-muted-foreground'>
          上游的原话只在当前页面里保留，刷新后就没了。再测一次能看到。
        </p>
      )}
      <DialogFooter>
        <Button
          type='button'
          variant='outline'
          className='max-md:h-11'
          onClick={onClose}
        >
          关闭
        </Button>
      </DialogFooter>
    </Shell>
  )
}

export function TestContentDialog({
  ep,
  initial,
  onSave,
  onClose,
}: {
  ep: ApiEndpoint
  initial: TestContent
  onSave: (content: TestContent) => void
  onClose: () => void
}) {
  const [model, setModel] = useState(initial.model)
  const [message, setMessage] = useState(initial.message)
  const [max, setMax] = useState(String(initial.max_tokens))
  const [err, setErr] = useState<{
    model?: string
    msg?: string
    max?: string
  }>({})
  const names = modelNames(ep)

  function submit(event: FormEvent) {
    event.preventDefault()
    const n = Number(max.trim())
    const next = {
      model: model.trim() ? '' : '填一个模型名',
      msg: message.trim() ? '' : '写一句话',
      max:
        /^\d+$/.test(max.trim()) && n >= 1 && n <= 8192
          ? ''
          : '填 1 到 8192 之间的整数',
    }
    setErr(next)
    if (next.model || next.msg || next.max) return
    onSave({ model: model.trim(), message: message.trim(), max_tokens: n })
  }

  return (
    <Shell title='测试时发什么' onClose={onClose}>
      <form
        autoComplete='off'
        className='grid gap-4'
        noValidate
        onSubmit={submit}
      >
        <Field
          id='test-model'
          label='模型'
          error={err.model}
          hint='可以选，也可以手填'
        >
          <TextInput
            id='test-model'
            list='test-model-list'
            className='font-mono'
            invalid={!!err.model}
            value={model}
            placeholder={names[0]}
            onChange={(e) => setModel(e.target.value)}
          />
          <datalist id='test-model-list'>
            {names.map((m) => (
              <option key={m} value={m} />
            ))}
          </datalist>
        </Field>
        <Field id='test-message' label='消息' error={err.msg}>
          <TextInput
            id='test-message'
            invalid={!!err.msg}
            value={message}
            onChange={(e) => setMessage(e.target.value)}
          />
        </Field>
        <Field
          id='test-max'
          label='回复最长多少 token'
          error={err.max}
          hint='1 到 8192'
        >
          <TextInput
            id='test-max'
            inputMode='numeric'
            invalid={!!err.max}
            value={max}
            onChange={(e) => setMax(e.target.value)}
          />
        </Field>
        <DialogFooter>
          <Button type='submit' className='max-md:h-11'>
            用这些内容测试
          </Button>
        </DialogFooter>
      </form>
    </Shell>
  )
}

export function ClientConfigDialog({
  ep,
  callers,
  gateway,
  onClose,
}: {
  ep: ApiEndpoint
  callers: ApiKeyItem[]
  gateway: string
  onClose: () => void
}) {
  const [id, setId] = useState(
    (callers.find((k) => k.revealable) ?? callers[0]).id
  )
  const caller = callers.find((k) => k.id === id) ?? callers[0]
  // 原文只在这个窗口开着时留着，关掉就清。
  const secret = useQuery({
    queryKey: ['panel', 'api-keys', caller.id, 'client-config'],
    queryFn: () => revealCaller(caller.id),
    gcTime: 0,
    staleTime: Infinity,
    retry: false,
    meta: { silent: true },
  })
  const name = (k: ApiKeyItem) => k.name || k.id
  return (
    <Shell title='客户端配置' wide onClose={onClose}>
      {callers.length > 1 ? (
        <Field id='config-key' label='用哪把调用密钥'>
          <Picker
            id='config-key'
            value={caller.id}
            onChange={setId}
            options={callers.map((k) => ({ value: k.id, label: name(k) }))}
          />
        </Field>
      ) : (
        <p>用的是调用密钥「{name(caller)}」。</p>
      )}
      {secret.isPending ? (
        <p
          role='status'
          className='flex items-center gap-2 text-muted-foreground'
        >
          <Spinner />
          正在取调用密钥…
        </p>
      ) : (
        <>
          {secret.error ? (
            <FieldError>
              取不到这把调用密钥的原文：{failureOf(secret.error).raw}
              。下面的配置里要自己填上密钥，或者到「密钥」页换新。
            </FieldError>
          ) : null}
          <ClientConfigBox
            protocol={protocolOf(ep)}
            gateway={gateway}
            secret={secret.data ?? ''}
            model={modelNames(ep)[0] ?? ''}
          />
        </>
      )}
    </Shell>
  )
}

export function DeleteKeyDialog({
  ep,
  apiKey,
  busy,
  onReplace,
  onConfirm,
  onClose,
}: {
  ep: ApiEndpoint
  apiKey: ApiKeyEntry
  busy: boolean
  onReplace: () => void
  onConfirm: () => void
  onClose: () => void
}) {
  const last = keysOf(ep).length === 1
  return (
    <ConfirmDialog
      open
      destructive
      isLoading={busy}
      title={last ? '删除最后一把上游密钥？' : '删除上游密钥？'}
      desc={
        <div className='grid gap-3 text-[13px]'>
          <p>
            尾号 <b className='font-mono'>{apiKey.key_suffix}</b>
            ，删掉后不能恢复。{last ? '' : '请求会继续走其他几把。'}
          </p>
          {last ? (
            <Warning>
              这个渠道只有这一把。删掉后渠道还在，但不会再分到请求，直到你添加新的密钥。只是想换一把的话，
              <button
                type='button'
                className='font-medium underline underline-offset-[3px]'
                disabled={busy}
                onClick={onReplace}
              >
                用「换密钥」
              </button>
              就行。
            </Warning>
          ) : null}
        </div>
      }
      cancelBtnText='不删了'
      confirmText='删除密钥'
      handleConfirm={onConfirm}
      onOpenChange={(open) => !open && onClose()}
    />
  )
}

export function DeleteChannelDialog({
  ep,
  callers,
  busy,
  onConfirm,
  onClose,
}: {
  ep: ApiEndpoint
  callers: ApiKeyItem[] | undefined
  busy: boolean
  onConfirm: () => void
  onClose: () => void
}) {
  return (
    <ConfirmDialog
      open
      destructive
      isLoading={busy}
      title={`删除渠道「${channelName(ep)}」？`}
      desc={
        <div className='grid gap-3 text-[13px]'>
          <p>
            渠道、它的 {keysOf(ep).length}{' '}
            把上游密钥和模型列表会一起删掉，不能恢复。
          </p>
          {callers?.length ? (
            <Warning>
              {callers.length} 把调用密钥正在用它：
              {callers
                .slice(0, 5)
                .map((k) => k.name || k.id)
                .join('、')}
              {callers.length > 5 ? ' 等' : ''}
              。删掉后，这些密钥不能再走这个渠道。
            </Warning>
          ) : null}
        </div>
      }
      cancelBtnText='不删了'
      confirmText='删除渠道'
      handleConfirm={onConfirm}
      onOpenChange={(open) => !open && onClose()}
    />
  )
}

export function DiscardDialog({
  onDiscard,
  onClose,
}: {
  onDiscard: () => void
  onClose: () => void
}) {
  return (
    <ConfirmDialog
      open
      title='改动还没保存'
      desc='现在离开，刚才改的内容会丢掉。'
      cancelBtnText='继续编辑'
      confirmText='放弃改动'
      handleConfirm={onDiscard}
      onOpenChange={(open) => !open && onClose()}
    />
  )
}
