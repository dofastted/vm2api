import { type FormEvent, useRef, useState } from 'react'
import type { ApiEndpoint, ApiKeyEntry } from '@/types/panel-api-endpoints'
import { Ellipsis, Plus } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  agoText,
  type channelHealth,
  countText,
  type Health,
  hostOf,
  keyProxy,
  keysOf,
  keyStatus,
  keyUsable,
  parseKeys,
  protocolOf,
  PROTOCOLS,
  selectableProxies,
  type StatusContext,
  type TestResult,
} from './channel-model'
import { FAILS, type FailKind, rowReason } from './failures'
import {
  FieldError,
  ProxyPicker,
  Spinner,
  StatusTag,
  TextButton,
  TextInput,
} from './parts'

export type KeyActions = {
  test: (key: ApiKeyEntry) => void
  testAll: () => void
  add: () => void
  /** 返回失败原因，成功时为空。 */
  replace: (key: ApiKeyEntry, value: string) => Promise<string>
  toggle: (key: ApiKeyEntry) => void
  setProxy: (key: ApiKeyEntry, proxyId: string) => void
  detail: (key: ApiKeyEntry) => void
  remove: (key: ApiKeyEntry) => void
  content: () => void
}

const JUST_NOW = 120_000

function resultText(r: TestResult, now: number): string {
  return [
    r.ok ? `${r.ms} 毫秒` : '',
    r.route,
    agoText(r.at, now),
    r.trial ? '用的是没保存的地址' : '',
  ]
    .filter(Boolean)
    .join(' · ')
}

function ReplaceForm({
  apiKey,
  hint,
  onReplace,
  onClose,
}: {
  apiKey: ApiKeyEntry
  hint: string
  onReplace: KeyActions['replace']
  onClose: () => void
}) {
  const [value, setValue] = useState('')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const id = `replace-${apiKey.id}`

  async function submit(event: FormEvent) {
    event.preventDefault()
    if (busy) return
    const parsed = parseKeys(value)
    if (parsed.list.length !== 1 || parsed.bad.length)
      return setError(
        parsed.list.length > 1
          ? '这里只换一把，多把用「添加密钥」'
          : '粘贴一把完整的 API Key'
      )
    setBusy(true)
    const failed = await onReplace(apiKey, parsed.list[0])
    setBusy(false)
    if (failed) setError(failed)
    else onClose()
  }

  return (
    <form
      autoComplete='off'
      noValidate
      onSubmit={submit}
      onKeyDown={(e) => e.key === 'Escape' && !busy && onClose()}
      className='col-span-full flex flex-wrap gap-2 py-1'
    >
      <label htmlFor={id} className='sr-only'>
        新的上游 API Key
      </label>
      <TextInput
        id={id}
        type='password'
        autoFocus
        className='min-w-0 flex-[1_1_14rem] font-mono'
        placeholder={hint}
        disabled={busy}
        invalid={!!error}
        value={value}
        onChange={(e) => {
          setValue(e.target.value)
          setError('')
        }}
      />
      <Button type='submit' className='max-md:h-11' loading={busy}>
        换上
      </Button>
      <Button
        type='button'
        variant='outline'
        className='max-md:h-11'
        disabled={busy}
        onClick={onClose}
      >
        取消
      </Button>
      <div className='basis-full'>
        {error ? (
          <FieldError id={`${id}-note`}>{error}</FieldError>
        ) : (
          <p id={`${id}-note`} className='text-xs text-muted-foreground'>
            代理和其他设置不变
          </p>
        )}
      </div>
    </form>
  )
}

function KeyRow({
  ep,
  apiKey,
  ctx,
  health,
  busy,
  replacing,
  onReplacing,
  actions,
}: {
  ep: ApiEndpoint
  apiKey: ApiKeyEntry
  ctx: StatusContext
  health: ReturnType<typeof channelHealth>
  busy: boolean
  replacing: boolean
  onReplacing: (on: boolean) => void
  actions: KeyActions
}) {
  // 选了「换密钥」后焦点要留在输入框里，不能被菜单收回去。
  const keepFocus = useRef(false)
  const status = keyStatus(apiKey, ctx)
  const result = ctx.results[apiKey.id] as TestResult | undefined
  const tail = apiKey.key_suffix || '????'
  const protocol = protocolOf(ep)
  const proxy = keyProxy(apiKey, ctx.proxies)
  // 只有一把时，状态已经写在渠道名旁边，不重复。
  const same = keysOf(ep).length === 1 && health.label === status.label
  const cooledOk =
    status.id === 'cool' && result?.ok && ctx.now - result.at < JUST_NOW
  const why =
    status.id in FAILS
      ? rowReason(status.id as FailKind, {
          raw: result?.raw,
          relay:
            hostOf(ep.base_url ?? '') !== hostOf(PROTOCOLS[protocol].url) &&
            ep.auth_scheme !== 'authorization_bearer',
        })
      : cooledOk
        ? '测试通过了，但冷却要到点才结束，不会提前。'
        : ''
  const startReplace = () => {
    keepFocus.current = true
    onReplacing(true)
  }

  return (
    <li
      data-key-row={apiKey.id}
      className='grid grid-cols-[auto_minmax(0,1fr)_auto_2.25rem] items-center gap-x-3 gap-y-1.5 border-t py-2.5 ps-3.5 pe-2 @[660px]:grid-cols-[5.25rem_7.5rem_14rem_minmax(0,1fr)_auto_2.25rem] @[660px]:py-1.5'
    >
      <span
        className={cn(
          'font-mono font-semibold whitespace-nowrap',
          apiKey.disabled && 'text-muted-foreground'
        )}
      >
        <span className='sr-only'>尾号</span>
        <span
          aria-hidden
          className='me-1 font-normal tracking-[-1px] text-[var(--text-tertiary)]'
        >
          ••••
        </span>
        {tail}
      </span>
      <span className='min-w-0'>
        {same ? null : <StatusTag status={status} />}
      </span>
      <span className='col-span-full row-start-2 flex min-w-0 items-center gap-2 @[480px]:col-span-2 @[660px]:col-span-1 @[660px]:row-start-auto'>
        <span
          aria-hidden
          className='text-xs whitespace-nowrap text-muted-foreground max-md:text-[13px]'
        >
          代理
        </span>
        <ProxyPicker
          short
          label={`尾号 ${tail} 走哪个代理`}
          className='h-8! flex-1 px-2.5 text-[13px]'
          disabled={busy}
          current={proxy}
          proxies={selectableProxies(ctx.proxies)}
          onChange={(id) => actions.setProxy(apiKey, id)}
        />
      </span>
      <span
        aria-live='polite'
        className='col-span-full row-start-3 text-xs text-muted-foreground tabular-nums empty:hidden max-md:text-[13px] @[480px]:col-span-2 @[480px]:row-start-2 @[480px]:text-end @[660px]:col-span-1 @[660px]:row-start-auto @[660px]:block! @[660px]:text-start'
      >
        {status.id === 'off' ? (
          <>
            不会分到请求{' '}
            <TextButton disabled={busy} onClick={() => actions.toggle(apiKey)}>
              启用
            </TextButton>
          </>
        ) : result &&
          status.id !== 'testing' &&
          status.id !== 'proxy_gone' &&
          status.id !== 'proxy_off' ? (
          resultText(result, ctx.now)
        ) : null}
      </span>
      <Button
        type='button'
        size='sm'
        variant='outline'
        className='col-start-3 row-start-1 max-md:h-11 @[660px]:col-start-auto @[660px]:row-start-auto'
        aria-label={`测试尾号 ${tail}`}
        disabled={status.id === 'testing'}
        onClick={() => actions.test(apiKey)}
      >
        {status.id === 'testing' && status.label !== '排队中' ? (
          <Spinner />
        ) : null}
        测试
      </Button>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button
            type='button'
            size='icon'
            variant='ghost'
            className='col-start-4 row-start-1 text-muted-foreground max-md:h-11 @[660px]:col-start-auto @[660px]:row-start-auto'
            aria-label={`尾号 ${tail} 的更多操作`}
          >
            <Ellipsis aria-hidden />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent
          align='end'
          className='min-w-44 max-md:[&_[role=menuitem]]:min-h-11'
          onCloseAutoFocus={(e) => {
            if (keepFocus.current) e.preventDefault()
            keepFocus.current = false
          }}
        >
          <DropdownMenuItem onSelect={startReplace}>换密钥</DropdownMenuItem>
          <DropdownMenuItem
            disabled={busy}
            onSelect={() => actions.toggle(apiKey)}
          >
            {apiKey.disabled ? '启用' : '停用'}
          </DropdownMenuItem>
          {result ? (
            <DropdownMenuItem onSelect={() => actions.detail(apiKey)}>
              看上次测试的详情
            </DropdownMenuItem>
          ) : null}
          <DropdownMenuSeparator />
          <DropdownMenuItem
            variant='destructive'
            onSelect={() => actions.remove(apiKey)}
          >
            删除
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      {why && !replacing ? (
        <p
          className={cn(
            'col-span-full pb-1 text-[13px] wrap-anywhere',
            !cooledOk && 'text-[var(--status-bad)]'
          )}
        >
          {why}
          {status.id === 'bad_key' ? (
            <TextButton
              className='ms-1 font-semibold text-inherit'
              onClick={() => onReplacing(true)}
            >
              换密钥
            </TextButton>
          ) : null}
        </p>
      ) : null}
      {proxy.kind === 'custom' ? (
        <p className='col-span-full pb-1 text-xs wrap-anywhere text-muted-foreground max-md:text-[13px]'>
          走的是直接填进来的地址 {proxy.address}
          ，不在代理页里。选了别的代理或直连后，这个地址会清掉。
        </p>
      ) : null}
      {replacing ? (
        <ReplaceForm
          apiKey={apiKey}
          hint={PROTOCOLS[protocol].keyHint}
          onReplace={actions.replace}
          onClose={() => onReplacing(false)}
        />
      ) : null}
    </li>
  )
}

/** 密钥列表上面最多只有一句话：有情况说情况，没情况说多把怎么用。 */
function listNote(ep: ApiEndpoint, health: Health): string {
  const many = keysOf(ep).length > 1
  if (health.id === 'alloff' && !ep.disabled)
    return many ? '密钥都停用了，这个渠道不会分到请求。启用一把就能恢复。' : ''
  if (health.id === 'cool')
    return `上游刚报过错，${many ? '几把都在歇着' : '先歇一会儿'}，到点自动恢复。`
  return many ? '请求轮流用这几把。某一把出错会先歇一会儿，其他的继续。' : ''
}

export function KeyList({
  ep,
  ctx,
  health,
  batch,
  busyKeys,
  model,
  replacing,
  onReplacing,
  actions,
}: {
  ep: ApiEndpoint
  ctx: StatusContext
  health: Health
  batch: { done: number; total: number } | null
  /** 正在保存的那几把。 */
  busyKeys: string[]
  model: string
  replacing: string | null
  onReplacing: (keyId: string | null) => void
  actions: KeyActions
}) {
  const [onlyBad, setOnlyBad] = useState(false)
  const keys = keysOf(ep)
  const active = keys.filter((k) => !k.disabled)
  const isBad = (k: ApiKeyEntry) =>
    !['ok', 'untested', 'testing'].includes(keyStatus(k, ctx).id)
  const bad = keys.filter(isBad).length
  const canFilter = keys.length >= 8 && bad > 0
  const shown = onlyBad && canFilter ? keys.filter(isBad) : keys
  const note = listNote(ep, health)

  return (
    <section
      aria-labelledby='key-list-title'
      className='@container rounded-lg border bg-card'
    >
      <header className='flex flex-wrap items-center gap-2 py-2.5 ps-3.5 pe-3'>
        <h2 id='key-list-title' className='text-sm font-semibold'>
          上游密钥
        </h2>
        {keys.length > 1 ? (
          <span
            className={
              keys.every((k) => keyUsable(k, ctx))
                ? 'text-muted-foreground'
                : 'text-[var(--status-caution)]'
            }
          >
            {countText(ep, ctx)}
          </span>
        ) : null}
        <span className='ms-auto flex gap-2 @max-[480px]:ms-0 @max-[480px]:basis-full @max-[480px]:*:flex-1'>
          {active.length > 1 ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='max-md:h-11'
              disabled={!!batch}
              onClick={actions.testAll}
            >
              {batch ? (
                <>
                  <Spinner />
                  <span className='tabular-nums'>
                    已测 {batch.done} / {batch.total}
                  </span>
                </>
              ) : (
                '全部测试'
              )}
            </Button>
          ) : null}
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='max-md:h-11'
            onClick={actions.add}
          >
            <Plus aria-hidden />
            添加密钥
          </Button>
        </span>
      </header>
      {note || canFilter ? (
        <p className='-mt-1 flex flex-wrap justify-between gap-x-4 gap-y-1 px-3.5 pb-2.5 text-xs text-muted-foreground max-md:text-[13px]'>
          <span>{note}</span>
          {canFilter ? (
            <TextButton
              aria-pressed={onlyBad}
              onClick={() => setOnlyBad((v) => !v)}
            >
              {onlyBad ? `看全部 ${keys.length} 把` : `只看有问题的 ${bad} 把`}
            </TextButton>
          ) : null}
        </p>
      ) : null}
      {keys.length ? (
        <>
          <ul>
            {shown.map((k) => (
              <KeyRow
                key={k.id}
                ep={ep}
                apiKey={k}
                ctx={ctx}
                health={health}
                busy={busyKeys.includes(k.id)}
                replacing={replacing === k.id}
                onReplacing={(on) => onReplacing(on ? k.id : null)}
                actions={actions}
              />
            ))}
          </ul>
          <p className='border-t px-3.5 py-2.5 text-xs text-muted-foreground max-md:text-[13px]'>
            测试会发一条很短的消息
            {model ? (
              <>
                ，用 <span className='font-mono wrap-anywhere'>{model}</span>
              </>
            ) : null}
            。<TextButton onClick={actions.content}>换测试内容</TextButton>
          </p>
        </>
      ) : (
        <p className='border-t px-3.5 pt-5 pb-6'>
          一把都没有，这个渠道不会分到请求。添加一把就能用。
        </p>
      )}
    </section>
  )
}
