import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { ScheduleState, Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { expiresAtToMs } from '@/lib/fable-status'
import {
  availabilityStateOf,
  isRestrictedSchedule,
  restrictionBadgeText,
  restrictionUntilOf,
} from '@/lib/vm-status'
import { Switch } from '@/components/ui/switch'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { meQueryOptions } from '@/features/auth/queries'
import { isReadOnlyRole } from '@/features/auth/read-only'
import {
  GEMINI_INVENTORY_KEY,
  geminiResource,
} from '@/features/import/gemini-operations'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { vmQueryOptions, vmsListQueryOptions } from '@/features/vm/queries'

function formatRestrictionUntil(until: number | null | undefined): string {
  const ms = expiresAtToMs(until)
  if (!ms) return ''
  return new Date(ms).toLocaleString()
}

export function vmSchedulableProps(vm: Vm) {
  const restricted = isRestrictedSchedule(vm)
  const available = availabilityStateOf(vm) === 'available'
  const scheduleState: ScheduleState | undefined = vm.schedule_state
  return {
    vmId: vm.id,
    isGemini: Boolean(vm.gemini),
    disabled: vm.gemini?.auth_state === 'disabled',
    // 二态口径：available（含受限）开关为开；unavailable 中 off/unschedulable 为关。
    schedulable: available
      ? true
      : scheduleState
        ? scheduleState === 'on'
        : vm.schedulable !== false,
    scheduleState,
    restricted,
    restrictionLabel: restrictionBadgeText(vm),
    restrictionUntil: restrictionUntilOf(vm),
    restrictionReason: vm.restriction_reason,
    unschedulableText: vm.unschedulable_text || vm.unschedulable_reason || null,
  }
}

export function SchedulableSwitch({
  vmId,
  isGemini = false,
  disabled = false,
  schedulable,
  scheduleState,
  restricted: restrictedProp,
  restrictionLabel,
  restrictionUntil,
  unschedulableText,
  className,
  readOnly: readOnlyProp,
}: {
  vmId: string
  isGemini?: boolean
  disabled?: boolean
  schedulable: boolean
  scheduleState?: ScheduleState
  restricted?: boolean
  restrictionLabel?: string | null
  restrictionUntil?: number | null
  restrictionReason?: string | null
  unschedulableText?: string | null
  className?: string
  /**
   * 只读客户不出现开关。列表 / 机架 / 矩阵每行都从页面级 `VmActionsContext`
   * 取这个值传进来，不在每行各自订阅一次 `/me`。
   */
  readOnly?: boolean
}) {
  // 列表 / 机架 / 矩阵 / 详情卡由父组件从 VmActionsContext 传入；只有单槽详情页
  // 这种不在 VmActionsProvider 里的地方才自己读 `/me`（缺角色按只读处理）。
  const self = readOnlyProp === undefined
  const me = useQuery({
    ...meQueryOptions(),
    enabled: self,
    subscribed: self,
  })
  const readOnly = readOnlyProp ?? isReadOnlyRole(me.data?.role)
  const qc = useQueryClient()
  const restricted = restrictedProp ?? scheduleState === 'restricted'
  const [optimistic, setOptimistic] = useState<boolean | null>(null)
  const checked = optimistic ?? schedulable
  const mutation = useMutation({
    mutationFn: (next: boolean) =>
      api(
        isGemini
          ? `${geminiResource(vmId)}/schedulable`
          : `/api/panel/vms/${encodeURIComponent(vmId)}/schedulable`,
        {
          method: 'POST',
          body: JSON.stringify({ schedulable: next }),
        }
      ),
    onMutate: (next) => setOptimistic(next),
    onSuccess: async (_data, next) => {
      toast.success(next ? '已开启调度' : '已关闭调度')
      await Promise.all(
        isGemini
          ? [
              qc.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
              qc.invalidateQueries({
                queryKey: dashboardQueryOptions().queryKey,
              }),
            ]
          : [
              qc.invalidateQueries({
                queryKey: vmsListQueryOptions().queryKey,
              }),
              qc.invalidateQueries({
                queryKey: dashboardQueryOptions().queryKey,
              }),
              qc.invalidateQueries({ queryKey: vmQueryOptions(vmId).queryKey }),
            ]
      )
    },
    onError: (error: Error) => {
      setOptimistic(null)
      toast.error(error.message)
    },
    onSettled: () => setOptimistic(null),
  })

  const untilText = formatRestrictionUntil(restrictionUntil)
  const tooltip = disabled
    ? '环境已停用，请先在详情中重新授权'
    : scheduleState === 'unschedulable' && !checked
      ? `不可调度：${unschedulableText || '错误'}。处理后点击重新开启调度`
      : restricted && checked
        ? untilText
          ? `可用（受限${restrictionLabel ? `：${restrictionLabel}` : ''}，至 ${untilText}）`
          : `可用（受限${restrictionLabel ? `：${restrictionLabel}` : ''}）`
        : checked
          ? '点击关闭调度'
          : '点击开启调度'

  if (readOnly) return null
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span
          className={className}
          onClick={(e) => e.stopPropagation()}
          onKeyDown={(e) => e.stopPropagation()}
        >
          <Switch
            checked={checked}
            disabled={disabled || mutation.isPending}
            onCheckedChange={(next) => mutation.mutate(next)}
            aria-label={tooltip}
          />
        </span>
      </TooltipTrigger>
      <TooltipContent>{tooltip}</TooltipContent>
    </Tooltip>
  )
}
