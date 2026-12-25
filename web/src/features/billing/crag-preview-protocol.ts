import {
  copyDefaults,
  type CommerceRules,
  type CragProduct,
  type DraftPlan,
  type CopyKey,
  type Presentation,
} from './crag-catalog'

export type PreviewDraft = {
  plans: DraftPlan[]
  commerce?: CommerceRules | null
  presentation?: Presentation | null
}

export type DraftMessage = {
  type: 'crag-preview:draft'
  draft: PreviewDraft
  product?: CragProduct
  selected?: string | null
  theme: 'light' | 'dark'
  edit: boolean
  seq?: number
  /** 父页能处理的扩展消息。旧编辑器不带这个字段，此时不显示对应控件。 */
  caps?: string[]
}

/** 画布声明的能力，也是判断父页能力时用的键。 */
export const previewCaps = ['layout-1', 'reorder-1', 'product-1'] as const
export type PreviewCap = (typeof previewCaps)[number]

export function parentSupports(message: DraftMessage, cap: PreviewCap) {
  return message.caps?.includes(cap) === true
}

export type PreviewEdit =
  | { target: 'copy'; key: CopyKey; value: string }
  | {
      target: 'plan'
      sku: string
      field: 'name' | 'description'
      value: string
    }
  | {
      target: 'access_pass'
      field: 'name' | 'description'
      value: string
    }
  // 角标文案走 edit 通道：父页的 crag-preview:layout 只认下面 PreviewLayout 的三个键，
  // featured_label 由它的 crag-preview:edit 分支按 target:'layout' 处理。
  | { target: 'layout'; key: 'featured_label'; value: string }

export type PreviewLayout =
  | { key: 'plan_columns'; value: 1 | 2 | 3 }
  | { key: 'orders_position'; value: 'below' | 'side' }
  | { key: 'featured_sku'; value: string | null }

/** before 为 null 表示移到最后一个上架套餐之后。 */
export type PreviewReorder = { sku: string; before: string | null }

export type PreviewFocus =
  { sku: string; field?: 'price' } | { target: 'layout' }

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function integer(value: unknown, min = 0): value is number {
  return (
    typeof value === 'number' && Number.isSafeInteger(value) && value >= min
  )
}

function text(value: unknown, max: number): value is string {
  return typeof value === 'string' && value.length <= max
}

function validPlan(value: unknown): value is DraftPlan {
  if (!record(value)) return false
  return (
    text(value.sku, 128) &&
    value.sku.trim().length > 0 &&
    value.sku !== 'custom' &&
    ['1m', '3m', '1y'].includes(value.term as string) &&
    (value.amount_minor === null || integer(value.amount_minor)) &&
    (value.slot_limit === null ||
      value.slot_limit === 'unlimited' ||
      integer(value.slot_limit)) &&
    (value.remaining === undefined ||
      value.remaining === null ||
      integer(value.remaining)) &&
    (value.stock === undefined || integer(value.stock)) &&
    (value.months === undefined || integer(value.months, 1)) &&
    (value.enabled === undefined || typeof value.enabled === 'boolean') &&
    (value.renewable === undefined || typeof value.renewable === 'boolean') &&
    (value.product === undefined ||
      value.product === 'crag-v2' ||
      value.product === 'craggemini') &&
    (value.stackable === undefined || typeof value.stackable === 'boolean') &&
    (value.name === undefined || text(value.name, 120)) &&
    (value.description === undefined || text(value.description, 500))
  )
}

function validAccessPass(value: unknown): boolean {
  if (!record(value)) return false
  return (
    typeof value.enabled === 'boolean' &&
    integer(value.amount_minor, 1) &&
    integer(value.bonus_slots, 0) &&
    integer(value.bonus_days, 1) &&
    (value.name === undefined || text(value.name, 120)) &&
    (value.description === undefined || text(value.description, 500))
  )
}

function validCommerce(value: unknown): value is CommerceRules {
  if (!record(value)) return false
  return (
    integer(value.unit_amount_minor, 1) &&
    integer(value.max_amount_minor, 1) &&
    integer(value.max_slots, 1) &&
    integer(value.max_months, 1) &&
    (value.min_slots === undefined ||
      (integer(value.min_slots, 1) && value.min_slots <= value.max_slots)) &&
    (value.min_months === undefined ||
      (integer(value.min_months, 1) && value.min_months <= value.max_months)) &&
    (value.custom_enabled === undefined ||
      typeof value.custom_enabled === 'boolean') &&
    (value.custom_renewable === undefined ||
      typeof value.custom_renewable === 'boolean') &&
    (value.access_pass === undefined || validAccessPass(value.access_pass))
  )
}

/**
 * presentation 校验。`layout` 的内容只校验到「是对象」为止，具体取值交
 * normalizeLayout 逐字段兜底 —— 一个排版字段的取值错不该让整条草稿被丢弃。
 *
 * 顶层未知文案键仍整条拒绝，沿用既有协议强度，未在本次放宽。
 */
function validPresentation(value: unknown): value is Presentation {
  return (
    record(value) &&
    Object.entries(value).every(([key, content]) =>
      key === 'layout'
        ? content == null || record(content)
        : Object.prototype.hasOwnProperty.call(copyDefaults, key) &&
          text(content, key.includes('title') ? 120 : 500)
    )
  )
}

export function parseDraftMessage(data: unknown): DraftMessage | null {
  if (
    !record(data) ||
    data.type !== 'crag-preview:draft' ||
    !record(data.draft)
  )
    return null
  const { draft } = data
  if (
    !Array.isArray(draft.plans) ||
    draft.plans.length > 128 ||
    !draft.plans.every(validPlan) ||
    new Set(draft.plans.map((plan) => plan.sku)).size !== draft.plans.length ||
    (draft.commerce != null && !validCommerce(draft.commerce)) ||
    (draft.presentation != null && !validPresentation(draft.presentation)) ||
    (data.theme !== 'light' && data.theme !== 'dark') ||
    (data.product !== undefined &&
      data.product !== 'crag-v2' &&
      data.product !== 'craggemini') ||
    typeof data.edit !== 'boolean' ||
    (data.seq !== undefined && !integer(data.seq)) ||
    (data.selected != null && !text(data.selected, 128)) ||
    (data.caps !== undefined &&
      !(
        Array.isArray(data.caps) &&
        data.caps.length <= 32 &&
        data.caps.every((cap) => text(cap, 64))
      ))
  )
    return null
  return data as DraftMessage
}

export function validOrigin(origin: string) {
  try {
    const url = new URL(origin)
    return (
      (url.protocol === 'https:' || url.protocol === 'http:') &&
      url.origin === origin
    )
  } catch {
    return false
  }
}

export function ancestorOrigin(location: Location, referrer: string) {
  const ancestor = Array.from(location.ancestorOrigins ?? []).find(validOrigin)
  if (ancestor) return ancestor
  if (!referrer) return undefined
  try {
    const origin = new URL(referrer).origin
    return validOrigin(origin) ? origin : undefined
  } catch {
    return undefined
  }
}
