import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ChoiceTiles } from '@/components/choice-tiles'
import {
  bytes,
  cores,
  sizeKey,
  sizeOf,
  SIZES,
  tooBig,
  type Host,
  type SizeDraft,
} from './model'

const MiB = 1024 ** 2

/** 几档常用规格，加一个自定义。放不下的档位不能选，并写明原因。 */
export function SizePicker({
  draft,
  onChange,
  host,
}: {
  draft: SizeDraft
  onChange: (next: SizeDraft) => void
  host: Host
}) {
  const custom = draft.preset === 'custom'
  const size = sizeOf(draft)
  const problem = custom && size ? tooBig(size, host) : null
  return (
    <div className='space-y-2'>
      <ChoiceTiles
        label='大小'
        value={draft.preset}
        onChange={(preset) => onChange({ ...draft, preset })}
        className='grid-cols-2 sm:grid-cols-4'
        choices={[
          ...SIZES.map((s) => {
            const no = tooBig(s, host)
            return {
              value: sizeKey(s),
              title: cores(s.cpus),
              detail: no ?? `${bytes(s.memory_mb * MiB)} 内存`,
              disabled: no != null,
            }
          }),
          { value: 'custom', title: '自定义', detail: '自己填' },
        ]}
      />
      {custom ? (
        <div className='grid grid-cols-2 gap-3'>
          <div className='space-y-1.5'>
            <Label htmlFor='machine-cpus'>CPU（核）</Label>
            <Input
              id='machine-cpus'
              type='number'
              inputMode='decimal'
              min={0.1}
              step={0.1}
              value={draft.cpus}
              onChange={(e) => onChange({ ...draft, cpus: e.target.value })}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor='machine-memory'>内存（GB）</Label>
            <Input
              id='machine-memory'
              type='number'
              inputMode='decimal'
              min={0.1}
              step={0.1}
              value={draft.memoryGb}
              onChange={(e) => onChange({ ...draft, memoryGb: e.target.value })}
            />
          </div>
        </div>
      ) : null}
      {problem ? (
        <p role='alert' className='text-sm text-destructive'>
          {problem}
        </p>
      ) : null}
    </div>
  )
}
