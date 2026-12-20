import { useId, useState, useEffect } from 'react'
import type { Vm } from '@/types/panel-vm'
import { isAutoSlotName, slotCodeOf, slotCustomName } from '@/lib/vm-kind'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { VmDialogActions } from './vm-dialog-actions'

/** Matches `VM_DISPLAY_NAME_MAX` in vm-registry. */
export const VM_DISPLAY_NAME_MAX = 80

type VmNameFieldProps = {
  vm: Vm
  canEdit: boolean
  saving: boolean
  onSave: (name: string) => void
}

/** Panel display name for the slot. */
export function VmNameField({ vm, canEdit, saving, onSave }: VmNameFieldProps) {
  const code = slotCodeOf(vm)
  const custom = slotCustomName(vm)
  const current =
    custom || (isAutoSlotName(vm.name) ? '' : String(vm.name || '').trim())
  const currentId = String(vm.id || '')
  const formId = useId()
  const [edit, setEdit] = useState<{ name: string; original: string } | null>(
    null
  )
  const draft = edit?.name ?? current
  useEffect(() => {
    if (edit && current === edit.name.trim()) setEdit(null)
  }, [current, edit])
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
        id={formId}
        autoComplete='off'
        className='flex w-full flex-wrap items-end gap-2 sm:w-auto'
        onSubmit={(event) => {
          event.preventDefault()
          if (saving || !dirty || tooLong) return
          if (next) {
            onSave(next)
          } else if (canClearToCode) {
            onSave(code)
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
            onChange={(event) =>
              setEdit(
                event.target.value === current
                  ? null
                  : {
                      name: event.target.value,
                      original: edit?.original ?? current,
                    }
              )
            }
          />
        </div>
      </form>
      {edit && edit.original !== current && (
        <p role='alert'>远端名称已变更，请核对后再保存。</p>
      )}
      <VmDialogActions pending={saving}>
        {edit && (
          <Button
            size='sm'
            variant='outline'
            disabled={saving}
            onClick={() => setEdit(null)}
          >
            放弃修改
          </Button>
        )}
        <Button
          form={formId}
          size='sm'
          type='submit'
          className='cursor-pointer'
          disabled={saving || !dirty || (!next && !canClearToCode) || tooLong}
          loading={saving}
        >
          保存名称
        </Button>
      </VmDialogActions>
      <p className='text-xs text-muted-foreground'>名称只用于面板显示。</p>
      {tooLong ? (
        <p className='text-xs text-[color:var(--status-bad)]'>
          名称最长 {VM_DISPLAY_NAME_MAX} 个字符
        </p>
      ) : null}
    </div>
  )
}
