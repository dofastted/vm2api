import type { MainPoolKind } from '@/types/panel-pools'
import Claude from '@lobehub/icons/es/Claude/components/Color'
import OpenAI from '@lobehub/icons/es/OpenAI/components/Mono'

export function VendorIcon({ pool }: { pool: MainPoolKind }) {
  const size = 'size-4 shrink-0'
  if (pool === 'google')
    return <img src='/model-icons/google-color.svg' alt='' className={size} />
  if (pool === 'openai')
    return (
      <OpenAI aria-hidden className={`${size} text-[color:var(--status-ok)]`} />
    )
  return <Claude aria-hidden className={size} />
}
