import { useEffect, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import {
  isAutoSlotName,
  originalSlotLabel,
  slotCodeOf,
  slotCustomName,
} from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'

export const VM_DISPLAY_NAME_MAX = 80

type VmNameFieldProps = {
  vm: Vm
  canEdit: boolean
  saving: boolean
  onSave: (name: string) => void
}

export function VmNameField({ vm, canEdit, saving, onSave }: VmNameFieldProps) {
  const code = slotCodeOf(vm)
  const original = originalSlotLabel(vm)
  const custom = slotCustomName(vm)
  const current =
    custom || (isAutoSlotName(vm.name) ? '' : String(vm.name || '').trim())
  const currentId = String(vm.id || '')
  const [draft, setDraft] = useState(current)
  useEffect(() => setDraft(current), [current])
  const next = draft.trim()
  const dirty = next !== current
  const tooLong = [...next].length > VM_DISPLAY_NAME_MAX
  const canClearToCode = Boolean(code && current && !next)

  if (!canEdit) {
    return (
      <div className='mb-4 flex flex-wrap items-baseline gap-x-4 gap-y-1 text-sm'>
        {code ? (
          <span className='text-muted-foreground'>
            槽位编号{' '}
            <span className='font-mono text-xs text-foreground'>{code}</span>
          </span>
        ) : null}
        {original && <span>{original}</span>}
        <span>
          自定义名称 <span className='font-medium'>{current || '—'}</span>
        </span>
        <span className='text-muted-foreground'>
          ID <span className='font-mono text-xs'>{currentId}</span>
        </span>
      </div>
    )
  }

  return (
    <div className='mb-4 space-y-2'>
      <form
        autoComplete='off'
        className='flex w-full flex-wrap items-end gap-2 sm:w-auto'
        onSubmit={(event) => {
          event.preventDefault()
          if (saving || !dirty || tooLong) return
          if (next) {
            onSave(next)
          } else if (canClearToCode) {
            onSave(vm.slot_code || vm.id)
          }
        }}
      >
        <div className='min-w-0 flex-1 space-y-1 sm:flex-none'>
          <Label
            htmlFor='vm-display-name'
            className='text-xs text-muted-foreground'
          >
            自定义名称
          </Label>
          <Input
            id='vm-display-name'
            value={draft}
            placeholder={code ? `默认 ${code}` : '输入自定义名称'}
            maxLength={VM_DISPLAY_NAME_MAX}
            disabled={saving}
            spellCheck={false}
            className='h-8 w-full sm:w-56'
            aria-label='自定义名称'
            onChange={(event) => setDraft(event.target.value)}
          />
        </div>
        <Button
          size='sm'
          type='submit'
          className='cursor-pointer'
          disabled={saving || !dirty || (!next && !canClearToCode) || tooLong}
          loading={saving}
        >
          保存名称
        </Button>
      </form>
      <p className='text-xs text-muted-foreground'>
        {original && `现号 ${code} · ${original} · ID ${vm.id}。`}
        名称只用于面板显示。
      </p>
      {tooLong ? (
        <p className='text-xs text-[color:var(--status-bad)]'>
          名称最长 {VM_DISPLAY_NAME_MAX} 个字符
        </p>
      ) : null}
    </div>
  )
}
