export type PresentationLayout = {
  plan_columns?: 1 | 2 | 3
  card_density?: 'regular' | 'compact'
  orders_position?: 'below' | 'side'
  show_monthly_price?: boolean
  featured_sku?: string
  featured_label?: string
}

export type ResolvedLayout = {
  planColumns: 1 | 2 | 3
  cardDensity: 'regular' | 'compact'
  ordersPosition: 'below' | 'side'
  showMonthlyPrice: boolean
  featuredSku: string | null
  featuredLabel: string | null
}

export const FEATURED_LABEL_MAX = 12
export const featuredFallback = '推荐'

export function normalizeLayout(value: unknown): ResolvedLayout {
  const raw: Record<string, unknown> =
    typeof value === 'object' && value !== null && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : {}
  return {
    planColumns:
      raw.plan_columns === 1 || raw.plan_columns === 2 || raw.plan_columns === 3
        ? raw.plan_columns
        : 2,
    cardDensity:
      raw.card_density === 'compact' || raw.card_density === 'regular'
        ? raw.card_density
        : 'regular',
    ordersPosition:
      raw.orders_position === 'side' || raw.orders_position === 'below'
        ? raw.orders_position
        : 'below',
    showMonthlyPrice:
      typeof raw.show_monthly_price === 'boolean'
        ? raw.show_monthly_price
        : true,
    featuredSku: nonEmpty(raw.featured_sku) ? raw.featured_sku : null,
    featuredLabel:
      nonEmpty(raw.featured_label) &&
      [...raw.featured_label].length <= FEATURED_LABEL_MAX
        ? raw.featured_label
        : null,
  }
}

function nonEmpty(value: unknown): value is string {
  return typeof value === 'string' && value.trim().length > 0
}

// Tailwind JIT requires static literal class names; do not interpolate sm:grid-cols-${n}.
export const planColumnClass: Record<1 | 2 | 3, string> = {
  1: '',
  2: 'sm:grid-cols-2',
  3: 'sm:grid-cols-2 xl:grid-cols-3',
}

export const densityClass = {
  regular: { grid: 'gap-2', card: 'min-h-[4.5rem] px-4 py-2.5' },
  compact: { grid: 'gap-1.5', card: 'min-h-14 px-3.5 py-1.5' },
} as const

export function join(...parts: Array<string | undefined>) {
  return parts.filter(Boolean).join(' ')
}
