import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { Plus, RefreshCw } from 'lucide-react'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import { fmtExpiresAt } from '@/lib/format'
import { consumeSubmitEnter } from '@/lib/submit-enter'
import { isCodexVm } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { GroupCard } from './fields'
import {
  healthProbeQueryOptions,
  runHealthProbe,
  type HealthModelSnapshotView,
} from './queries'
import { SCOPE_LABELS, isRecord, type VendorId } from './registry'
import { useSettings } from './settings-context'
import { getIn } from './settings-model'
import { SlotLoading } from './slots'

type PickItem = { id: string; label?: string; note?: string }

const sameId = (a: string, b: string) => a.toLowerCase() === b.toLowerCase()

/** 可选项加上已选但不在目录里的，后者也要能看见、能取消。 */
function withSelected(items: PickItem[], selected: string[], note: string) {
  return [
    ...items,
    ...selected
      .filter((id) => !items.some((item) => sameId(item.id, id)))
      .map((id) => ({ id, note })),
  ]
}

function PickList({
  items,
  selected,
  disabled,
  onChange,
}: {
  items: PickItem[]
  selected: string[]
  disabled: boolean
  onChange: (next: string[]) => void
}) {
  return (
    <ul className='set-picks'>
      {items.map((item) => (
        <li key={item.id}>
          <label>
            <Checkbox
              checked={selected.some((id) => sameId(id, item.id))}
              disabled={disabled}
              onCheckedChange={(on) =>
                onChange(
                  on === true
                    ? [...selected, item.id]
                    : selected.filter((id) => !sameId(id, item.id))
                )
              }
            />
            <span>
              {item.label || item.id}
              {item.note ? <small>{item.note}</small> : null}
            </span>
          </label>
        </li>
      ))}
    </ul>
  )
}

function LoadFailed({ error, onRetry }: { error: Error; onRetry: () => void }) {
  return (
    <div role='alert' className='flex flex-wrap items-center gap-3'>
      <p className='set-error'>没有读到：{error.message}</p>
      <Button type='button' size='sm' variant='outline' onClick={onRetry}>
        重试
      </Button>
    </div>
  )
}

export function ModelPicker({
  path,
  disabled,
}: {
  path: string
  disabled: boolean
}) {
  const store = useSettings()
  const vendor = store.scope as VendorId
  const query = useQuery(healthProbeQueryOptions())
  const [custom, setCustom] = useState('')
  const selected = store.value(path) as string[]
  const everything =
    path.endsWith('.models') &&
    store.value(path.replace(/models$/, 'all_models')) === true
  const locked = disabled || everything
  const name = custom.trim()
  const known = selected.some((id) => sameId(id, name))
  const add = () => {
    if (!name || known || locked) return
    store.change(path, [...selected, name])
    setCustom('')
  }
  if (query.isPending) return <SlotLoading />
  const catalog = query.data?.catalog?.[vendor] ?? []
  const items = withSelected(
    catalog.map((model) => ({
      id: model.id,
      label: model.id,
      note: model.online === false ? '没有在线实例' : undefined,
    })),
    selected,
    '手动添加'
  )
  return (
    <div className='space-y-3'>
      {everything ? (
        <p className='set-hint'>「探测全部模型」已打开，不用再选。</p>
      ) : null}
      {query.error && !query.data ? (
        <LoadFailed error={query.error} onRetry={() => void query.refetch()} />
      ) : null}
      <PickList
        items={items}
        selected={selected}
        disabled={locked}
        onChange={(next) => store.change(path, next)}
      />
      <div className='flex flex-wrap items-center gap-2'>
        <input
          {...NO_AUTOFILL_INPUT_PROPS}
          className='set-in set-text'
          aria-label='要添加的模型名'
          placeholder='其他模型名'
          maxLength={120}
          disabled={locked}
          value={custom}
          onChange={(event) => setCustom(event.target.value)}
          onKeyDown={(event) => {
            if (consumeSubmitEnter(event)) add()
          }}
        />
        <Button
          type='button'
          variant='outline'
          disabled={locked || !name || known}
          onClick={add}
        >
          <Plus aria-hidden />
          添加模型
        </Button>
        {known ? <span className='set-hint'>已经选了。</span> : null}
      </div>
    </div>
  )
}

export function UsageAccounts({
  path,
  disabled,
}: {
  path: string
  disabled: boolean
}) {
  const store = useSettings()
  const query = useQuery(geminiInventoryOptions())
  const selected = store.value(path) as string[]
  if (query.isPending) return <SlotLoading />
  if (query.error && !query.data) {
    return (
      <LoadFailed error={query.error} onRetry={() => void query.refetch()} />
    )
  }
  const items = withSelected(
    (query.data?.environments ?? [])
      .filter(
        (env) =>
          (env.auth_method ?? 'oauth') === 'oauth' &&
          env.auth_state === 'authorized'
      )
      .map((env) => ({
        id: env.id,
        label: env.name || env.email || env.id,
        note: env.name && env.email ? env.email : undefined,
      })),
    selected,
    '账号已不可用'
  )
  if (!items.length) return <p className='set-hint'>还没有已授权的账号。</p>
  return (
    <div className='space-y-3'>
      <p className='set-hint'>不选就查询全部账号。</p>
      <PickList
        items={items}
        selected={selected}
        disabled={disabled}
        onChange={(next) => store.change(path, next)}
      />
    </div>
  )
}

export function ThinkingSignatureAccounts({
  path,
  disabled,
}: {
  path: string
  disabled: boolean
}) {
  const store = useSettings()
  const query = useQuery(vmsListQueryOptions())
  const [custom, setCustom] = useState('')
  const raw = store.value(path)
  const selected = Array.isArray(raw)
    ? raw.filter((item): item is string => typeof item === 'string')
    : []
  const id = custom.trim()
  const valid =
    id.length > 0 && id.length <= 128 && !/[\s\x00-\x1f\x7f]/.test(id)
  const known = selected.some((existing) => sameId(existing, id))
  const add = () => {
    if (!valid || known || disabled) return
    store.change(path, [...selected, id])
    setCustom('')
  }
  if (query.isPending) return <SlotLoading />
  const vms = (query.data?.items ?? []).filter((vm) => !isCodexVm(vm))
  const items = withSelected(
    vms.map((vm) => ({
      id: vm.id,
      label: vm.name ? `${vm.name} (${vm.id})` : vm.id,
      note:
        [vm.email, vm.availability?.text || vm.status]
          .filter(Boolean)
          .join(' · ') || undefined,
    })),
    selected,
    '手动添加'
  )
  return (
    <div className='space-y-3'>
      <p className='set-hint'>
        不选时对全部 Anthropic
        账号生效；勾选后仅对选中的账号执行思考签名随机替换。
      </p>
      {query.error && !query.data ? (
        <LoadFailed error={query.error} onRetry={() => void query.refetch()} />
      ) : null}
      {items.length ? (
        <PickList
          items={items}
          selected={selected}
          disabled={disabled}
          onChange={(next) => store.change(path, next)}
        />
      ) : (
        <p className='set-hint'>
          当前还没有 Anthropic 账号，可先手动输入账号 ID。
        </p>
      )}
      <div className='flex flex-wrap items-center gap-2'>
        <input
          {...NO_AUTOFILL_INPUT_PROPS}
          className='set-in set-text'
          aria-label='要添加的账号 ID'
          placeholder='输入 VM / 账号 ID，如 cf-xxxx'
          maxLength={128}
          disabled={disabled}
          value={custom}
          onChange={(event) => setCustom(event.target.value)}
          onKeyDown={(event) => {
            if (consumeSubmitEnter(event)) add()
          }}
        />
        <Button
          type='button'
          variant='outline'
          disabled={disabled || !valid || known}
          onClick={add}
        >
          <Plus aria-hidden />
          添加账号
        </Button>
        {known ? <span className='set-hint'>已经选了。</span> : null}
      </div>
    </div>
  )
}

/** 哪些账号有自己的额度设置，去虚拟机页修改。 */
export function QuotaAccounts() {
  const query = useQuery(vmsListQueryOptions())
  if (query.isPending) return <SlotLoading />
  if (query.error && !query.data) {
    return (
      <LoadFailed error={query.error} onRetry={() => void query.refetch()} />
    )
  }
  const vms = (query.data?.items ?? []).filter((vm) => !isCodexVm(vm))
  if (!vms.length) return <p className='set-hint'>还没有 Anthropic 账号。</p>
  return (
    <ul className='set-list'>
      {vms.map((vm) => {
        const own =
          isRecord(vm.quota_override) &&
          Object.values(vm.quota_override).some((value) => value != null)
        const daily =
          vm.daily_sessions && vm.daily_sessions.source !== 'unsupported'
            ? vm.daily_sessions
            : null
        return (
          <li key={vm.id}>
            <div className='min-w-0'>
              <span className='set-label'>{vm.name || vm.id}</span>
              <p className='set-hint'>
                {[
                  vm.availability?.text || vm.status,
                  daily &&
                    `今天新会话 ${daily.used}/${daily.limit > 0 ? daily.limit : '不限'}`,
                  daily?.hourly_active &&
                    `近 1 小时 ${daily.hourly_used ?? 0}/${daily.hourly_limit}`,
                ]
                  .filter(Boolean)
                  .join(' · ')}
              </p>
            </div>
            <span className='set-list-end'>
              {own ? '单独设置' : '用这里的设置'}
              <Link
                to='/vm/$id'
                params={{ id: vm.id }}
                className='set-link m-tap'
              >
                查看<span className='sr-only'> {vm.name || vm.id}</span>
              </Link>
            </span>
          </li>
        )
      })}
    </ul>
  )
}

/* ---------- 探测结果 ---------- */

function snapshotState(item: HealthModelSnapshotView): {
  tone: 'ok' | 'warn' | 'bad' | undefined
  text: string
} {
  if (!item.at) return { tone: undefined, text: '还没有探测' }
  if (item.ok && !item.stale) return { tone: 'ok', text: '可用' }
  if (item.error) return { tone: 'bad', text: '失败' }
  return { tone: 'warn', text: '已过期' }
}

export function ProbePanel() {
  const store = useSettings()
  const vendor = store.scope as VendorId
  const qc = useQueryClient()
  const query = useQuery(healthProbeQueryOptions())
  const run = useMutation({
    mutationFn: (model?: string) => runHealthProbe(vendor, model),
    onSuccess: (data) => {
      qc.setQueryData(healthProbeQueryOptions().queryKey, data)
    },
  })
  const snapshots = query.data?.snapshots
  const snapshot =
    vendor === 'google'
      ? (snapshots?.google ?? snapshots?.gemini)
      : snapshots?.[vendor]
  const models = snapshot?.models?.length
    ? snapshot.models
    : snapshot?.at
      ? [snapshot]
      : []
  const probing = run.isPending || snapshot?.probing === true
  // 立即探测按已保存的设置跑，所以看服务器上的开关。
  const off =
    getIn(store.docs.routing, ['health_probe', vendor, 'enabled']) === false
  return (
    <GroupCard title='最近结果'>
      <div className='set-row'>
        <div className='set-row-text'>
          <span className='set-label'>
            {query.isPending
              ? '正在读取…'
              : models.length
                ? `${SCOPE_LABELS[vendor]} ${models.filter((item) => snapshotState(item).tone === 'ok').length} 个可用，共 ${models.length} 个`
                : '还没有探测过'}
          </span>
          {off ? (
            <p className='set-hint'>先打开「探测并缓存结果」并保存。</p>
          ) : null}
          {run.error ? (
            <p role='alert' className='set-error'>
              探测失败：{run.error.message}
            </p>
          ) : null}
        </div>
        <div className='set-control'>
          <Button
            type='button'
            variant='outline'
            loading={run.isPending && run.variables === undefined}
            disabled={probing || off}
            onClick={() => run.mutate(undefined)}
          >
            立即探测
          </Button>
        </div>
      </div>
      {query.error && !query.data ? (
        <LoadFailed error={query.error} onRetry={() => void query.refetch()} />
      ) : null}
      {models.length ? (
        <ul className='set-list'>
          {models.map((item, index) => {
            const state = snapshotState(item)
            const reason = item.error || item.last_error
            return (
              <li key={item.model ?? index}>
                <div className='min-w-0'>
                  <span className='set-label'>
                    {item.model ?? '未指定模型'}
                  </span>
                  <p className='set-hint'>
                    {[
                      item.vm_id,
                      item.at && fmtExpiresAt(item.at),
                      item.duration_ms != null &&
                        `${(item.duration_ms / 1000).toFixed(1)} 秒`,
                    ]
                      .filter(Boolean)
                      .join(' · ')}
                  </p>
                  {reason ? <p className='set-error'>{reason}</p> : null}
                </div>
                <span className='set-list-end'>
                  <span className='set-status' data-tone={state.tone}>
                    {state.text}
                  </span>
                  {item.model ? (
                    <Button
                      type='button'
                      size='icon'
                      variant='ghost'
                      disabled={probing || off}
                      loading={run.isPending && run.variables === item.model}
                      aria-label={`重新探测 ${item.model}`}
                      onClick={() => run.mutate(item.model ?? undefined)}
                    >
                      <RefreshCw aria-hidden />
                    </Button>
                  ) : null}
                </span>
              </li>
            )
          })}
        </ul>
      ) : null}
    </GroupCard>
  )
}
