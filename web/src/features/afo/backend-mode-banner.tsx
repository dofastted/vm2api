import { useQuery } from '@tanstack/react-query'
import { ExternalLink, Layers, FlaskConical } from 'lucide-react'
import { Badge } from '@/components/ui/badge'
import { meQueryOptions } from '@/features/auth/queries'

/**
 * Rendered inside AuthenticatedLayout when vm2api runs in `afo` backend mode.
 * Completely hidden in default `standalone` mode.
 */
export function BackendModeBanner() {
  const me = useQuery(meQueryOptions())
  const afoMode = me.data?.afo_mode
  const enabled = me.data?.backend_mode === 'afo' || afoMode?.enabled === true
  if (!enabled) return null

  const panelUrl = afoMode?.panel_url || afoMode?.afo_panel_url || null
  const defaultKernel = afoMode?.default_anthropic_kernel || 'crag-debian13'
  const geminiMock = afoMode?.gemini_mock === true

  return (
    <div
      role='status'
      className='flex flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-sky-500/20 bg-sky-500/[0.06] px-4 py-1.5 text-xs text-foreground max-md:hidden'
    >
      <span className='inline-flex items-center gap-1.5 font-semibold text-sky-700 dark:text-sky-300'>
        <Layers className='size-3.5 shrink-0' aria-hidden='true' />
        AFO 协同后端模式
      </span>
      <span className='text-muted-foreground'>
        主业务管理与供应商操作位于 AFO 面板；当前 vm2api
        提供全局槽位视图与底层设施观测。
      </span>
      <Badge
        variant='outline'
        className='h-5 border-sky-500/30 bg-background/70 px-1.5 font-mono text-[10.5px] font-medium'
      >
        默认内核 {defaultKernel}
      </Badge>
      {geminiMock ? (
        <Badge
          variant='outline'
          className='h-5 gap-1 border-amber-500/40 bg-amber-500/10 px-1.5 text-[10.5px] font-medium text-amber-800 dark:text-amber-300'
        >
          <FlaskConical className='size-3' aria-hidden='true' />
          Gemini 实验性 Mock
        </Badge>
      ) : null}
      {panelUrl ? (
        <a
          href={panelUrl}
          target='_blank'
          rel='noopener noreferrer'
          className='ms-auto inline-flex items-center gap-1 rounded-md border border-sky-500/30 bg-background/80 px-2 py-0.5 text-[11.5px] font-medium text-sky-700 transition-colors hover:bg-sky-500/10 dark:text-sky-300'
        >
          打开 AFO 面板
          <ExternalLink className='size-3' aria-hidden='true' />
        </a>
      ) : null}
    </div>
  )
}
