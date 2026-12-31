import { lazy, Suspense } from 'react'
import type { GeminiInventory } from '@/features/import/gemini-environments'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import type { VmKindFilter } from './vm-table'

const GeminiStartupStatus = lazy(() =>
  import('@/features/import/gemini-environments').then((m) => ({
    default: m.GeminiStartupStatus,
  }))
)

/** 列表上方的 Gemini 宿主提示：读取失败、启动状态或需要维护。 */
export function GeminiListNotice({
  kind,
  isAdmin,
  failed,
  inventory,
  needsMaintenance,
}: {
  kind: VmKindFilter
  isAdmin: boolean
  failed: boolean
  inventory: GeminiInventory | undefined
  needsMaintenance: boolean
}) {
  if (isAdmin && kind === 'gemini' && failed) {
    return (
      <div className='mt-3 space-y-1'>
        <p role='alert' className='text-sm text-destructive'>
          读取 Gemini 环境失败，可前往设置诊断宿主服务。
        </p>
        <GeminiMaintenanceLink />
      </div>
    )
  }
  if (kind === 'gemini' && inventory) {
    return (
      <div className='mt-3'>
        <Suspense fallback={null}>
          <GeminiStartupStatus inventory={inventory} />
        </Suspense>
      </div>
    )
  }
  if (!isAdmin || !needsMaintenance) return null
  return (
    <div
      role='status'
      className='mt-3 flex flex-wrap items-center gap-x-2 gap-y-1 rounded-lg border border-[color:var(--status-caution-border)] bg-[color:var(--status-caution-bg)] px-3 py-2 text-sm text-foreground'
    >
      <span>Google 宿主组件需要同步或维护，部分 Gemini 操作受限。</span>
      <GeminiMaintenanceLink />
    </div>
  )
}
