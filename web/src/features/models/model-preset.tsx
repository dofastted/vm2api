import { Button } from '@/components/ui/button'
import type { ModelEntry } from './policy'
import { presetChanges } from './preset-changes'

type Entry = Omit<ModelEntry, 'id'>
export function PresetDiff({
  model,
  preset,
  onModel,
}: {
  model: Entry
  preset: Entry
  onModel: (fn: (rec: Entry) => void) => void
}) {
  const changes = presetChanges(model, preset)
  if (!changes.length) return null
  return (
    <details className='rounded-md border p-3 text-sm'>
      <summary className='cursor-pointer font-medium'>
        与当前版本预设不同（{changes.length} 项）
      </summary>
      <p className='my-2 text-xs text-muted-foreground'>
        只更新选中的参数。关闭后点击「保存」生效。
      </p>
      {changes.map(({ label, current, next, apply }) => (
        <div
          key={label}
          className='flex flex-wrap items-center gap-2 border-t py-1'
        >
          <span>{label}</span>
          <span className='min-w-0 flex-1 font-mono text-xs break-all'>
            {current} → {next}
          </span>
          <Button
            type='button'
            variant='outline'
            size='sm'
            aria-label={`应用预设：${label}`}
            onClick={() => onModel(apply)}
          >
            应用
          </Button>
        </div>
      ))}
    </details>
  )
}
