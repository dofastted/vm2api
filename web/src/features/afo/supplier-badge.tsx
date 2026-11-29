import type { Vm } from '@/types/panel-vm'
import { FlaskConical, Tag } from 'lucide-react'
import { cn } from '@/lib/utils'
import { isMockGeminiSlot, supplierDisplayLabel, supplierOfSlot } from './types'

export function SupplierBadge({
  vm,
  compact = false,
  showUntagged = false,
  onClick,
  className,
}: {
  vm: Pick<Vm, 'supplier' | 'supplier_id' | 'supplier_name' | 'gemini'>
  compact?: boolean
  showUntagged?: boolean
  onClick?: () => void
  className?: string
}) {
  const tag = supplierOfSlot(vm)
  if (!tag && !showUntagged) return null

  const label = supplierDisplayLabel(tag)
  const title = tag
    ? [
        `供应商：${label}`,
        tag.supplier_name && tag.supplier_id !== tag.supplier_name
          ? `ID：${tag.supplier_id}`
          : null,
        tag.supplier_email ? `邮箱：${tag.supplier_email}` : null,
        tag.supplier_tier ? `等级：${tag.supplier_tier}` : null,
        tag.external_source ? `来源：${tag.external_source}` : null,
        onClick ? '点击编辑供应商标记' : null,
      ]
        .filter(Boolean)
        .join('\n')
    : onClick
      ? '未标记供应商 · 点击添加标记'
      : '未标记供应商'

  const baseClass = cn(
    'inline-flex max-w-[140px] shrink-0 items-center gap-1 rounded-[4px] border leading-none font-medium',
    compact ? 'px-1 py-[2px] text-[10px]' : 'px-1.5 py-0.5 text-[11px]',
    tag
      ? 'border-indigo-500/30 bg-indigo-500/10 text-indigo-800 dark:text-indigo-300'
      : 'border-dashed border-border bg-muted/40 text-muted-foreground',
    onClick &&
      'cursor-pointer transition-colors hover:border-indigo-500/60 hover:bg-indigo-500/15 focus-visible:outline-2 focus-visible:outline-ring',
    className
  )

  if (onClick) {
    return (
      <button
        type='button'
        data-row-stop='true'
        title={title}
        aria-label={
          tag ? `供应商 ${label}，点击编辑` : '未标记供应商，点击标记'
        }
        onClick={(e) => {
          e.stopPropagation()
          onClick()
        }}
        onKeyDown={(e) => e.stopPropagation()}
        className={baseClass}
      >
        <Tag
          className={compact ? 'size-2.5 shrink-0' : 'size-3 shrink-0'}
          aria-hidden='true'
        />
        <span className='truncate'>{label}</span>
      </button>
    )
  }

  return (
    <span title={title} className={baseClass}>
      <Tag
        className={compact ? 'size-2.5 shrink-0' : 'size-3 shrink-0'}
        aria-hidden='true'
      />
      <span className='truncate'>{label}</span>
    </span>
  )
}

export function GeminiMockBadge({
  vm,
  compact = false,
  className,
}: {
  vm: Pick<Vm, 'gemini'>
  compact?: boolean
  className?: string
}) {
  if (!isMockGeminiSlot(vm)) return null
  return (
    <span
      title='实验性 Mock Gemini 环境（仅用于无 CRAGGemini 订阅的宿主机验证）'
      className={cn(
        'inline-flex shrink-0 items-center gap-1 rounded-[4px] border border-amber-500/40 bg-amber-500/15 leading-none font-semibold text-amber-800 dark:text-amber-300',
        compact ? 'px-1 py-[2px] text-[10px]' : 'px-1.5 py-0.5 text-[11px]',
        className
      )}
    >
      <FlaskConical
        className={compact ? 'size-2.5 shrink-0' : 'size-3 shrink-0'}
        aria-hidden='true'
      />
      实验性 / Mock
    </span>
  )
}
