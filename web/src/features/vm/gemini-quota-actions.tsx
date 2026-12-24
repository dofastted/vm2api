import { useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import { Download, Gauge, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import type { GeminiEnvironment } from '@/features/import/gemini-environments'
import {
  GEMINI_INVENTORY_KEY,
  geminiResource,
  probeGeminiEnvironmentUsage,
  syncGeminiEnvironment,
  unwrapGeminiEnvironment,
  useGeminiBusy,
  useGeminiMutation,
} from '@/features/import/gemini-operations'

/** Gemini 槽：探测额度 / 刷新数据 / 拉取模型。 */
export function GeminiQuotaActions({ vm }: { vm: Vm }) {
  const qc = useQueryClient()
  const busy = useGeminiBusy()
  const env = vm.gemini
  const action = useGeminiMutation({
    mutationFn: async (kind: 'usage' | 'refresh' | 'models') => {
      if (kind === 'usage') {
        return probeGeminiEnvironmentUsage(vm.id)
      }
      return api<GeminiEnvironment>(`${geminiResource(vm.id)}/${kind}`, {
        method: 'POST',
      })
    },
    onSuccess: async (payload, kind) => {
      const updated = unwrapGeminiEnvironment(payload)
      if (updated) {
        await syncGeminiEnvironment(qc, updated)
      } else {
        await qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      }
      toast.success(
        kind === 'usage'
          ? '已通过 agy /usage 更新额度'
          : kind === 'refresh'
            ? '已刷新 Gemini 账号与额度'
            : '已拉取可用模型'
      )
    },
    onError: (error: Error) => toast.error(error.message),
  })
  if (!env || env.auth_method === 'api_key') return null
  const canUsage =
    env.auth_method === 'oauth' &&
    env.auth_state === 'authorized' &&
    env.proxy_ready !== false
  const canRefresh =
    (env.auth_state === 'authorized' || env.auth_state === 'reauth_required') &&
    env.proxy_ready !== false
  const canModels = env.auth_state === 'authorized' && env.proxy_ready !== false
  return (
    <div
      data-row-actions
      className='flex flex-wrap items-center gap-1'
      onClick={(event) => event.stopPropagation()}
      onKeyDown={(event) => event.stopPropagation()}
    >
      <Button
        type='button'
        size='sm'
        variant='ghost'
        className='h-6 gap-1 px-1.5 text-[11px] text-muted-foreground'
        disabled={busy || !canUsage}
        loading={action.isPending && action.variables === 'usage'}
        title={
          canUsage
            ? '通过 agy /usage 探测当前账号最新可用额度'
            : '仅已授权且代理就绪的 OAuth 账号支持 agy /usage 探测'
        }
        onClick={() => action.mutate('usage')}
      >
        <Gauge className='size-3' />
        探测额度
      </Button>
      <Button
        type='button'
        size='sm'
        variant='ghost'
        className='h-6 gap-1 px-1.5 text-[11px] text-muted-foreground'
        disabled={busy || !canRefresh}
        loading={action.isPending && action.variables === 'refresh'}
        title='刷新上游账号状态与配额窗口'
        onClick={() => action.mutate('refresh')}
      >
        <RefreshCw className='size-3' />
        刷新数据
      </Button>
      <Button
        type='button'
        size='sm'
        variant='ghost'
        className='h-6 gap-1 px-1.5 text-[11px] text-muted-foreground'
        disabled={busy || !canModels}
        loading={action.isPending && action.variables === 'models'}
        title='从上游重新拉取可调用模型列表'
        onClick={() => action.mutate('models')}
      >
        <Download className='size-3' />
        拉取模型
      </Button>
    </div>
  )
}
