import { cn } from '@/lib/utils'
import { STATE_META, type LifecycleState } from './shared'

export function StateText({ state }: { state: LifecycleState }) {
  const m = STATE_META[state] ?? STATE_META.active
  return <span className={cn('font-medium', m.tone)}>{m.label}</span>
}
