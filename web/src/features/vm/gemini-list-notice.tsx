import { lazy, Suspense } from 'react'
import type { GeminiInventory } from '@/features/import/gemini-environments'
import { geminiPayloadIssue } from '@/features/import/gemini-operations'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import type { VmKindFilter } from './vm-table'

const GeminiStartupStatus = lazy(() =>
  import('@/features/import/gemini-environments').then((m) => ({
    default: m.GeminiStartupStatus,
  }))
)

function geminiNoticeSummary(
  failed: boolean,
  inventory: GeminiInventory | undefined
): string {
  if (failed) return '读取 Gemini 环境失败，可前往设置诊断宿主服务。'
  if (inventory && !inventory.available) {
    return (
      inventory.host_message ||
      '未检测到可用的 Gemini 宿主服务，请前往设置检查。'
    )
  }
  const payloadIssue = geminiPayloadIssue(inventory)
  if (payloadIssue) return payloadIssue
  if (inventory?.oauth_runtime_issue) {
    return 'Google 宿主运行环境存在异常，部分 Gemini 操作可能受限，请前往设置诊断修复。'
  }
  return 'Google 宿主组件有待维护或更新项，请前往设置查看状态。'
}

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
      <span>{geminiNoticeSummary(failed, inventory)}</span>
      <GeminiMaintenanceLink />
    </div>
  )
}
