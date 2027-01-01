import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { VmProxySnap } from '@/types/panel-vm'
import { localProxyText, type LocalProxyLabelOpts } from '@/lib/vm-status'
import { Label } from '@/components/ui/label'
import { meQueryOptions } from '@/features/auth/queries'
import {
  PROXY_RANDOM,
  vmProxySelection,
} from '@/features/proxies/account-proxy'
import { ProxySelect } from '@/features/proxies/proxy-select'
import {
  readPositive,
  localProxyFitsNode,
  proxyIsLocal,
} from '@/features/proxies/proxy-sort'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { useLocalProxyLabelOpts } from '@/features/proxies/use-vps-ip'

export type CreateExit = {
  platform?: 'claude' | 'codex'
  visible: boolean
  status?: 'pending' | 'success' | 'error'
  value: string
  setValue: (id: string) => void
  options: VmProxySnap[]
  dedicated?: ReadonlySet<string>
  poolLimit: number
  labelOpts: LocalProxyLabelOpts
  proxyId: string | null
}

export function useCreateExit(
  nodeId: string,
  platform: 'claude' | 'codex' = 'claude'
): CreateExit {
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  const px = useQuery({
    ...proxiesQueryOptions(),
    enabled: isAdmin,
  })
  const [picked, setPicked] = useState(PROXY_RANDOM)
  const proxies = isAdmin ? px.data?.proxies || [] : []
  const tot = (isAdmin ? px.data?.totals || {} : {}) as Record<string, unknown>
  const cfg = (isAdmin ? px.data?.config || {} : {}) as Record<string, unknown>
  const poolLimit = readPositive(
    tot,
    'bind_limit',
    readPositive(cfg, 'bind_limit', 5)
  )
  const labelOpts = useLocalProxyLabelOpts(nodeId || null)
  const options = proxies.filter((p) => localProxyFitsNode(p, nodeId || null))
  if (nodeId && !options.some(proxyIsLocal)) {
    const local = proxies.find((p) => p.id === 'px-local')
    if (local) options.push(local)
  }
  const value = isAdmin ? picked : PROXY_RANDOM
  return {
    platform,
    visible: isAdmin,
    status: px.status,
    value,
    setValue: setPicked,
    options,
    poolLimit,
    labelOpts,
    dedicated: new Set(px.data?.config?.degraded_pool_ids),
    proxyId: value === PROXY_RANDOM ? null : value,
  }
}

export function CreateExitField({
  exit,
  remote,
}: {
  exit: CreateExit
  remote: boolean
}) {
  const { choices, actions } = vmProxySelection(exit.options, exit.poolLimit, {
    platform: exit.platform,
    dedicated: exit.dedicated,
    labelOpts: exit.labelOpts,
  })
  return (
    <div className='space-y-1'>
      <Label>出口</Label>
      <ProxySelect
        label='出口'
        status={exit.status}
        actions={actions}
        choices={choices}
        currentId={exit.value}
        value={exit.value}
        onChange={exit.setValue}
      />
      <p className='text-xs text-muted-foreground'>
        本地代理 = {localProxyText(exit.labelOpts)}
        ：槽位与控制面代发请求都从{remote ? '目标节点' : '本机'}
        自身出网，绑定额度按这台 VPS 单独计。
      </p>
    </div>
  )
}
