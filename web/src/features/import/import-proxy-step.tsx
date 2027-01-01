import { useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { VmProxySnap } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { Button } from '@/components/ui/button'
import { Textarea } from '@/components/ui/textarea'
import { StatusMark } from '@/components/status-mark'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  vmProxySelection,
  PROXY_RANDOM,
  resolveAccountProxy,
} from '@/features/proxies/account-proxy'
import { ProxySelect } from '@/features/proxies/proxy-select'
import {
  proxyBoundIds,
  proxyIsInvalid,
  proxyIsLocal,
  proxyStatusLabel,
  proxyLabel,
  readPositive,
} from '@/features/proxies/proxy-sort'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { useLocalProxyLabelOpts } from '@/features/proxies/use-vps-ip'

type ImportResp = {
  added?: number
  skipped?: number
  bound?: { id?: string; bound_vm_id?: string }
  items?: VmProxySnap[]
}

function parseSocksHint(text: string): { host: string; port: string } | null {
  const line =
    String(text || '')
      .split(/\r?\n/)
      .map((s) => s.trim())
      .find(Boolean) || ''
  if (!line) return null
  try {
    if (/^(socks5h?|http):\/\//i.test(line)) {
      const url = new URL(line)
      return {
        host: url.hostname.replace(/^\[|\]$/g, ''),
        port: url.port || (url.protocol === 'http:' ? '80' : '1080'),
      }
    }
    const bracketed = line.match(/^(\[[^\]]+\]):(\d+)/)
    if (bracketed) {
      const url = new URL(`socks5://${bracketed[1]}:${bracketed[2]}`)
      return { host: url.hostname.slice(1, -1), port: url.port }
    }
  } catch {
    return null
  }
  const parts = line.split(':')
  if (parts.length >= 2 && parts[0] && /^\d+$/.test(parts[1])) {
    return { host: parts[0], port: parts[1] }
  }
  return null
}

export function ImportProxyStep({
  vmId,
  nodeId,
  platform,
}: {
  platform?: 'claude' | 'codex'
  vmId: string
  nodeId?: string | null
}) {
  const px = useQuery(proxiesQueryOptions())
  const qc = useQueryClient()
  const pasteRef = useRef<HTMLTextAreaElement>(null)
  const [busy, setBusy] = useState(false)

  const proxies = px.data?.proxies || []
  const tot = (px.data?.totals || {}) as Record<string, unknown>
  const cfg = (px.data?.config || {}) as Record<string, unknown>
  const poolLimit = readPositive(
    tot,
    'bind_limit',
    readPositive(cfg, 'bind_limit', 5)
  )
  const [choice, setChoice] = useState(PROXY_RANDOM)
  const bound = proxies.find((p) => proxyBoundIds(p).includes(vmId)) || null
  const labelOpts = useLocalProxyLabelOpts(nodeId)

  const { choices, actions, options } = vmProxySelection(proxies, poolLimit, {
    platform,
    vmId,
    nodeId,
    labelOpts,
    dedicated: new Set(px.data?.config?.degraded_pool_ids),
    excludeId: bound?.id,
  })
  const refresh = () =>
    Promise.all([
      qc.invalidateQueries({ queryKey: proxiesQueryOptions().queryKey }),
      qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
    ])

  const bindOne = useMutation({
    mutationFn: (id: string) =>
      api(`/api/panel/proxies/${encodeURIComponent(id)}/bind`, {
        method: 'POST',
        body: JSON.stringify({ vm_id: vmId }),
      }),
    onSuccess: async () => {
      setChoice(PROXY_RANDOM)
      toast.success('已绑到本槽')
      await refresh()
    },
    onError: (error: Error) => toast.error(importErrorMessage(error)),
  })

  async function flushPaste() {
    const el = pasteRef.current
    const text = (el?.value || '').trim()
    if (!text) {
      toast.error('请先粘贴代理配置')
      return false
    }
    if (!vmId) {
      toast.error('请先选择空槽')
      return false
    }
    setBusy(true)
    try {
      const d = await api<ImportResp>('/api/panel/proxies/import', {
        method: 'POST',
        body: JSON.stringify({ text, bind_vm_id: vmId }),
      })
      if (el) el.value = ''
      if (d.bound?.id || d.bound?.bound_vm_id) {
        toast.success('已写入 SOCKS5 并绑到本槽')
        await refresh()
        return true
      }
      await refresh()
      const hint = parseSocksHint(text)
      const existing =
        d.items?.[0] ||
        (hint
          ? proxies.find(
              (p) => p.host === hint.host && String(p.port) === hint.port
            )
          : undefined)
      if (existing?.id) {
        await api(
          `/api/panel/proxies/${encodeURIComponent(existing.id)}/bind`,
          {
            method: 'POST',
            body: JSON.stringify({ vm_id: vmId }),
          }
        )
        toast.success('该条已在池中，已绑到本槽')
        await refresh()
        return true
      }
      toast.error('未能绑到本槽')
      return false
    } catch (error) {
      toast.error(importErrorMessage(error as Error))
      return false
    } finally {
      setBusy(false)
    }
  }

  const pending = busy || bindOne.isPending

  return (
    <div className='space-y-3'>
      <div className='flex flex-wrap items-center gap-2'>
        <ProxySelect
          className='min-w-0 flex-1'
          choices={choices}
          actions={actions}
          currentId={bound?.id || choice}
          status={px.status}
          value={choice}
          onChange={setChoice}
          label='选择出口'
          disabled={pending}
        />
        <Button
          type='button'
          variant='outline'
          size='sm'
          disabled={
            pending ||
            (choice === PROXY_RANDOM
              ? !options.some((p) => p.random)
              : !options.some((p) => p.id === choice))
          }
          onClick={() => bindOne.mutate(resolveAccountProxy(choice, options))}
        >
          {bound ? `为 ${vmId} 换绑` : '绑定代理'}
        </Button>
        {bound ? (
          <StatusMark
            tone={{
              key: 'proxy',
              text: `${proxyLabel(bound, labelOpts)} · ${proxyStatusLabel(bound)}${
                bound.latency_ms != null && !proxyIsLocal(bound)
                  ? ` ${bound.latency_ms}ms`
                  : ''
              }`,
              cls: bound.blocked_reason
                ? 'off'
                : proxyIsInvalid(bound)
                  ? 'bad'
                  : 'ok',
            }}
            variant='pill'
          />
        ) : null}
      </div>

      <div className='space-y-2'>
        <Textarea
          ref={pasteRef}
          rows={2}
          aria-label='粘贴 SOCKS5'
          placeholder={
            'host:port:user:pass\nsocks5://user:pass@host:1080\nhttp://user:pass@host:8080'
          }
        />
        <Button
          type='button'
          size='sm'
          variant='default'
          disabled={pending}
          loading={pending}
          onClick={() => void flushPaste()}
        >
          保存代理配置
        </Button>
      </div>

      <p className='text-xs text-muted-foreground'>
        {bound
          ? `换绑或保存配置将更换 ${vmId} 的当前出口，连接可能中断。`
          : '保存代理配置后将绑定到本槽。'}
        账密只入库不回显。
      </p>
    </div>
  )
}
