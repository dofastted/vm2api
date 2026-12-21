import { useRef } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import type { Vm } from '@/types/panel-vm'
import { toast } from 'sonner'
import { patchVm } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { SCHEDULER_POOLS_KEY } from '@/features/pools/queries'
import { ZeroInjectNotice } from '@/features/system/zero-inject-warning'
import {
  SLOT_PERSONA_OPTIONS,
  SLOT_PROMPT_MASK_OPTIONS,
  normalizeSlotPersonaPreset,
  normalizeSlotPromptMaskOverride,
  slotPersonaLabel,
  slotPersonaPatchValue,
  slotPromptMaskLabel,
  slotPromptMaskPatchValue,
  type SlotPersonaPreset,
  type SlotPromptMaskOverride,
} from '@/features/vm/persona-contract'
import { vmQueryOptions } from '@/features/vm/queries'
import { useVmPerms } from '@/features/vm/vm-perms'
import { useVmWrite, useBoundConfirm } from './use-vm-write'
import { VmConfirmDialog } from './vm-confirm-dialog'
import { VmDialogPending } from './vm-dialog-actions'

export function VmPersonaEditor({ id, vm }: { id: string; vm: Vm }) {
  const qc = useQueryClient()
  const trigger = useRef<HTMLButtonElement>(null)
  const configured = normalizeSlotPersonaPreset(vm.persona_preset)
  const resolved = normalizeSlotPersonaPreset(
    vm.resolved_persona_preset,
    configured
  )
  const maskOverride = normalizeSlotPromptMaskOverride(vm.prompt_mask_override)
  const inherits = configured === 'inherit'
  const canEdit = useVmPerms().admin
  const updatePersona = useVmWrite(id, '更新出站协议', {
    mutationFn: (next: SlotPersonaPreset) =>
      patchVm(id, { persona_preset: slotPersonaPatchValue(next) }),
    onSuccess: async (_data, next) => {
      toast.success(
        next === 'inherit'
          ? '出站协议已改为跟随 system提示词'
          : `单账号系统提示词版本已更新：${slotPersonaLabel(next)}`
      )
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmQueryOptions(id).queryKey }),
        qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
    },
    onError: (error: Error) =>
      toast.error(`更新系统提示词版本失败：${error.message}`),
  })
  const updateMask = useVmWrite(id, '更新遮蔽策略', {
    mutationFn: (next: SlotPromptMaskOverride) =>
      patchVm(id, { prompt_mask_override: slotPromptMaskPatchValue(next) }),
    onSuccess: async (_data, next) => {
      toast.success(`槽位提示词遮蔽策略已更新：${slotPromptMaskLabel(next)}`)
      await Promise.all([
        qc.invalidateQueries({ queryKey: vmQueryOptions(id).queryKey }),
        qc.invalidateQueries({ queryKey: SCHEDULER_POOLS_KEY }),
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
      ])
    },
    onError: (error: Error) =>
      toast.error(`更新遮蔽策略失败：${error.message}`),
  })

  const [zeroConfirmOpen, setZeroConfirmOpen] = useBoundConfirm(
    [id, configured, resolved, canEdit],
    updatePersona.isPending
  )
  const handlePersonaChange = (val: string) => {
    const next = val as SlotPersonaPreset
    if (next === configured) return
    if (next === 'zero' && configured !== 'zero') {
      setZeroConfirmOpen(true)
      return
    }
    updatePersona.mutate(next)
  }

  return (
    <section className='rounded-lg border bg-card p-4'>
      <VmDialogPending
        pending={updatePersona.isPending || updateMask.isPending}
      />
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div>
          <h3 className='text-sm font-medium'>出站协议</h3>
          <div className='mt-0.5 text-xs text-muted-foreground'>
            实际生效：{slotPersonaLabel(resolved)}
          </div>
        </div>
        {inherits || !canEdit ? null : (
          <Button
            size='sm'
            variant='outline'
            disabled={updatePersona.isPending}
            onClick={() => updatePersona.mutate('inherit')}
          >
            {updatePersona.isPending ? '恢复中…' : '恢复跟随全局'}
          </Button>
        )}
      </div>

      <div className='mt-3 grid gap-4 border-t pt-3 sm:grid-cols-2'>
        <div className='space-y-1.5'>
          <Label htmlFor={`vm-persona-preset-${id}`} className='text-xs'>
            单账号系统提示词版本
          </Label>
          <Select
            value={configured}
            disabled={!canEdit || updatePersona.isPending}
            onValueChange={handlePersonaChange}
          >
            <SelectTrigger ref={trigger} id={`vm-persona-preset-${id}`}>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {SLOT_PERSONA_OPTIONS.map((opt) => (
                <SelectItem key={opt.value} value={opt.value}>
                  {opt.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>

        <div className='space-y-1.5'>
          <Label htmlFor={`vm-prompt-mask-${id}`} className='text-xs'>
            单账号提示词回包遮蔽与计费扣减
          </Label>
          <Select
            value={maskOverride}
            disabled={!canEdit || updateMask.isPending}
            onValueChange={(val) =>
              updateMask.mutate(val as SlotPromptMaskOverride)
            }
          >
            <SelectTrigger id={`vm-prompt-mask-${id}`}>
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {SLOT_PROMPT_MASK_OPTIONS.map((opt) => (
                <SelectItem key={opt.value} value={opt.value}>
                  {opt.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      </div>

      {configured === 'zero' ? <ZeroInjectNotice className='mt-3' /> : null}

      <p className='mt-3 text-xs leading-relaxed text-muted-foreground'>
        Claude 槽位统一使用{' '}
        <Link to='/system' className='underline underline-offset-4'>
          system提示词
        </Link>{' '}
        的同一套预设与注入控制。优先级：走显式分组池时「池成员覆写 &gt;
        分组池配置 &gt; 单账号配置 &gt; 全局
        /system」；继承全局池或直调时「单账号配置 &gt; 全局 /system」。
      </p>

      <VmConfirmDialog
        vm={vm}
        title='高风险警告：确认开启 0 注入？'
        desc={<ZeroInjectNotice />}
        isLoading={updatePersona.isPending}
        error={updatePersona.error}
        confirmText='已知晓风险，确认开启'
        returnFocusRef={trigger}
        open={zeroConfirmOpen}
        onOpenChange={setZeroConfirmOpen}
        handleConfirm={() =>
          updatePersona.mutate('zero', {
            onSuccess: () => setZeroConfirmOpen(false),
          })
        }
      />
    </section>
  )
}
