import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ChoiceTiles } from '@/components/choice-tiles'
import {
  bytes,
  cores,
  sizeKey,
  sizeOf,
  sizeProblem,
  SIZES,
  type Host,
  type SizeDraft,
} from './model'
import type { MachineKind } from './queries'

const MiB = 1024 ** 2

/** 几档常用规格，加一个自定义。放不下的档位不能选，并写明原因。KVM 另外要填磁盘。 */
export function SizePicker({
  draft,
  onChange,
  host,
  kind,
  diskMin = 5,
}: {
  draft: SizeDraft
  onChange: (next: SizeDraft) => void
  host: Host
  kind: MachineKind
  /** 磁盘只能扩大：改大小时是现在的大小。 */
  diskMin?: number
}) {
  const custom = draft.preset === 'custom'
  const kvm = kind === 'kvm'
  const size = sizeOf(draft, kind)
  const shrunk = kvm && size?.disk_gb != null && size.disk_gb < diskMin
  const problem = shrunk
    ? `磁盘不能小于 ${diskMin} GB`
    : size
      ? sizeProblem(size, host)
      : null
  return (
    <div className='space-y-2'>
      <ChoiceTiles
        label='大小'
        value={draft.preset}
        onChange={(preset) => onChange({ ...draft, preset })}
        className='grid-cols-2 sm:grid-cols-4'
        choices={[
          ...SIZES.map((s) => {
            const no = sizeProblem(kvm ? { ...s, disk_gb: 5 } : s, host)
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
              min={kvm ? 1 : 0.1}
              step={kvm ? 1 : 0.1}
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
      {kvm ? (
        <div className='space-y-1.5 pt-1'>
          <Label htmlFor='machine-disk'>磁盘（GB）</Label>
          <Input
            id='machine-disk'
            type='number'
            inputMode='numeric'
            className='sm:max-w-48'
            min={diskMin}
            step={1}
            value={draft.diskGb}
            onChange={(e) => onChange({ ...draft, diskGb: e.target.value })}
          />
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
