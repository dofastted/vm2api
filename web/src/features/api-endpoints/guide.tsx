import {
  type ClipboardEvent,
  type FormEvent,
  type ReactNode,
  useEffect,
  useRef,
  useState,
} from 'react'
import { useQueryClient } from '@tanstack/react-query'
import type {
  ApiEndpoint,
  ApiEndpointAuthScheme,
  ApiEndpointsPayload,
  ApiKeyEntry,
} from '@/types/panel-api-endpoints'
import type { ApiKeyItem } from '@/types/panel-keys'
import type { SchedulerPool } from '@/types/panel-pools'
import type { VmProxySnap } from '@/types/panel-vm'
import {
  Check,
  Circle,
  CircleAlert,
  CircleCheck,
  Eye,
  EyeOff,
  Plus,
  X,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import { maskApiKeyItem } from '@/features/keys/key-format'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import { SCHEDULER_POOLS_KEY } from '@/features/pools/queries'
import {
  AUTH_LABELS,
  channelName,
  checkConnection,
  type ConnectionErrors,
  defaultName,
  droppedText,
  hostOf,
  keyPoolIds,
  keyProxy,
  keysError,
  keysOf,
  modelNames,
  parseKeys,
  type Protocol,
  protocolOf,
  PROTOCOLS,
  selectableProxies,
} from './channel-model'
import { type Failure, type FailKind, FAILS, sentence } from './failures'
import {
  ClientConfigBox,
  FailureNote,
  Field,
  FieldError,
  Picker,
  ProtocolIcon,
  ProxyPicker,
  Spinner,
  TextButton,
  TextInput,
} from './parts'
import { apiEndpointsQueryOptions } from './queries'
import {
  createCaller,
  createChannel,
  createChannelBody,
  failureOf,
  fetchModels,
  joinPool,
  putChannel,
  revealCaller,
  testCaller,
} from './requests'
import {
  type GuideForm,
  newForm,
  readDraft,
  writeDraft,
  writeProgress,
} from './stored'
import type { KeyTests } from './use-key-tests'

type Caller = { id: string; name: string }
type CheckState =
  'run' | { ok: true; note: string } | { ok: false; kind: FailKind }

/** 新建的密钥在这段时间内被网关拒绝，多半是还没同步到。 */
const SYNC_WINDOW = 60_000
const DAYS = [
  { value: '30', label: '30 天' },
  { value: '90', label: '90 天' },
  { value: '365', label: '365 天' },
  { value: '0', label: '永不过期' },
]
const FIXES: Partial<Record<FailKind, string>> = {
  bad_key: '换一把上游密钥',
  unreachable: '改地址或代理',
  proxy_gone: '改代理',
  proxy_off: '改代理',
  proxy_bad: '改代理',
  limit: '看这个渠道的设置',
  bad_model: '改模型',
  other: '看这个渠道的设置',
}

type State = 'todo' | 'now' | 'bad' | 'done'

function Segment({
  index,
  state,
  title,
  sub,
  children,
}: {
  index: number
  state: State
  title: string
  sub: string
  children?: ReactNode
}) {
  const heading = useRef<HTMLHeadingElement>(null)
  const active = state === 'now' || state === 'bad'
  const was = useRef(active)
  // 做到这一步时把焦点放到标题上，读屏也能听到走到哪了。
  useEffect(() => {
    if (active && !was.current) {
      heading.current?.focus({ preventScroll: true })
      heading.current?.scrollIntoView({ block: 'center' })
    }
    was.current = active
  }, [active])
  return (
    <li
      aria-current={active ? 'step' : undefined}
      className={cn(
        "relative grid grid-cols-[1.75rem_minmax(0,1fr)] gap-x-3 pb-6.5 not-last:before:absolute not-last:before:top-7 not-last:before:bottom-0 not-last:before:left-[13px] not-last:before:border-l-2 not-last:before:content-[''] md:gap-x-4",
        state === 'done'
          ? 'not-last:before:border-[var(--status-ok-solid)]'
          : 'not-last:before:border-dashed not-last:before:border-border'
      )}
    >
      <span
        aria-hidden
        className={cn(
          'grid size-7 place-items-center rounded-md border text-xs font-semibold',
          state === 'todo' && 'bg-background text-muted-foreground',
          state === 'now' &&
            'border-select-border bg-select-surface text-select-fg',
          state === 'bad' &&
            'border-transparent bg-[var(--status-bad-bg)] text-[var(--status-bad)]',
          state === 'done' &&
            'border-transparent bg-[var(--status-ok-bg)] text-[var(--status-ok)]'
        )}
      >
        {state === 'done' ? (
          <Check className='size-4' />
        ) : state === 'bad' ? (
          <X className='size-4' />
        ) : (
          index
        )}
      </span>
      <div className='min-w-0'>
        <div className='flex min-h-7 flex-wrap items-baseline gap-x-2.5 pt-0.5'>
          <h2
            ref={heading}
            tabIndex={-1}
            className={cn(
              'text-[15px] outline-none',
              state === 'todo'
                ? 'font-medium text-muted-foreground'
                : 'font-semibold'
            )}
          >
            {title}
          </h2>
          <span className='text-xs text-muted-foreground max-md:text-[13px]'>
            {sub}
          </span>
        </div>
        {children ? (
          <div className='relative grid gap-3.5 bg-background pt-3 max-md:-ms-10 max-md:pt-3.5'>
            {children}
          </div>
        ) : null}
      </div>
    </li>
  )
}

function Pills<T extends string>({
  label,
  name,
  value,
  options,
  disabled,
  onChange,
}: {
  label: string
  name: string
  value: T
  options: { value: T; label: ReactNode }[]
  disabled?: boolean
  onChange: (value: T) => void
}) {
  return (
    <div
      role='radiogroup'
      aria-label={label}
      className='grid auto-cols-fr grid-flow-col overflow-hidden rounded-md border md:inline-grid md:w-fit md:auto-cols-auto'
    >
      {options.map((o) => (
        <label
          key={o.value}
          className='relative flex min-h-9 cursor-pointer items-center justify-center gap-1.5 px-3.5 font-medium not-first:border-s has-checked:bg-select-surface has-checked:text-select-fg has-checked:shadow-[inset_0_0_0_1px_var(--select-border)] has-focus-visible:outline-2 has-focus-visible:-outline-offset-2 has-focus-visible:outline-ring has-disabled:cursor-not-allowed max-md:min-h-11 max-md:px-2'
        >
          <input
            type='radio'
            name={name}
            value={o.value}
            checked={o.value === value}
            disabled={disabled}
            onChange={() => onChange(o.value)}
            className='absolute inset-0 size-full cursor-[inherit] opacity-0'
          />
          {o.label}
        </label>
      ))}
    </div>
  )
}

function CheckLine({
  state,
  label,
}: {
  state: CheckState | null
  label: string
}) {
  return (
    <li className='flex items-center gap-2'>
      {state === 'run' ? (
        <Spinner />
      ) : !state ? (
        <Circle aria-hidden className='size-4 text-muted-foreground' />
      ) : state.ok ? (
        <CircleCheck aria-hidden className='size-4 text-[var(--status-ok)]' />
      ) : (
        <CircleAlert aria-hidden className='size-4 text-[var(--status-bad)]' />
      )}
      <span className={state ? '' : 'text-muted-foreground'}>{label}</span>
      <small className='text-xs text-muted-foreground max-md:text-[13px]'>
        {!state
          ? ''
          : state === 'run'
            ? '正在发消息'
            : state.ok
              ? state.note
              : FAILS[state.kind].short}
      </small>
    </li>
  )
}

export type GuideStart = { epId?: string; keyId?: string; resumed?: boolean }

export function ChannelGuide({
  start,
  endpoints,
  pools,
  apiKeys,
  proxies,
  gateway,
  tests,
  secrets,
  onHome,
  onRestart,
  onFix,
}: {
  start: GuideStart
  endpoints: ApiEndpoint[]
  pools: SchedulerPool[] | undefined
  apiKeys: ApiKeyItem[] | undefined
  proxies: VmProxySnap[] | undefined
  gateway: string
  tests: KeyTests
  /** 这次打开页面后拿到过的调用密钥原文，只在内存里。 */
  secrets: Map<string, string>
  onHome: () => void
  onRestart: () => void
  onFix: (epId: string, callerId: string, replaceKeyId?: string) => void
}) {
  const qc = useQueryClient()
  const [draft] = useState(readDraft)
  const [form, setForm] = useState<GuideForm>(draft ?? newForm())
  const [keyText, setKeyText] = useState('')
  const [multi, setMulti] = useState(false)
  const [show, setShow] = useState(false)
  const [more, setMore] = useState(false)
  const [errors, setErrors] = useState<
    ConnectionErrors & { key?: string; manual?: string }
  >({})
  const [manual, setManual] = useState('')
  const [busy, setBusy] = useState<'connect' | 'caller' | 'test' | null>(null)
  const [fail, setFail] = useState<(Failure & { tail?: string }) | null>(null)
  const abort = useRef<AbortController | null>(null)

  const [epId, setEpId] = useState(start.epId ?? '')
  const ep = endpoints.find((e) => e.id === epId)
  const [callerId, setCallerId] = useState(start.keyId ?? '')
  const [created, setCreated] = useState<(Caller & { at: number }) | null>(null)
  const stored = apiKeys?.find((k) => k.id === callerId)
  // 上次记下的那把可能已经被删了，删了就从生成这一步重来。
  const caller: Caller | null =
    callerId && (!apiKeys || stored || created?.id === callerId)
      ? { id: callerId, name: stored?.name || created?.name || '调用密钥' }
      : null
  const [callerForm, setCallerForm] = useState({
    mode: 'new' as 'new' | 'join',
    name: '',
    days: '30',
    join: '',
  })
  const [callerError, setCallerError] = useState('')
  const [joinError, setJoinError] = useState('')

  const [pickedModel, setModel] = useState('')
  const [upstream, setUpstream] = useState<CheckState | null>(null)
  const [end, setEnd] = useState<CheckState | null>(null)
  const [done, setDone] = useState(false)
  const alive = useRef(true)
  useEffect(() => {
    alive.current = true
    return () => {
      alive.current = false
      abort.current?.abort()
    }
  }, [])

  const step = !ep ? 1 : !caller ? 2 : done ? 4 : 3
  const models = ep ? modelNames(ep) : []
  const model = models.includes(pickedModel) ? pickedModel : (models[0] ?? '')
  const src = PROTOCOLS[form.protocol]
  const parsed = parseKeys(keyText)
  const any = endpoints.length > 0

  // 刷新后能接着做；密钥不记。
  useEffect(() => {
    writeProgress(
      done ? null : { epId: epId || undefined, keyId: callerId || undefined }
    )
  }, [epId, callerId, done])

  function focus(id: string) {
    requestAnimationFrame(() => document.getElementById(id)?.focus())
  }
  function change(patch: Partial<GuideForm>) {
    const next = { ...form, ...patch }
    setForm(next)
    writeDraft(next)
    setErrors((e) => ({
      ...e,
      ...('base_url' in patch ? { base_url: undefined } : {}),
      ...('max' in patch ? { max: undefined } : {}),
    }))
  }
  function changeKey(text: string) {
    setKeyText(text)
    setErrors((e) => ({ ...e, key: undefined }))
  }

  function valid(): boolean {
    const key = keysError(parsed)
    const next = { ...checkConnection(form), key: key || undefined }
    setErrors(next)
    const first = next.key
      ? 'guide-key'
      : next.base_url
        ? 'guide-url'
        : next.max
          ? 'guide-max'
          : ''
    if (first) focus(first)
    return !first
  }

  async function connect() {
    if (busy || !valid()) return
    const ctl = new AbortController()
    abort.current = ctl
    setBusy('connect')
    setFail(null)
    const tail = parsed.list.length > 1 ? parsed.list[0].slice(-4) : undefined
    try {
      const names = await fetchModels(
        form,
        { key: parsed.list[0], proxy_id: form.proxy_id },
        { signal: ctl.signal }
      )
      if (ctl.signal.aborted) return
      if (!names.length) {
        setBusy(null)
        setFail({ kind: 'no_models', raw: 'HTTP 200，模型列表是空的', tail })
        return focus('guide-manual')
      }
      await save(names)
    } catch (error) {
      if (ctl.signal.aborted) return
      setBusy(null)
      setFail({ ...failureOf(error), tail })
    }
  }

  async function save(names: string[]) {
    setBusy('connect')
    try {
      const item = await createChannel(
        createChannelBody(form, parsed.list, names)
      )
      qc.setQueryData<ApiEndpointsPayload>(
        apiEndpointsQueryOptions().queryKey,
        (p) => putChannel(p, item)
      )
      if (!alive.current) return
      writeDraft(null)
      setKeyText('')
      setFail(null)
      setEpId(item.id)
      void qc.invalidateQueries({
        queryKey: apiEndpointsQueryOptions().queryKey,
      })
    } catch (error) {
      const f = failureOf(error)
      if (alive.current)
        setFail({ ...f, kind: 'other', raw: `渠道没保存上：${f.raw}` })
    } finally {
      if (alive.current) setBusy(null)
    }
  }

  function submitConnect(event: FormEvent) {
    event.preventDefault()
    if (fail?.kind !== 'no_models') return void connect()
    if (busy || !valid()) return
    const name = manual.trim()
    if (!name) {
      setErrors((e) => ({
        ...e,
        manual: `填一个模型名，比如 ${src.modelHint}`,
      }))
      return focus('guide-manual')
    }
    void save([name])
  }

  /** 单行框里直接粘贴多把：自动换成一行一把的框。 */
  function pasteMany(event: ClipboardEvent<HTMLInputElement>) {
    const text = event.clipboardData.getData('text')
    if (!/\S\s*\r?\n\s*\S/.test(text)) return
    event.preventDefault()
    setMulti(true)
    changeKey(text.trim())
    focus('guide-key')
  }

  const joinable = (apiKeys ?? []).filter(
    (k) =>
      keyPoolIds(k).length > 0 &&
      k.key_mode !== 'image_only' &&
      k.status !== 'disabled' &&
      (pools ?? []).some((p) => keyPoolIds(k).includes(p.id))
  )
  const joinKey = joinable.find((k) => k.id === callerForm.join)
  const joinPoolOf = (k: ApiKeyItem) => {
    const ids = keyPoolIds(k)
    const main = k.default_pool_id && ids.includes(k.default_pool_id)
    return (pools ?? []).find((p) =>
      main ? p.id === k.default_pool_id : ids.includes(p.id)
    )
  }
  const joinTarget = joinKey && joinPoolOf(joinKey)
  const joinAffects = joinTarget
    ? (apiKeys ?? []).filter((k) => keyPoolIds(k).includes(joinTarget.id))
        .length
    : 0
  const callerName =
    callerForm.name.trim() ||
    (ep ? `${channelName(ep)} 的调用密钥`.slice(0, 60) : '')

  async function submitCaller(event: FormEvent) {
    event.preventDefault()
    if (busy || !ep) return
    const join = callerForm.mode === 'join'
    if (join && !joinTarget) {
      setJoinError('选一把已有的调用密钥')
      return focus('guide-join')
    }
    setBusy('caller')
    setCallerError('')
    try {
      if (join) {
        await joinPool(joinTarget!.id, ep.id)
        setCallerId(joinKey!.id)
      } else {
        const next = await createCaller(ep, {
          name: callerName,
          days: Number(callerForm.days),
        })
        if (next.secret) secrets.set(next.id, next.secret)
        if (!alive.current) return
        setCreated({ id: next.id, name: next.name, at: Date.now() })
        setCallerId(next.id)
      }
    } catch (error) {
      if (alive.current)
        setCallerError(
          join
            ? `没加上：${failureOf(error).raw}`
            : `没生成：${sentence(failureOf(error).raw)}再点一次会接着做，不会多建分组池。`
        )
    } finally {
      void qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY })
      void qc.invalidateQueries({ queryKey: apiKeysQueryOptions().queryKey })
      if (alive.current) setBusy(null)
    }
  }

  /** 先逐把测上游，有一把能用就接着用调用密钥走一遍。 */
  async function test() {
    if (busy || !ep || !caller) return
    setBusy('test')
    setFail(null)
    setEnd(null)
    setUpstream('run')
    const jobs = keysOf(ep)
      .filter((k) => !k.disabled)
      .map((key) => ({ ep, key }))
    const results = await tests.testMany(jobs, { model })
    if (!alive.current) return
    const good = results.filter((r) => r.ok)
    if (!good.length) {
      const first = results[0]
      const f: Failure = first
        ? {
            kind: first.kind ?? 'other',
            raw: first.raw ?? '',
            status: first.status,
          }
        : { kind: 'other', raw: '没有启用的上游密钥' }
      setUpstream({ ok: false, kind: f.kind })
      setFail(f)
      return setBusy(null)
    }
    setUpstream({
      ok: true,
      note:
        jobs.length > 1
          ? good.length === jobs.length
            ? `${jobs.length} 把都可用`
            : `${jobs.length} 把里 ${good.length} 把可用`
          : `${good[0].ms} 毫秒`,
    })
    setEnd('run')
    let secret = secrets.get(caller.id) ?? ''
    if (!secret) {
      try {
        secret = await revealCaller(caller.id)
        secrets.set(caller.id, secret)
      } catch (error) {
        if (!alive.current) return
        setEnd({ ok: false, kind: 'other' })
        setFail({
          kind: 'other',
          raw: `取不到调用密钥的原文，没法替你测：${failureOf(error).raw}`,
        })
        return setBusy(null)
      }
    }
    const fresh =
      created?.id === caller.id && Date.now() - created.at < SYNC_WINDOW
    const reply = await testCaller(protocolOf(ep), secret, model, fresh)
    if (!alive.current) return
    setBusy(null)
    if (reply.ok) {
      setEnd({ ok: true, note: `${reply.ms} 毫秒` })
      return setDone(true)
    }
    setEnd({ ok: false, kind: reply.kind })
    setFail(reply)
  }

  const badKey = (): ApiKeyEntry | undefined =>
    ep && keysOf(ep).find((k) => tests.results[k.id]?.ok === false)
  const callerSecret = caller ? (secrets.get(caller.id) ?? '') : ''
  const state = (n: number): State =>
    step > n
      ? 'done'
      : step === n
        ? fail && fail.kind !== 'syncing'
          ? 'bad'
          : 'now'
        : 'todo'
  const connecting = busy === 'connect'
  const kind = step === 1 ? fail?.kind : undefined
  const urlBase =
    gateway + ((ep ? protocolOf(ep) : form.protocol) === 'openai' ? '/v1' : '')

  return (
    <>
      <header className='flex flex-wrap items-center gap-2 border-b px-4 py-2.5'>
        <h1 className='me-1 text-lg font-semibold'>
          {done
            ? '接通了'
            : ep
              ? `接通「${channelName(ep)}」`
              : any
                ? '添加渠道'
                : '接入你的 API Key'}
        </h1>
        <span className='text-muted-foreground max-md:order-3 max-md:w-full'>
          {done
            ? '复制客户端配置就能用'
            : start.resumed && step > 1
              ? '上次做到这里，接着来'
              : '三步，客户端就能用'}
        </span>
        <span className='ms-auto flex gap-2'>
          {any ? (
            <Button
              type='button'
              variant='outline'
              className='max-md:h-11'
              disabled={!!busy}
              onClick={onHome}
            >
              {done ? '看所有渠道' : ep ? '先离开，以后接着做' : '返回列表'}
            </Button>
          ) : null}
          {done ? (
            <Button
              type='button'
              variant='outline'
              className='max-md:h-11'
              onClick={onRestart}
            >
              <Plus aria-hidden />
              再接一个
            </Button>
          ) : null}
        </span>
      </header>
      <div className='grid grow grid-cols-[minmax(0,1fr)] min-[1600px]:grid-cols-[minmax(0,1fr)_32.5rem]! xl:grid-cols-[minmax(0,1fr)_25rem]'>
        <div className='px-4 pt-4.5 pb-2 md:px-8 md:pt-6 xl:pb-24'>
          <ol className='max-w-[720px] min-[1600px]:mx-auto'>
            <Segment
              index={1}
              state={state(1)}
              title='填上游密钥'
              sub={
                ep
                  ? [
                      channelName(ep),
                      keysOf(ep).length > 1
                        ? `${keysOf(ep).length} 把密钥`
                        : '',
                      `${models.length} 个模型`,
                    ]
                      .filter(Boolean)
                      .join(' · ')
                  : fail
                    ? '没连通'
                    : '自动拿模型列表'
              }
            >
              {step === 1 ? (
                <form
                  autoComplete='off'
                  noValidate
                  className='grid gap-3.5'
                  onSubmit={submitConnect}
                >
                  {draft ? (
                    <p className='text-xs text-muted-foreground max-md:text-[13px]'>
                      上次填的地址还在。密钥没有保存，要重新粘贴。
                    </p>
                  ) : null}
                  <Pills<Protocol>
                    label='上游是哪家'
                    name='guide-protocol'
                    value={form.protocol}
                    disabled={connecting}
                    options={(Object.keys(PROTOCOLS) as Protocol[]).map(
                      (p) => ({
                        value: p,
                        label: (
                          <>
                            <ProtocolIcon protocol={p} />
                            {PROTOCOLS[p].name}
                          </>
                        ),
                      })
                    )}
                    onChange={(protocol) => {
                      const { base_url, auth } = newForm(protocol)
                      change({ protocol, base_url, auth })
                      setFail(null)
                    }}
                  />
                  {multi ? (
                    <Field
                      id='guide-key'
                      label='上游 API Key，一行一把'
                      error={errors.key}
                      hint={
                        parsed.list.length
                          ? `认出 ${parsed.list.length} 把${
                              droppedText(parsed)
                                ? `，去掉了 ${droppedText(parsed)}`
                                : ''
                            }`
                          : '一行一把，都存到这个渠道里'
                      }
                    >
                      <Textarea
                        id='guide-key'
                        rows={5}
                        spellCheck={false}
                        disabled={connecting}
                        aria-invalid={
                          errors.key || kind === 'bad_key' ? true : undefined
                        }
                        aria-describedby='guide-key-note'
                        className='max-h-60 min-h-28 font-mono'
                        placeholder={src.keyHint}
                        value={keyText}
                        onChange={(e) => changeKey(e.target.value)}
                      />
                    </Field>
                  ) : (
                    <Field
                      id='guide-key'
                      label='上游 API Key'
                      error={errors.key}
                      hint='保存后不会再显示出来'
                    >
                      <div className='relative'>
                        <TextInput
                          id='guide-key'
                          type={show ? 'text' : 'password'}
                          className='pe-11 font-mono'
                          disabled={connecting}
                          invalid={!!errors.key || kind === 'bad_key'}
                          placeholder={src.keyHint}
                          value={keyText}
                          onPaste={pasteMany}
                          onChange={(e) => changeKey(e.target.value)}
                        />
                        <Button
                          type='button'
                          size='icon'
                          variant='ghost'
                          className='absolute end-0 top-0 text-muted-foreground max-md:size-11'
                          aria-label={show ? '隐藏密钥' : '显示密钥'}
                          onClick={() => setShow((v) => !v)}
                        >
                          {show ? <EyeOff aria-hidden /> : <Eye aria-hidden />}
                        </Button>
                      </div>
                    </Field>
                  )}
                  {connecting ? null : (
                    <TextButton
                      className='-mt-1.5 justify-self-start text-[13px]'
                      onClick={() => {
                        setMulti((v) => !v)
                        if (multi)
                          changeKey(keyText.trim().split(/\r?\n/)[0] ?? '')
                        focus('guide-key')
                      }}
                    >
                      {multi ? '只填一把' : '有多把？一次粘贴'}
                    </TextButton>
                  )}
                  <div className='grid gap-x-3.5 gap-y-3 sm:grid-cols-2'>
                    <Field
                      id='guide-url'
                      label='上游地址'
                      error={errors.base_url}
                      hint='官方 Key 不用改，中转站换成它的地址'
                    >
                      <TextInput
                        id='guide-url'
                        inputMode='url'
                        className='font-mono text-[13px]'
                        disabled={connecting}
                        invalid={!!errors.base_url || kind === 'unreachable'}
                        value={form.base_url}
                        onChange={(e) => change({ base_url: e.target.value })}
                      />
                    </Field>
                    <Field
                      id='guide-max'
                      label='并发上限'
                      error={errors.max}
                      hint='最多同时处理几个请求，1 到 1024'
                    >
                      <TextInput
                        id='guide-max'
                        inputMode='numeric'
                        disabled={connecting}
                        invalid={!!errors.max}
                        value={form.max}
                        onChange={(e) => change({ max: e.target.value })}
                      />
                    </Field>
                    {more ||
                    kind === 'unreachable' ||
                    kind?.startsWith('proxy_') ? (
                      <Field id='guide-proxy' label='走哪个代理'>
                        <ProxyPicker
                          id='guide-proxy'
                          disabled={connecting}
                          current={keyProxy(
                            { proxy_id: form.proxy_id },
                            proxies
                          )}
                          proxies={selectableProxies(proxies)}
                          onChange={(proxy_id) => change({ proxy_id })}
                        />
                      </Field>
                    ) : null}
                    {more || kind === 'bad_key' ? (
                      <Field id='guide-auth' label='认证方式'>
                        <Picker
                          id='guide-auth'
                          value={form.auth}
                          disabled={connecting || src.auths.length < 2}
                          options={src.auths.map((a) => ({
                            value: a,
                            label: AUTH_LABELS[a],
                          }))}
                          onChange={(v) =>
                            change({ auth: v as ApiEndpointAuthScheme })
                          }
                        />
                      </Field>
                    ) : null}
                    {more ? (
                      <Field id='guide-name' label='渠道名称'>
                        <TextInput
                          id='guide-name'
                          disabled={connecting}
                          placeholder={defaultName(
                            form.protocol,
                            form.base_url
                          )}
                          value={form.name}
                          onChange={(e) => change({ name: e.target.value })}
                        />
                      </Field>
                    ) : null}
                  </div>
                  {fail ? (
                    <FailureNote
                      failure={fail}
                      host={hostOf(form.base_url)}
                      lead={
                        fail.tail
                          ? `用尾号 ${fail.tail} 这把去取的模型列表。`
                          : undefined
                      }
                    />
                  ) : null}
                  {kind === 'no_models' ? (
                    <Field
                      id='guide-manual'
                      label='模型名'
                      error={errors.manual}
                      hint='要和上游后台写的一模一样'
                    >
                      <TextInput
                        id='guide-manual'
                        className='font-mono'
                        disabled={connecting}
                        invalid={!!errors.manual}
                        placeholder={src.modelHint}
                        value={manual}
                        onChange={(e) => {
                          setManual(e.target.value)
                          setErrors((x) => ({ ...x, manual: undefined }))
                        }}
                      />
                    </Field>
                  ) : null}
                  <div className='flex flex-wrap items-center gap-3'>
                    <Button
                      type='submit'
                      size='lg'
                      className='font-semibold max-md:h-12 max-md:w-full'
                      disabled={connecting}
                    >
                      {connecting ? (
                        <>
                          <Spinner />
                          正在获取模型，最多 30 秒
                        </>
                      ) : kind === 'no_models' ? (
                        '用这个模型保存渠道'
                      ) : fail ? (
                        '改好了，再试一次'
                      ) : (
                        '获取模型并保存渠道'
                      )}
                    </Button>
                    {kind === 'no_models' && !connecting ? (
                      <Button
                        type='button'
                        variant='outline'
                        className='max-md:h-11'
                        onClick={() => void connect()}
                      >
                        再获取一次
                      </Button>
                    ) : null}
                    {connecting ? (
                      <TextButton
                        onClick={() => {
                          abort.current?.abort()
                          setBusy(null)
                        }}
                      >
                        停下
                      </TextButton>
                    ) : (
                      <TextButton onClick={() => setMore((v) => !v)}>
                        {more ? '收起代理、认证和名称' : '改代理、认证或名称'}
                      </TextButton>
                    )}
                  </div>
                </form>
              ) : null}
            </Segment>

            <Segment
              index={2}
              state={state(2)}
              title='生成调用密钥'
              sub={caller ? caller.name : step === 2 ? '' : '客户端用它来连'}
            >
              {step === 2 ? (
                <form
                  autoComplete='off'
                  noValidate
                  className='grid gap-3.5'
                  onSubmit={submitCaller}
                >
                  <p>客户端拿调用密钥来连 vm2api，上游密钥不会给出去。</p>
                  {joinable.length ? (
                    <Pills
                      label='怎么用这个渠道'
                      name='guide-caller-mode'
                      value={callerForm.mode}
                      disabled={!!busy}
                      options={[
                        { value: 'new', label: '生成一把新的' },
                        { value: 'join', label: '给已有的调用密钥用' },
                      ]}
                      onChange={(mode) =>
                        setCallerForm((c) => ({ ...c, mode }))
                      }
                    />
                  ) : null}
                  {callerForm.mode === 'join' ? (
                    <Field
                      id='guide-join'
                      label='选一把已有的调用密钥'
                      error={joinError}
                      hint={
                        joinTarget
                          ? `会把渠道加进分组池「${joinTarget.name}」。用这个池的 ${joinAffects} 把调用密钥都能用到它。`
                          : '客户端不用改配置'
                      }
                    >
                      <Picker
                        id='guide-join'
                        placeholder='请选择'
                        value={callerForm.join}
                        invalid={!!joinError}
                        disabled={!!busy}
                        options={joinable.map((k) => ({
                          value: k.id,
                          label: k.name || k.id,
                        }))}
                        onChange={(join) => {
                          setCallerForm((c) => ({ ...c, join }))
                          setJoinError('')
                        }}
                      />
                    </Field>
                  ) : (
                    <div className='grid gap-x-3.5 gap-y-3 sm:grid-cols-2'>
                      <Field
                        id='guide-caller-name'
                        label='调用密钥名称'
                        hint='不填就用灰色这个名字'
                      >
                        <TextInput
                          id='guide-caller-name'
                          maxLength={60}
                          disabled={!!busy}
                          placeholder={callerName}
                          value={callerForm.name}
                          onChange={(e) =>
                            setCallerForm((c) => ({
                              ...c,
                              name: e.target.value,
                            }))
                          }
                        />
                      </Field>
                      <Field
                        id='guide-days'
                        label='多久后过期'
                        hint='以后能在「密钥」页改'
                      >
                        <Picker
                          id='guide-days'
                          value={callerForm.days}
                          disabled={!!busy}
                          options={DAYS}
                          onChange={(days) =>
                            setCallerForm((c) => ({ ...c, days }))
                          }
                        />
                      </Field>
                    </div>
                  )}
                  {callerError ? <FieldError>{callerError}</FieldError> : null}
                  <div className='flex flex-wrap items-center gap-3'>
                    <Button
                      type='submit'
                      size='lg'
                      className='font-semibold max-md:h-12 max-md:w-full'
                      disabled={!!busy}
                    >
                      {busy ? (
                        <>
                          <Spinner />
                          正在处理
                        </>
                      ) : callerForm.mode === 'join' ? (
                        '让这把调用密钥能用它'
                      ) : (
                        '生成调用密钥'
                      )}
                    </Button>
                    {callerForm.mode === 'join' ? null : (
                      <span className='text-xs text-muted-foreground max-md:text-[13px]'>
                        会同时建一个只放这个渠道的分组池，提示词不改写
                      </span>
                    )}
                  </div>
                </form>
              ) : null}
            </Segment>

            <Segment
              index={3}
              state={state(3)}
              title='测试一次'
              sub={
                step === 4
                  ? '通过了'
                  : step === 3
                    ? fail
                      ? '没通过'
                      : ''
                    : '确认真的能用'
              }
            >
              {step >= 3 && ep ? (
                <>
                  {step === 3 ? (
                    <p>先问一次上游，再用调用密钥走一遍。会用掉一点点额度。</p>
                  ) : null}
                  {upstream ? (
                    <ul aria-live='polite' className='grid gap-1.5'>
                      <CheckLine state={upstream} label='上游能回复' />
                      <CheckLine state={end} label='调用密钥能用' />
                    </ul>
                  ) : null}
                  {step === 3 && fail ? (
                    <FailureNote
                      failure={fail}
                      host={hostOf(ep.base_url ?? '')}
                    >
                      {FIXES[fail.kind] ? (
                        <Button
                          type='button'
                          variant='outline'
                          className='max-md:h-11'
                          onClick={() =>
                            onFix(
                              ep.id,
                              callerId,
                              fail.kind === 'bad_key' ? badKey()?.id : undefined
                            )
                          }
                        >
                          {FIXES[fail.kind]}
                        </Button>
                      ) : null}
                    </FailureNote>
                  ) : null}
                  {step === 3 ? (
                    <div className='flex flex-wrap items-center gap-3'>
                      {models.length > 1 ? (
                        <Picker
                          label='用哪个模型测'
                          className='w-60 max-w-full font-mono text-[13px] max-md:w-full'
                          value={model}
                          disabled={!!busy}
                          options={models.map((m) => ({ value: m, label: m }))}
                          onChange={setModel}
                        />
                      ) : null}
                      <Button
                        type='button'
                        size='lg'
                        className='font-semibold max-md:h-12 max-md:w-full'
                        disabled={!!busy || !!tests.batch}
                        onClick={() => void test()}
                      >
                        {busy ? (
                          <>
                            <Spinner />
                            正在测试
                          </>
                        ) : fail ? (
                          '再测一次'
                        ) : (
                          '测试一次'
                        )}
                      </Button>
                    </div>
                  ) : null}
                </>
              ) : null}
            </Segment>
          </ol>
        </div>

        <aside
          aria-labelledby='client-title'
          className='border-t bg-muted/60 px-4 pt-4.5 pb-24 md:px-5 md:pt-6 xl:border-s xl:border-t-0'
        >
          <div className='grid max-w-[720px] gap-3 xl:sticky xl:top-[calc(var(--app-header-height)+1.5rem)]'>
            <h2 id='client-title' className='text-sm font-semibold'>
              客户端要填的
            </h2>
            {done && ep ? (
              <ClientConfigBox
                protocol={protocolOf(ep)}
                gateway={gateway}
                secret={callerSecret}
                model={model}
              />
            ) : (
              <>
                <p className='text-muted-foreground'>
                  每做完一步，这里就多填一项。
                </p>
                <dl className='grid divide-y overflow-hidden rounded-md border bg-card'>
                  <FillLine label='地址' value={urlBase} />
                  <FillLine
                    label='密钥'
                    value={
                      caller
                        ? callerSecret ||
                          (stored ? maskApiKeyItem(stored) : '已有')
                        : ''
                    }
                    empty='第 2 步做完就有'
                    fresh={step === 3}
                  />
                  <FillLine
                    label='模型'
                    value={model}
                    empty='第 1 步做完就有'
                    fresh={step === 2}
                  />
                </dl>
                {step === 3 ? (
                  <p className='text-muted-foreground'>
                    测试通过后，这里会变成能直接复制的完整配置。
                  </p>
                ) : null}
              </>
            )}
          </div>
        </aside>
      </div>
    </>
  )
}

function FillLine({
  label,
  value,
  empty,
  fresh,
}: {
  label: string
  value: string
  empty?: string
  /** 刚刚填上的。 */
  fresh?: boolean
}) {
  return (
    <div
      className={cn(
        'grid min-h-10 grid-cols-[2.75rem_minmax(0,1fr)_auto] items-center gap-2.5 px-3 py-1',
        value && fresh && 'bg-[var(--status-ok-bg)]'
      )}
    >
      <dt className='text-xs text-muted-foreground'>{label}</dt>
      <dd
        className={cn(
          'min-w-0 font-mono text-xs wrap-anywhere',
          !value && 'text-[var(--text-tertiary)]'
        )}
      >
        {value || empty}
      </dd>
      {value ? (
        <Check aria-hidden className='size-3.5 text-[var(--status-ok)]' />
      ) : null}
    </div>
  )
}
