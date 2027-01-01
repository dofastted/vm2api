import { useState } from 'react'
import { Link } from '@tanstack/react-router'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { isCodexVm } from '@/lib/vm-kind'
import {
  localProxyText,
  localProxyOptsFromProxy,
  proxyHostLabel,
} from '@/lib/vm-status'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { TabsContent } from '@/components/ui/tabs'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import { HealthDonut } from '@/features/overview/health-gauge'
import {
  vmProxySelection,
  PROXY_RANDOM,
  resolveAccountProxy,
} from '@/features/proxies/account-proxy'
import { ProxySelect } from '@/features/proxies/proxy-select'
import { proxyIsLocal, proxyStatusLabel } from '@/features/proxies/proxy-sort'
import {
  proxyFieldClass,
  proxyLatencyTone,
} from '@/features/proxies/proxy-tone'
import { useLocalProxyLabelOpts } from '@/features/proxies/use-vps-ip'
import { Field } from '@/features/vm/detail-section-primitives'
import { proxyHealthOf } from '@/features/vm/proxy-health'

type VmProxyTabProps = {
  vm: Vm
  proxy: VmProxySnap
  boundId: string
  poolLimit?: number
  poolStatus?: 'pending' | 'success' | 'error'
  dedicated?: ReadonlySet<string>
  pool: VmProxySnap[]
  bindId: string
  canManage: boolean
  busy: (key: string) => boolean
  onBindIdChange: (id: string) => void
  onUnbind: () => Promise<boolean | void> | void
  onBind: (id: string) => void
  onProbe: () => void
  onGeo: () => void
}

export function VmProxyTab(props: VmProxyTabProps) {
  const {
    vm,
    proxy,
    boundId,
    poolLimit = 5,
    dedicated,
    pool,
    bindId,
    canManage,
    busy,
    onBindIdChange,
    onUnbind,
    onBind,
    onProbe,
    onGeo,
  } = props
  const health = proxyHealthOf(vm, proxy)
  const local = !!boundId && proxyIsLocal(proxy)
  const fallbackOpts = useLocalProxyLabelOpts(vm.node_id)
  const labelOpts = localProxyOptsFromProxy(proxy, fallbackOpts)
  const localLabel = localProxyText(labelOpts)
  const { choices, actions, options } = vmProxySelection(pool, poolLimit, {
    platform: isCodexVm(vm) ? 'codex' : 'claude',
    vmId: vm.id,
    owner: vm.owner_user_id,
    nodeId: vm.node_id ?? null,
    labelOpts,
    dedicated,
    excludeId: boundId,
  })
  const unbinding = busy('proxy:unbind')
  const [confirmUnbind, setConfirmUnbind] = useState(false)
  const [next, setNext] = useState('')
  const choice = bindId || PROXY_RANDOM
  const target = options.find((p) => p.id === next)

  return (
    <TabsContent value='proxy' className='space-y-3 pt-4'>
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>
            {local ? '绑定的本地代理' : '绑定的 SOCKS5'}
          </CardTitle>
        </CardHeader>
        <p className='px-6 pb-2 text-xs text-muted-foreground'>
          {local
            ? `${localLabel}：槽内流量与控制面代发请求（换票、刷新、测试）都从所在机器出网。每台 VPS 一条本地代理，绑定额度、测通与测地理都只算这台机器。`
            : '出站经这条代理的 egress 网关。槽内不 Dial SOCKS。'}
        </p>
        <CardContent className='flex flex-wrap gap-6 pt-0'>
          <HealthDonut score={health.score} label='健康' size={80} />
          <div className='min-w-0 flex-1 divide-y'>
            <Field label='绑定 ID'>
              <span className='field-host text-xs'>{boundId || '—'}</span>
            </Field>
            {proxy.label ? (
              <Field label='代理名称'>
                <span className='text-xs'>{proxy.label}</span>
              </Field>
            ) : null}
            <Field label='地址'>
              <span className='field-host text-xs'>
                {proxyHostLabel(proxy, labelOpts)}
              </span>
            </Field>
            <Field label='状态'>
              <span className='flex items-center gap-2'>
                {proxyStatusLabel(proxy)}
                {vm.has_token && !proxy.host && !vm.proxy_id ? (
                  <StatusMark
                    variant='pill'
                    tone={{
                      key: 'bad',
                      text: '缺 SOCKS5',
                      cls: 'bad',
                      label: '缺 SOCKS5 · fail closed',
                    }}
                  />
                ) : null}
              </span>
            </Field>
            <Field label='延迟'>
              <span
                className={cn(
                  'field-metric text-sm',
                  proxyFieldClass(proxyLatencyTone(proxy))
                )}
              >
                {proxy.latency_ms != null ? `${proxy.latency_ms}ms` : '—'}
              </span>
            </Field>
            <Field label='认证'>{proxy.has_auth ? '有' : '无'}</Field>
            <Field label='出口'>
              {proxy.geo?.country || proxy.geo?.timezone ? (
                <span className='flex flex-wrap items-center gap-1.5'>
                  {[proxy.geo.country_code || proxy.geo.country, proxy.geo.city]
                    .filter(Boolean)
                    .map((v) => (
                      <StatusMark
                        key={v}
                        variant='pill'
                        tone={{ key: 'none', text: String(v), cls: 'none' }}
                      />
                    ))}
                  {proxy.geo.timezone ? (
                    <>
                      <StatusMark
                        variant='pill'
                        tone={{
                          key: 'none',
                          text: proxy.geo.timezone,
                          cls:
                            proxy.geo.timezone !== vm.timezone
                              ? 'caution'
                              : 'none',
                        }}
                      />
                      {proxy.geo.timezone !== vm.timezone ? (
                        <span className='text-[11px] text-muted-foreground'>
                          槽位为 {vm.timezone || '—'}
                          {canManage ? '，可在「运维 · 环境」跟随' : ''}
                        </span>
                      ) : null}
                    </>
                  ) : null}
                  {proxy.geo.isp ? (
                    <span className='text-[11px] text-muted-foreground'>
                      {proxy.geo.isp}
                    </span>
                  ) : null}
                </span>
              ) : (
                <span className='text-xs text-muted-foreground'>
                  {proxy.blocked_reason
                    ? 'IPv6 已关闭'
                    : proxy.geo?.error
                      ? '检测失败'
                      : '未检测'}
                </span>
              )}
            </Field>
          </div>
        </CardContent>
      </Card>
      {canManage ? (
        <div className='flex flex-wrap gap-2'>
          {boundId ? (
            <>
              <Button
                size='sm'
                variant='outline'
                onClick={onProbe}
                loading={busy('proxy:probe')}
                disabled={!!proxy.blocked_reason}
              >
                测通
              </Button>
              <Button
                size='sm'
                variant='outline'
                onClick={onGeo}
                loading={busy('proxy:geo')}
                disabled={!!proxy.blocked_reason}
              >
                测地理
              </Button>
              <Button
                size='sm'
                variant='destructive-outline'
                loading={unbinding}
                disabled={busy('proxy:bind')}
                onClick={() => setConfirmUnbind(true)}
              >
                <svg
                  viewBox='0 0 24 24'
                  fill='none'
                  stroke='currentColor'
                  strokeWidth={2}
                  className='size-3.5'
                  aria-hidden
                >
                  <path d='m18.8 12.3 1.7-1.7a5 5 0 0 0-7-7L11.8 5.2M5.2 11.8l-1.7 1.7a5 5 0 0 0 7 7l1.7-1.7M8 2v3M2 8h3m11 11v3m3-3h3' />
                </svg>
                解绑代理
              </Button>
            </>
          ) : null}
          <Button size='sm' variant='ghost' asChild>
            <Link to='/settings/$tab' params={{ tab: 'socks5' }}>
              设置里管理池
            </Link>
          </Button>
        </div>
      ) : null}
      {canManage && (
        <div className='flex flex-wrap items-center gap-2'>
          <ProxySelect
            className='flex-1 max-md:basis-full'
            choices={choices}
            actions={actions}
            status={props.poolStatus}
            currentId={boundId || choice}
            label='选择出口'
            value={choice}
            onChange={onBindIdChange}
          />
          <Button
            size='sm'
            className='max-md:min-h-11'
            onClick={() => setNext(resolveAccountProxy(choice, options))}
            loading={busy('proxy:bind')}
            disabled={
              busy('proxy:unbind') ||
              (choice === PROXY_RANDOM
                ? !options.some((p) => p.random)
                : !options.some((p) => p.id === choice))
            }
          >
            {boundId ? '更换代理' : '绑定'}
          </Button>
        </div>
      )}
      {target && (
        <ConfirmDialog
          open
          onOpenChange={(open) => {
            if (!open) setNext('')
          }}
          title='确认绑定代理'
          desc={`${vm.name || vm.id} 将使用 ${target.label}，连接可能中断。`}
          confirmText='确认绑定'
          handleConfirm={() => {
            onBind(target.id)
            setNext('')
          }}
        />
      )}
      <ConfirmDialog
        open={confirmUnbind}
        onOpenChange={setConfirmUnbind}
        title='解绑代理'
        desc={`解绑 ${vm.id} 代理${boundId ? ` ${boundId}` : ''}，出站停用。`}
        confirmText='解绑代理'
        destructive
        isLoading={unbinding}
        handleConfirm={() => {
          void Promise.resolve(onUnbind()).then(
            (ok) => ok !== false && setConfirmUnbind(false)
          )
        }}
      />
    </TabsContent>
  )
}
