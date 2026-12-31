import { useId, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Label } from '@/components/ui/label'
import { ConfirmDialog } from '@/components/confirm-dialog'
import {
  PROXY_RANDOM,
  geminiProxyChoices,
  resolveAccountProxy,
} from '@/features/proxies/account-proxy'
import { AccountProxySelect } from '@/features/proxies/account-proxy-select'
import { Field } from '@/features/vm/detail-section-primitives'
import type { GeminiEnvironment } from './gemini-environments'
import {
  GEMINI_INVENTORY_KEY,
  geminiError,
  geminiProxyAddress,
  geminiProxyHasSeat,
  geminiProxyOptions,
  geminiResource,
  type GeminiSeats,
  geminiSeatsFullText,
  isGeminiProxy,
  syncGeminiEnvironment,
  useGeminiBusy,
  useGeminiMutation,
} from './gemini-operations'

type Probe = { ok: boolean; latency_ms: number | null; code?: string }

export function GeminiProxyPanel({
  environment,
  active,
  seats,
}: {
  environment: GeminiEnvironment
  active: boolean
  /** Gemini seats per row; a row whose seats other environments fill is not offered. */
  seats?: GeminiSeats | null
}) {
  const client = useQueryClient()
  const busy = useGeminiBusy()
  const pickerId = useId()
  const [selection, setSelection] = useState(PROXY_RANDOM)
  const [next, setNext] = useState('')
  const resource = geminiResource(environment.id)
  const proxies = useQuery({ ...geminiProxyOptions, enabled: active })
  const pool = proxies.data?.proxies ?? []
  const boundId = environment.proxy_id
  const envOwnerId = environment.owner_user_id ?? null
  const bound = pool.find((proxy) => proxy.id === boundId)
  const eligible = pool.filter(
    (proxy) =>
      proxy.id !== boundId && isGeminiProxy(proxy, { ownerUserId: envOwnerId })
  )
  const candidates = eligible.filter((proxy) =>
    geminiProxyHasSeat(proxy.id, seats, environment.id)
  )
  const options = geminiProxyChoices(
    candidates,
    seats,
    proxies.data?.config?.degraded_pool_ids
  )
  const selected = options.some((option) =>
    selection === PROXY_RANDOM ? option.random : option.id === selection
  )
  const target = options.find((option) => option.id === next)
  const probe = useGeminiMutation({
    mutationFn: (proxyId: string) =>
      api<Probe>(`${resource}/proxy/probe`, { method: 'POST' }).then(
        (result) => ({
          ...result,
          proxyId,
        })
      ),
    onSettled: () =>
      client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
  })
  const rebind = useGeminiMutation({
    mutationFn: (proxyId: string) =>
      api<GeminiEnvironment>(`${resource}/proxy`, {
        method: 'PUT',
        body: JSON.stringify({ proxy_id: proxyId }),
      }),
    onSuccess: async (updated) => {
      // The test panel is keyed by the current binding, so no pulled model or
      // selection from the previous proxy survives the change.
      await syncGeminiEnvironment(client, updated)
      setSelection(PROXY_RANDOM)
    },
  })
  const lastProbe = probe.data?.proxyId === boundId ? probe.data : null
  const probeError =
    probe.isError && probe.variables === boundId
      ? geminiError(probe.error, '代理探测失败，请重试。')
      : lastProbe && !lastProbe.ok
        ? { code: lastProbe.code, message: '绑定代理未通过连通性探测。' }
        : null
  const bindError = rebind.isError
    ? geminiError(rebind.error, '更换代理失败，请重试。')
    : null

  return (
    <div className='min-w-0 space-y-3'>
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>
            绑定的出口代理（SOCKS5 / HTTP）
          </CardTitle>
        </CardHeader>
        <CardContent className='space-y-3 pt-0'>
          <div className='divide-y'>
            <Field label='绑定 ID'>{boundId || '未绑定'}</Field>
            {bound?.label && bound.label !== boundId ? (
              <Field label='代理名称'>{bound.label}</Field>
            ) : null}
            {bound && geminiProxyAddress(bound) ? (
              <Field label='代理地址'>
                <span className='font-mono'>{geminiProxyAddress(bound)}</span>
              </Field>
            ) : null}
            {bound?.geo?.ip ? (
              <Field label='出口 IP'>
                <span className='font-mono'>{bound.geo.ip}</span>
                {bound.geo.country_code || bound.geo.country
                  ? ` · ${bound.geo.country_code || bound.geo.country}`
                  : null}
              </Field>
            ) : null}
            {boundId ? (
              <Field label='绑定状态'>
                {environment.proxy_ready === false ||
                (bound &&
                  !isGeminiProxy(bound, {
                    ownerUserId: envOwnerId,
                    allowFail: true,
                  }))
                  ? '不可用'
                  : environment.proxy_ready === true
                    ? '可用'
                    : '未确认'}
              </Field>
            ) : null}
          </div>
          <Button
            type='button'
            size='sm'
            variant='outline'
            loading={probe.isPending}
            disabled={busy || !boundId}
            onClick={() => {
              if (boundId) probe.mutate(boundId)
            }}
          >
            测通
          </Button>
          {probeError ? (
            <p role='alert' className='text-sm text-destructive'>
              {probeError.message}
              {probeError.code ? ` (${probeError.code})` : ''}
            </p>
          ) : lastProbe?.ok ? (
            <p role='status' className='text-sm'>
              探测通过
              {lastProbe.latency_ms != null
                ? ` · ${lastProbe.latency_ms} ms`
                : ''}
            </p>
          ) : null}
        </CardContent>
      </Card>
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>更换绑定</CardTitle>
        </CardHeader>
        <CardContent className='space-y-3 pt-0'>
          <div className='space-y-1.5'>
            <Label htmlFor={pickerId}>
              {envOwnerId ? '可用代理（平台 / 租户）' : '平台代理'}
            </Label>
            <AccountProxySelect
              id={pickerId}
              value={selection}
              onChange={setSelection}
              options={options}
              gemini
              disabled={busy || !options.length}
            />
          </div>
          {proxies.isError ? (
            <p role='alert' className='text-sm text-destructive'>
              读取代理列表失败。
            </p>
          ) : proxies.isPending ? (
            <p role='status' className='text-sm text-muted-foreground'>
              正在读取代理列表…
            </p>
          ) : !candidates.length ? (
            <p className='text-sm text-muted-foreground'>
              {seats && eligible.length
                ? geminiSeatsFullText(seats.limit)
                : '没有其他符合条件的 SOCKS5 / HTTP 代理（支持 IPv4 或域名，不支持 IPv6 / HTTPS）。'}
            </p>
          ) : null}
          <Button
            type='button'
            size='sm'
            loading={rebind.isPending}
            disabled={busy || proxies.isError || !selected}
            onClick={() => setNext(resolveAccountProxy(selection, options))}
          >
            更换代理
          </Button>
          {target && (
            <ConfirmDialog
              open
              onOpenChange={(open) => {
                if (!open) setNext('')
              }}
              title='确认更换代理'
              desc={`Gemini · ${environment.name || environment.id} 将改用 ${target.label}，原模型和账号数据快照将刷新。`}
              confirmText='更换代理'
              handleConfirm={() => {
                probe.reset()
                rebind.mutate(target.id)
                setNext('')
              }}
            />
          )}
          {bindError ? (
            <p role='alert' className='text-sm text-destructive'>
              {bindError.message}
              {bindError.code ? ` (${bindError.code})` : ''}
            </p>
          ) : rebind.isSuccess && rebind.data.proxy_id === boundId ? (
            <p role='status' className='text-sm'>
              代理已更换。请在「测试」重新拉取模型。
            </p>
          ) : null}
        </CardContent>
      </Card>
    </div>
  )
}
