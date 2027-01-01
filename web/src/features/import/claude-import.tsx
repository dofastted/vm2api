import { useEffect, useRef, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { hasPanelView } from '@/config/nav'
import { ArrowRight, Copy, ExternalLink } from 'lucide-react'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { meQueryOptions } from '@/features/auth/queries'
import {
  PROXY_RANDOM,
  type vmProxySelection,
} from '@/features/proxies/account-proxy'
import { ProxySelect } from '@/features/proxies/proxy-select'
import {
  normalizeVmConfig,
  VM_MEMORY_LABELS,
  type VmMemoryOption,
} from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import type { AccountImportFormState } from './account-import-model'
import { AddProxy, BatchSteps } from './import-setup'

type Props = {
  state: AccountImportFormState
  patch: (fields: Partial<AccountImportFormState>) => void
  selection: ReturnType<typeof vmProxySelection>
  status: 'pending' | 'error' | 'success'
  onRefresh: () => void
  link?: string
  busy: boolean
  expired: boolean
  callback: string
  setCallback: (input: string) => void
  error?: string
  generate: () => void
  exchange: () => void
  submit: () => void
  edit: () => void
}

export function ClaudeImport({
  state,
  patch,
  selection,
  status,
  onRefresh,
  link,
  busy,
  expired,
  callback,
  setCallback,
  error,
  generate,
  exchange,
  submit,
  edit,
}: Props) {
  const me = useQuery(meQueryOptions())
  const create = useQuery(vmCreateOptionsQueryOptions())
  const defaults = create.data ? normalizeVmConfig(create.data.vm) : null
  const runtime = state.runtimeType || defaults?.default_runtime
  const spec =
    runtime === 'kvm'
      ? '虚拟机 (KVM)'
      : runtime === 'docker'
        ? '容器 (Docker)'
        : '跟随默认规格'
  const { options, choices, actions } = selection
  const loading = status === 'pending'
  const proxyError = status === 'error'
  const proxy = options.find((p) => p.id === state.proxyId)
  const random = options.some((p) => p.random)
  const available =
    !loading && !proxyError && (state.proxyId ? !!proxy : random)
  const [editing, setEditing] = useState(false)
  const { draft } = state
  const step = draft
    ? 4
    : link
      ? 3
      : editing || (!loading && !available)
        ? 2
        : 1
  const title = useRef<HTMLHeadingElement>(null)
  useEffect(() => {
    if (step >= 3) title.current?.focus()
  }, [step])

  return (
    <div className='max-w-3xl space-y-4'>
      <BatchSteps step={step} label='Claude 导入进度' />
      <section className='space-y-4 rounded-xl border bg-card p-4 sm:p-5'>
        <div className='flex flex-wrap items-center justify-between gap-3'>
          <div className='min-w-0 space-y-1 wrap-anywhere'>
            <h2
              ref={title}
              tabIndex={-1}
              className='font-semibold focus-visible:outline-none'
            >
              {draft
                ? '确认导入 Claude 账号'
                : link
                  ? '登录 Claude 账号'
                  : 'Claude · 1 个账号'}
            </h2>
            <p className='text-sm text-muted-foreground'>
              {draft
                ? draft.profile.email || '账号已认证'
                : link
                  ? '请使用相同代理的浏览器登录并同意授权。'
                  : '浏览器授权后核对账号，再创建并启动槽位。'}
            </p>
          </div>
          {!link ? (
            <Button
              className='max-sm:min-h-11'
              disabled={!available}
              loading={busy}
              onClick={generate}
            >
              生成 Claude 授权链接
              <ArrowRight aria-hidden />
            </Button>
          ) : null}
        </div>
        <div className='space-y-3 rounded-lg border bg-muted/25 p-3 text-sm'>
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <h3 className='font-medium'>代理和规格</h3>
            {link ? (
              <Button
                variant='outline'
                disabled={busy}
                onClick={() => {
                  edit()
                  setEditing(true)
                }}
              >
                返回修改代理
              </Button>
            ) : hasPanelView(me.data?.views, 'specs') ? (
              <Link className='underline underline-offset-4' to='/specs'>
                使用自定义规格建槽
              </Link>
            ) : null}
          </div>
          {!link ? (
            <>
              <div className='grid gap-3 sm:grid-cols-[minmax(0,1fr)_12rem]'>
                <div className='min-w-0 space-y-1.5'>
                  <Label htmlFor='claude-proxy'>出口代理</Label>
                  <ProxySelect
                    id='claude-proxy'
                    label='出口代理'
                    value={state.proxyId || PROXY_RANDOM}
                    currentId={state.proxyId}
                    choices={choices}
                    actions={actions}
                    status={status}
                    disabled={busy}
                    onChange={(value) => {
                      setEditing(true)
                      patch({ proxyId: value === PROXY_RANDOM ? '' : value })
                    }}
                  />
                </div>
                <div className='space-y-1.5'>
                  <Label htmlFor='claude-runtime'>运行形态</Label>
                  <select
                    className='h-9 w-full rounded-md border border-input bg-background px-2 pointer-coarse:min-h-11'
                    id='claude-runtime'
                    value={state.runtimeType}
                    disabled={busy}
                    onChange={(e) => {
                      setEditing(true)
                      patch({
                        runtimeType: e.target.value as '' | 'docker' | 'kvm',
                      })
                    }}
                  >
                    <option value=''>跟随默认设置</option>
                    <option value='docker'>容器 (Docker)</option>
                    <option
                      value='kvm'
                      disabled={create.data?.kvm?.ok === false}
                    >
                      虚拟机 (KVM)
                    </option>
                  </select>
                </div>
              </div>
              {proxyError ? (
                <p role='alert'>
                  代理加载失败。
                  <Button variant='link' onClick={onRefresh}>
                    重试
                  </Button>
                </p>
              ) : !loading && !random ? (
                <AddProxy disabled={busy} />
              ) : null}
            </>
          ) : (
            <p className='wrap-anywhere'>
              出口代理 · {proxy?.label || state.proxyId}
            </p>
          )}
          <p className='text-muted-foreground'>
            {spec}
            {defaults
              ? ` · ${VM_MEMORY_LABELS[defaults.memory as VmMemoryOption] ?? defaults.memory} 内存`
              : ''}
          </p>
        </div>
        {error || expired ? (
          <p role='alert' className='text-sm wrap-anywhere'>
            {expired ? '授权已过期，请返回修改代理并重新生成链接。' : error}
          </p>
        ) : null}
        {draft && !expired ? (
          <div className='space-y-3'>
            <Label htmlFor='claude-name'>槽位名称（可选）</Label>
            <input
              autoComplete='off'
              className='min-h-11 w-full rounded-md border border-input bg-background px-3 py-2 text-base focus-visible:ring-2 focus-visible:ring-ring sm:text-sm'
              id='claude-name'
              disabled={busy}
              value={state.name}
              onChange={(e) => patch({ name: e.target.value })}
              placeholder='自动编号'
            />
            <Button className='max-sm:min-h-11' loading={busy} onClick={submit}>
              确认导入并启动
            </Button>
          </div>
        ) : link && !expired ? (
          <form
            autoComplete='off'
            className='space-y-3'
            onSubmit={(e) => {
              e.preventDefault()
              if (!busy && callback.trim()) exchange()
            }}
          >
            <div className='flex flex-wrap gap-2'>
              <Button asChild className='max-sm:min-h-11'>
                <a href={link} target='_blank' rel='noopener noreferrer'>
                  打开 Claude 登录页
                  <ExternalLink aria-hidden />
                </a>
              </Button>
              <Button
                type='button'
                variant='outline'
                className='max-sm:min-h-11'
                onClick={async () => {
                  if (await copyText(link)) toast.success('已复制授权链接')
                  else toast.error('复制失败，请手动选择下方链接')
                }}
              >
                <Copy aria-hidden />
                复制链接
              </Button>
            </div>
            <Textarea
              aria-label='Claude 授权链接'
              className='min-h-16 font-mono text-xs wrap-anywhere'
              rows={2}
              readOnly
              value={link}
            />
            <Label htmlFor='claude-callback'>粘贴回调链接或授权码</Label>
            <input
              autoComplete='off'
              className='min-h-11 w-full rounded-md border border-input bg-background px-3 py-2 text-base focus-visible:ring-2 focus-visible:ring-ring sm:text-sm'
              spellCheck={false}
              autoCorrect='off'
              autoCapitalize='off'
              id='claude-callback'
              value={callback}
              disabled={busy}
              onChange={(e) => setCallback(e.target.value)}
              placeholder='登录后复制完整地址或授权码'
            />
            <Button
              type='submit'
              className='max-sm:min-h-11'
              loading={busy}
              disabled={!callback.trim()}
            >
              完成授权
            </Button>
          </form>
        ) : null}
      </section>
    </div>
  )
}
