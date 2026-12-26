import { type FormEvent, useEffect, useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type {
  ApiEndpoint,
  ApiEndpointAuthScheme,
  ApiEndpointsPayload,
  ApiKeyEntry,
} from '@/types/panel-api-endpoints'
import type { ApiKeyItem } from '@/types/panel-keys'
import type { VmProxySnap } from '@/types/panel-vm'
import { ArrowLeft, ChevronDown, Terminal, Trash2, X } from 'lucide-react'
import { toast } from 'sonner'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import {
  AUTH_LABELS,
  authOf,
  channelHealth,
  channelName,
  checkConnection,
  keysOf,
  keyUsable,
  maxOf,
  modelEntries,
  modelNames,
  PROTOCOLS,
  protocolOf,
  shortProxyLabel,
  type StatusContext,
  trimUrl,
} from './channel-model'
import {
  AddKeysDialog,
  ClientConfigDialog,
  DeleteChannelDialog,
  DeleteKeyDialog,
  TestContentDialog,
  TestDetailDialog,
} from './dialogs'
import { FAILS } from './failures'
import { KeyList } from './key-list'
import {
  Field,
  FieldError,
  Picker,
  ProtocolIcon,
  Spinner,
  StatusTag,
  TextButton,
  TextInput,
} from './parts'
import { apiEndpointsQueryOptions } from './queries'
import {
  deleteChannel,
  deleteKey,
  failureOf,
  fetchModels,
  kindOf,
  patchChannel,
  patchKey,
  putChannel,
  refreshModels,
} from './requests'
import type { KeyTests } from './use-key-tests'

type Edit = {
  name?: string
  base_url?: string
  auth?: ApiEndpointAuthScheme
  max?: string
  models?: string[]
  screening?: boolean
}
type EditErrors = { base_url?: string; max?: string; models?: string }

type DialogState =
  | { type: 'add' | 'content' | 'config' | 'remove' }
  | { type: 'key-detail' | 'key-remove'; key: ApiKeyEntry }

const same = (a: string[], b: string[]) => a.join('\n') === b.join('\n')

export function ChannelDetail({
  ep,
  proxies,
  callers,
  inflight,
  gateway,
  tests,
  ctx,
  openReplace,
  returnToGuide,
  onResume,
  onDirty,
  onBack,
  onDeleted,
}: {
  ep: ApiEndpoint
  proxies: VmProxySnap[] | undefined
  /** 还没读到时为空，不能说「没有」。 */
  callers: ApiKeyItem[] | undefined
  inflight: number | undefined
  gateway: string
  tests: KeyTests
  ctx: StatusContext
  /** 打开时直接展开这把的「换密钥」。 */
  openReplace?: string
  /** 从引导过来修问题，修完要能回去。 */
  returnToGuide?: boolean
  onResume: () => void
  onDirty: (dirty: boolean) => void
  onBack: () => void
  onDeleted: () => void
}) {
  const qc = useQueryClient()
  const protocol = protocolOf(ep)
  const keys = keysOf(ep)
  const saved = {
    name: channelName(ep),
    base_url: ep.base_url ?? '',
    auth: authOf(ep),
    max: String(maxOf(ep)),
    models: modelNames(ep),
    screening: ep.risk_review_enabled === true,
  }
  // 只记改过的，后台刷新回来的新值不会被旧草稿盖住。
  const [edit, setEdit] = useState<Edit>({})
  const form = { ...saved, ...edit }
  const connDirty =
    trimUrl(form.base_url) !== trimUrl(saved.base_url) ||
    form.auth !== saved.auth
  const dirty =
    connDirty ||
    form.base_url !== saved.base_url ||
    form.name !== saved.name ||
    form.max !== saved.max ||
    form.screening !== saved.screening ||
    !same(form.models, saved.models)
  const [errors, setErrors] = useState<EditErrors>({})
  const [modelsOpen, setModelsOpen] = useState(false)
  const [newModel, setNewModel] = useState('')
  const [modelsFail, setModelsFail] = useState('')
  const [replacing, setReplacing] = useState<string | null>(openReplace ?? null)
  const [dialog, setDialog] = useState<DialogState | null>(null)
  const [busyKeys, setBusyKeys] = useState<string[]>([])

  useEffect(() => {
    onDirty(dirty)
    return () => onDirty(false)
  }, [dirty, onDirty])
  const { clearTrials } = tests
  useEffect(() => clearTrials, [clearTrials])

  const listKey = apiEndpointsQueryOptions().queryKey
  const refresh = () => qc.invalidateQueries({ queryKey: listKey })
  const put = (item?: ApiEndpoint) => {
    if (item)
      qc.setQueryData<ApiEndpointsPayload>(listKey, (p) => putChannel(p, item))
  }
  const failed = (what: string) => (error: unknown) =>
    toast.error(`${what}：${failureOf(error).raw}`)

  function change(patch: Edit) {
    setEdit((e) => ({ ...e, ...patch }))
    setErrors((e) => ({
      ...e,
      ...('base_url' in patch ? { base_url: undefined } : {}),
      ...('max' in patch ? { max: undefined } : {}),
      ...('models' in patch ? { models: undefined } : {}),
    }))
    // 换了地址或认证，之前试的结果就不是这一套的了。
    if ('base_url' in patch || 'auth' in patch) clearTrials()
  }

  const save = useMutation({
    mutationFn: () => {
      const baseUrl = trimUrl(form.base_url)
      return patchChannel(ep.id, {
        ...(form.name.trim() && form.name !== saved.name
          ? { name: form.name.trim() }
          : {}),
        ...(baseUrl !== trimUrl(saved.base_url)
          ? { kind: kindOf(protocol, baseUrl), base_url: baseUrl }
          : {}),
        ...(form.auth !== saved.auth ? { auth_scheme: form.auth } : {}),
        ...(form.max !== saved.max
          ? { max_concurrency: Number(form.max) }
          : {}),
        ...(form.screening !== saved.screening
          ? { risk_review_enabled: form.screening }
          : {}),
        ...(same(form.models, saved.models)
          ? {}
          : { models: modelEntries(ep, form.models) }),
      })
    },
    onSuccess: async ({ item }) => {
      const untried = keys.some((k) => !k.disabled && !tests.trials[k.id])
      if (connDirty) tests.adoptTrials(keys.map((k) => k.id))
      put(item)
      setEdit({})
      setErrors({})
      toast.success(
        connDirty && untried ? '已保存。地址或认证变了，建议再测一次' : '已保存'
      )
      await refresh()
    },
    onError: failed('没保存上'),
  })

  function submit(event: FormEvent) {
    event.preventDefault()
    if (!dirty || save.isPending) return
    const err: EditErrors = checkConnection(form)
    if (!form.models.length) {
      err.models = '至少留一个模型'
      setModelsOpen(true)
    }
    setErrors(err)
    if (!Object.values(err).some(Boolean)) return save.mutate()
    const first = err.base_url
      ? 'edit-url'
      : err.max
        ? 'edit-max'
        : 'edit-model'
    requestAnimationFrame(() => document.getElementById(first)?.focus())
  }

  const bodyPolicy = useMutation({
    mutationFn: (next: 'caller' | 'persona') =>
      patchChannel(ep.id, { body_policy: next }),
    onSuccess: async ({ item }, next) => {
      put(item)
      toast.success(
        next === 'caller'
          ? '已开启转发调用方原始正文'
          : '已关闭转发调用方原始正文'
      )
      await refresh()
    },
    onError: failed('没改成'),
  })
  const rawBody =
    (bodyPolicy.isPending ? bodyPolicy.variables : ep.body_policy) !== 'persona'

  const models = useMutation({
    mutationFn: async () => {
      const key =
        keys.find((k) => keyUsable(k, ctx)) ?? keys.find((k) => !k.disabled)
      if (!key) throw new Error('没有能用的上游密钥')
      if (!dirty)
        return { names: await refreshModels(ep.id, key.id), kept: true }
      const names = await fetchModels(
        { protocol, base_url: form.base_url, auth: form.auth },
        { keyId: key.id },
        { headers: ep.headers }
      )
      return { names, kept: false }
    },
    onMutate: () => setModelsFail(''),
    onSuccess: async ({ names, kept }) => {
      if (!names.length)
        return setModelsFail(
          `${FAILS.no_models.title}。${FAILS.no_models.todo}`
        )
      if (kept) {
        toast.success(`拿到 ${names.length} 个模型，已保存`)
        return refresh()
      }
      change({ models: [...new Set([...form.models, ...names])] })
      toast.success(`拿到 ${names.length} 个模型，保存后生效`)
    },
    onError: (error) => {
      const f = failureOf(error)
      setModelsFail(
        f.kind === 'other'
          ? `没拿到：${f.raw}`
          : `${FAILS[f.kind].title}。${FAILS[f.kind].todo}`
      )
    },
  })

  function addModel() {
    const name = newModel.trim()
    if (name && !form.models.includes(name))
      change({ models: [...form.models, name] })
    setNewModel('')
    setModelsFail('')
  }

  async function withKey<T>(id: string, work: () => Promise<T>) {
    setBusyKeys((k) => [...k, id])
    try {
      return await work()
    } finally {
      setBusyKeys((k) => k.filter((x) => x !== id))
    }
  }

  const removeKey = useMutation({
    mutationFn: (key: ApiKeyEntry) => deleteKey(ep.id, key.id),
    onSuccess: async (_data, key) => {
      tests.forget([key.id])
      setDialog(null)
      toast.success(`已删除尾号 ${key.key_suffix}`)
      await refresh()
    },
    onError: failed('没删掉'),
  })
  const removeChannel = useMutation({
    mutationFn: () => deleteChannel(ep.id),
    onSuccess: async () => {
      tests.forget(keys.map((k) => k.id))
      toast.success(`已删除「${channelName(ep)}」`)
      onDeleted()
      await refresh()
    },
    onError: failed('没删掉'),
  })

  const trial = connDirty
    ? { base_url: form.base_url, auth: form.auth }
    : undefined
  const testable = () => {
    const err = checkConnection(form)
    if (!trial || !err.base_url) return true
    setErrors((e) => ({ ...e, base_url: err.base_url }))
    return false
  }
  // 行里显示的是当前地址的结果：试过没保存的就用试的。
  const rowCtx = connDirty
    ? { ...ctx, results: { ...ctx.results, ...tests.trials } }
    : ctx
  const health = channelHealth(ep, ctx, {
    inflight,
    hasCallers: callers && callers.length > 0,
  })
  const full = inflight != null && inflight >= maxOf(ep)
  const badCount = Object.values(errors).filter(Boolean).length
  const model = tests.modelOf(ep)
  const row =
    'grid items-center gap-x-3 gap-y-1.5 md:grid-cols-[5.25rem_minmax(0,1fr)]'

  return (
    <section
      aria-label={channelName(ep)}
      className='grid min-w-0 content-start gap-[1.125rem] px-4 pt-3 pb-24 min-[1600px]:px-10 min-[1600px]:pt-6.5 min-[1600px]:*:w-full min-[1600px]:*:max-w-[1120px] md:px-5 md:pt-[1.125rem]'
    >
      <div className='flex flex-wrap items-center gap-2.5'>
        <Button
          type='button'
          variant='ghost'
          size='icon'
          className='size-11 md:hidden'
          aria-label='返回列表'
          onClick={onBack}
        >
          <ArrowLeft aria-hidden />
        </Button>
        <ProtocolIcon protocol={protocol} className='size-5' />
        <h2
          id='channel-title'
          tabIndex={-1}
          className='min-w-0 truncate text-lg font-semibold outline-none max-md:flex-1'
        >
          {channelName(ep)}
        </h2>
        <StatusTag status={health} />
        <span className='flex gap-2 max-md:basis-full max-md:*:flex-1 md:ms-auto'>
          {returnToGuide ? (
            <Button type='button' className='max-md:h-11' onClick={onResume}>
              回去接着测试
            </Button>
          ) : callers?.length ? (
            <Button
              type='button'
              variant='outline'
              className='max-md:h-11'
              onClick={() => setDialog({ type: 'config' })}
            >
              <Terminal aria-hidden />
              客户端配置
            </Button>
          ) : callers ? (
            <Button type='button' className='max-md:h-11' onClick={onResume}>
              接着做：生成调用密钥
            </Button>
          ) : null}
        </span>
      </div>

      <form
        autoComplete='off'
        id='channel-form'
        noValidate
        hidden
        onSubmit={submit}
      />

      <div className={row}>
        <label htmlFor='edit-url' className='font-medium'>
          上游地址
        </label>
        <div className='grid min-w-0 gap-1.5'>
          <TextInput
            id='edit-url'
            form='channel-form'
            inputMode='url'
            className='font-mono text-[13px]'
            invalid={!!errors.base_url}
            value={form.base_url}
            onChange={(e) => change({ base_url: e.target.value })}
          />
          {errors.base_url ? (
            <FieldError id='edit-url-note'>{errors.base_url}</FieldError>
          ) : null}
        </div>
      </div>

      <KeyList
        ep={ep}
        ctx={rowCtx}
        health={health}
        batch={tests.batch}
        busyKeys={busyKeys}
        model={model}
        replacing={replacing}
        onReplacing={setReplacing}
        actions={{
          test: (key) => {
            if (testable()) void tests.testOne({ ep, key }, { trial })
          },
          testAll: async () => {
            if (!testable()) return
            const jobs = keys
              .filter((k) => !k.disabled)
              .map((key) => ({ ep, key }))
            const done = await tests.testMany(jobs, { trial })
            const bad = done.filter((r) => !r.ok).length
            if (bad) toast.error(`测完 ${jobs.length} 把，${bad} 把没通过`)
            else toast.success(`${jobs.length} 把都通过了`)
          },
          add: () => setDialog({ type: 'add' }),
          replace: async (key, value) => {
            try {
              await withKey(key.id, () =>
                patchKey(ep.id, key.id, { api_key: value })
              )
            } catch (error) {
              return `没换上：${failureOf(error).raw}`
            }
            tests.forget([key.id])
            toast.success('已换上新密钥，点「测试」确认一下')
            await refresh()
            return ''
          },
          toggle: async (key) => {
            const disabled = !key.disabled
            try {
              await withKey(key.id, async () => {
                await patchKey(ep.id, key.id, { disabled })
                await refresh()
              })
              toast.success(
                disabled
                  ? `尾号 ${key.key_suffix} 已停用，不会再分到请求`
                  : `尾号 ${key.key_suffix} 已启用`
              )
            } catch (error) {
              failed('没改成')(error)
            }
          },
          setProxy: async (key, proxyId) => {
            try {
              await withKey(key.id, async () => {
                await patchKey(ep.id, key.id, { proxy_id: proxyId })
                // 换了出口，旧的测试结果作废。
                tests.forget([key.id])
                await refresh()
              })
              const picked = proxies?.find((p) => p.id === proxyId)
              toast.success(
                `尾号 ${key.key_suffix} 改成${
                  picked ? `走 ${shortProxyLabel(picked)}` : '直连'
                }，已保存`
              )
            } catch (error) {
              failed('代理没改成')(error)
            }
          },
          detail: (key) => setDialog({ type: 'key-detail', key }),
          remove: (key) => setDialog({ type: 'key-remove', key }),
          content: () => setDialog({ type: 'content' }),
        }}
      />

      <div className={row}>
        <label htmlFor='edit-max' className='font-medium'>
          并发上限
        </label>
        <div className='grid gap-1.5'>
          <div className='flex items-center gap-3'>
            <TextInput
              id='edit-max'
              form='channel-form'
              inputMode='numeric'
              className='w-24 shrink-0 font-semibold tabular-nums'
              invalid={!!errors.max}
              value={form.max}
              onChange={(e) => change({ max: e.target.value })}
            />
            <span
              id='edit-max-note'
              className='text-xs text-muted-foreground max-md:text-[13px]'
            >
              {inflight == null ? null : full ? (
                <b className='font-semibold text-[var(--status-caution)]'>
                  {inflight} 个正在处理，已经满了。
                </b>
              ) : (
                `正在处理 ${inflight} 个。`
              )}
              {keys.length > 1
                ? `${keys.length} 把密钥共用，不是每把各算。`
                : ''}
              可填 1 到 1024。
            </span>
          </div>
          {errors.max ? <FieldError>{errors.max}</FieldError> : null}
        </div>
      </div>

      <div className={cn(row, modelsOpen && 'items-start')}>
        <span className={cn('font-medium', modelsOpen && 'md:pt-1.5')}>
          模型
        </span>
        {modelsOpen ? (
          <div className='grid min-w-0 gap-2.5'>
            <ul className='flex flex-wrap gap-1.5'>
              {form.models.map((m) => (
                <li
                  key={m}
                  className='inline-flex max-w-full min-w-0 items-center rounded-sm border ps-2 font-mono text-xs'
                >
                  <span className='truncate'>{m}</span>
                  <button
                    type='button'
                    aria-label={`去掉 ${m}`}
                    className='grid size-6.5 shrink-0 place-items-center rounded-sm text-muted-foreground outline-none hover:text-[var(--status-bad)] focus-visible:ring-2 focus-visible:ring-ring max-md:size-11'
                    onClick={() => {
                      change({ models: form.models.filter((x) => x !== m) })
                      document.getElementById('edit-model')?.focus()
                    }}
                  >
                    <X aria-hidden className='size-3.5' />
                  </button>
                </li>
              ))}
            </ul>
            <form
              autoComplete='off'
              className='flex flex-wrap items-center gap-2'
              onSubmit={(e) => {
                e.preventDefault()
                addModel()
              }}
            >
              <TextInput
                id='edit-model'
                aria-label='手填模型名'
                className='min-w-0 flex-[1_1_10rem] font-mono text-[13px]'
                placeholder='手填一个模型名'
                invalid={!!errors.models}
                value={newModel}
                onChange={(e) => setNewModel(e.target.value)}
              />
              <Button type='submit' variant='outline' className='max-md:h-11'>
                加上
              </Button>
              <Button
                type='button'
                variant='outline'
                className='max-md:h-11'
                disabled={models.isPending || !keys.some((k) => !k.disabled)}
                onClick={() => models.mutate()}
              >
                {models.isPending ? (
                  <>
                    <Spinner />
                    正在获取
                  </>
                ) : (
                  '从上游重新获取'
                )}
              </Button>
              <TextButton onClick={() => setModelsOpen(false)}>收起</TextButton>
            </form>
            {errors.models ? (
              <FieldError id='edit-model-note'>{errors.models}</FieldError>
            ) : null}
            {modelsFail ? <FieldError>{modelsFail}</FieldError> : null}
          </div>
        ) : (
          <div className='flex min-h-8 min-w-0 items-center gap-2.5'>
            <span className='truncate'>
              {form.models.length ? (
                <>
                  {form.models.length} 个：
                  <span className='font-mono text-xs'>
                    {form.models.join('、')}
                  </span>
                </>
              ) : (
                <b className='font-semibold text-[var(--status-caution)]'>
                  没有模型，请求分不到这里
                </b>
              )}
            </span>
            <TextButton
              aria-label='改模型'
              className='shrink-0'
              onClick={() => setModelsOpen(true)}
            >
              改
            </TextButton>
          </div>
        )}
      </div>

      <details className='group border-t'>
        <summary className='flex min-h-11 cursor-pointer list-none items-center justify-between gap-2 rounded-sm font-semibold outline-none focus-visible:ring-2 focus-visible:ring-ring max-md:min-h-15 [&::-webkit-details-marker]:hidden'>
          <span>
            更多设置
            <span className='ms-2 text-xs font-normal text-muted-foreground max-md:ms-0 max-md:block max-md:text-[13px]'>
              认证方式、名称
              {protocol === 'anthropic' ? '、风控前置审查、转发原始正文' : ''}
              、删除渠道
            </span>
          </span>
          <ChevronDown
            aria-hidden
            className='size-4 shrink-0 text-muted-foreground transition-transform group-open:rotate-180 motion-reduce:transition-none'
          />
        </summary>
        <div className='grid gap-4 pt-1 pb-2'>
          <div className='grid gap-x-3.5 gap-y-3 sm:grid-cols-2'>
            <Field id='edit-auth' label='认证方式'>
              <Picker
                id='edit-auth'
                value={form.auth}
                disabled={PROTOCOLS[protocol].auths.length < 2}
                options={PROTOCOLS[protocol].auths.map((a) => ({
                  value: a,
                  label: AUTH_LABELS[a],
                }))}
                onChange={(v) => change({ auth: v as ApiEndpointAuthScheme })}
              />
            </Field>
            <Field id='edit-name' label='渠道名称'>
              <TextInput
                id='edit-name'
                form='channel-form'
                value={form.name}
                onChange={(e) => change({ name: e.target.value })}
              />
            </Field>
          </div>
          {protocol === 'anthropic' ? (
            <>
              <Option
                id='screening'
                title='风控前置审查'
                checked={form.screening}
                onChange={(screening) => change({ screening })}
              >
                默认关闭，保存后生效。开启后，请求先按
                <Link
                  to='/risk'
                  search={{ view: 'policy' }}
                  className='underline underline-offset-[3px]'
                >
                  风险审计
                </Link>
                里的规则查一遍，通过了才发给上游。不影响这里的测试。
              </Option>
              <Option
                id='raw-body'
                title='转发调用方原始正文'
                checked={rawBody}
                disabled={bodyPolicy.isPending}
                onChange={(on) => bodyPolicy.mutate(on ? 'caller' : 'persona')}
              >
                默认开启，点一下马上保存。开启时原样转发客户端发来的内容，包括它自带的
                system、计费标记和工具身份；关闭时按
                <Link
                  to='/settings/$tab'
                  params={{ tab: 'anthropic-access' }}
                  className='underline underline-offset-[3px]'
                >
                  设置 › Anthropic › 接入
                </Link>
                里的配置改写。不影响风控、配额和模型映射。
              </Option>
            </>
          ) : null}
          <div className='flex items-start justify-between gap-4'>
            <div>
              <b className='font-medium'>删除渠道</b>
              <p className='text-xs text-muted-foreground max-md:text-[13px]'>
                {callers == null
                  ? '删掉后不能恢复'
                  : callers.length
                    ? `${callers.length} 把调用密钥正在用它`
                    : '没有调用密钥在用它'}
              </p>
            </div>
            <Button
              type='button'
              variant='destructive-outline'
              className='max-md:h-11'
              onClick={() => setDialog({ type: 'remove' })}
            >
              <Trash2 aria-hidden />
              删除渠道
            </Button>
          </div>
        </div>
      </details>

      {dirty ? (
        <div className='sticky bottom-[var(--bottom-inset)] z-10 -mx-4 flex w-auto! max-w-none! items-center gap-2 border-t border-select-border bg-select-surface px-4 py-2.5 text-select-fg min-[1600px]:-mx-10 min-[1600px]:px-10 md:-mx-5 md:px-5'>
          <span role='status' className='flex-1 font-medium'>
            {badCount ? `${badCount} 处填得不对` : '有改动没保存'}
          </span>
          <Button
            type='button'
            variant='outline'
            className='text-foreground max-md:h-11'
            disabled={save.isPending}
            onClick={() => {
              setEdit({})
              setErrors({})
              setModelsFail('')
              clearTrials()
            }}
          >
            放弃
          </Button>
          <Button
            type='submit'
            form='channel-form'
            className='max-md:h-11'
            loading={save.isPending}
          >
            保存改动
          </Button>
        </div>
      ) : null}

      {dialog?.type === 'add' ? (
        <AddKeysDialog
          ep={ep}
          proxies={proxies}
          onClose={() => setDialog(null)}
          onDone={(added, dropped, finished) => {
            void refresh()
            if (!finished) return
            setDialog(null)
            toast.success(
              `加了 ${added} 把${dropped ? `，去掉了 ${dropped}` : ''}`
            )
          }}
        />
      ) : null}
      {dialog?.type === 'content' ? (
        <TestContentDialog
          ep={ep}
          initial={{ ...tests.shared, model }}
          onClose={() => setDialog(null)}
          onSave={(content) => {
            tests.setContent(ep.id, content)
            setDialog(null)
          }}
        />
      ) : null}
      {dialog?.type === 'config' && callers?.length ? (
        <ClientConfigDialog
          ep={ep}
          callers={callers}
          gateway={gateway}
          onClose={() => setDialog(null)}
        />
      ) : null}
      {dialog?.type === 'remove' ? (
        <DeleteChannelDialog
          ep={ep}
          callers={callers}
          busy={removeChannel.isPending}
          onClose={() => setDialog(null)}
          onConfirm={() => removeChannel.mutate()}
        />
      ) : null}
      {dialog?.type === 'key-detail' && rowCtx.results[dialog.key.id] ? (
        <TestDetailDialog
          apiKey={dialog.key}
          result={rowCtx.results[dialog.key.id]}
          now={ctx.now}
          onClose={() => setDialog(null)}
        />
      ) : null}
      {dialog?.type === 'key-remove' ? (
        <DeleteKeyDialog
          ep={ep}
          apiKey={dialog.key}
          busy={removeKey.isPending}
          onClose={() => setDialog(null)}
          onReplace={() => {
            setReplacing(dialog.key.id)
            setDialog(null)
          }}
          onConfirm={() => removeKey.mutate(dialog.key)}
        />
      ) : null}
    </section>
  )
}

function Option({
  id,
  title,
  checked,
  disabled,
  onChange,
  children,
}: {
  id: string
  title: string
  checked: boolean
  disabled?: boolean
  onChange: (on: boolean) => void
  children: React.ReactNode
}) {
  return (
    <div className='flex items-start justify-between gap-4'>
      <div>
        <label htmlFor={id} className='font-medium'>
          {title}
        </label>
        <p
          id={`${id}-help`}
          className='max-w-[56em] text-xs text-muted-foreground max-md:text-[13px]'
        >
          {children}
        </p>
      </div>
      <Switch
        id={id}
        aria-describedby={`${id}-help`}
        className='relative mt-0.5 pointer-coarse:after:absolute pointer-coarse:after:-inset-3.5'
        checked={checked}
        disabled={disabled}
        onCheckedChange={onChange}
      />
    </div>
  )
}
