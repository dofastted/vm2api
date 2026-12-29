import type { ApiKeyItem, ImagePolicy, KeyScope } from '@/types/panel-keys'
import { keyScopeOf, scopeIsEmpty } from './key-scope'
import type { VmPin } from './key-vm-selection'

export const KEY_ALLOWED_MODELS_MAX = 200

export type KeyDraft = {
  name: string
  /** null = 旧配置，不动范围。 */
  scope: KeyScope | null
  /** 仅创建普通密钥时使用。undefined 沿用平台/池规则，空数组表示尚未选槽。 */
  vmPins?: VmPin[]
  image?: ImagePolicy
  imageVersion?: string
  /** null = 跟随系统默认，仅创建时可选。 */
  max_concurrency: number | null
  quota_requests: number
  quota_usd: number
  rpm: number
  rate_limit_5h: number
  rate_limit_1d: number
  rate_limit_7d: number
  /** 从现在起的天数，0 = 永不过期，null = 保持不变（仅编辑）。 */
  expires_in_days: number | null
  /** 计费分组。undefined = 没有改动。 */
  group_id?: number
  /** untrusted = 中转密钥，不参与设备封禁（仅管理员可配）。 */
  device_id_trust: 'trusted' | 'untrusted'
  /** 逗号、空格或换行分隔；留空不限。 */
  allowed_models: string
}

const AMOUNTS = [
  ['quota_usd', '总金额上限'],
  ['rate_limit_5h', '每 5 小时金额上限'],
  ['rate_limit_1d', '每 1 天金额上限'],
  ['rate_limit_7d', '每 7 天金额上限'],
  ['quota_requests', '总请求次数'],
  ['rpm', '每分钟请求'],
] as const

/** 拆成模型名列表：去空白，按不分大小写去重，保留第一次的写法。 */
export function parseModelList(text: string): string[] {
  const seen = new Set<string>()
  const out: string[] = []
  for (const name of text.split(/[\s,，]+/)) {
    if (!name || seen.has(name.toLowerCase())) continue
    seen.add(name.toLowerCase())
    out.push(name)
  }
  return out
}

export function keyDraftOf(
  initial?: ApiKeyItem | null,
  isAdmin = true
): KeyDraft {
  return {
    name: initial?.name ?? '',
    scope: initial
      ? keyScopeOf(initial, isAdmin)
      : {
          access_mode: 'all',
          platforms: [],
          allowed_pool_ids: [],
          default_pool_id: null,
          owner_id: null,
        },
    imageVersion: initial?.image_config_version,
    max_concurrency: initial ? Number(initial.max_concurrency ?? 0) : null,
    quota_requests: Number(initial?.quota_requests ?? 0),
    quota_usd: Number(initial?.quota_usd ?? 0),
    rpm: Number(initial?.rpm ?? 0),
    rate_limit_5h: Number(initial?.rate_limit_5h ?? 0),
    rate_limit_1d: Number(initial?.rate_limit_1d ?? 0),
    rate_limit_7d: Number(initial?.rate_limit_7d ?? 0),
    expires_in_days: initial ? null : 30,
    device_id_trust: initial?.device_id_trust ?? 'trusted',
    allowed_models: (initial?.allowed_models ?? []).join(', '),
  }
}

/** 范围的比较键，不计选择的先后。 */
export function scopeKey(scope: KeyScope | null): string {
  return JSON.stringify(
    scope && [
      scope.access_mode,
      [...scope.platforms].sort(),
      [...scope.allowed_pool_ids].sort(),
      scope.default_pool_id,
      scope.owner_id,
    ]
  )
}

/**
 * 创建提交完整配置；编辑（传 initial）只提交改过的字段。
 * 旧密钥一旦提交任何范围字段就会转成新规则，所以没动过范围时绝不能带上它们。
 */
export function keyPayload(
  draft: KeyDraft,
  options: { isAdmin: boolean; initial?: ApiKeyItem | null }
): Record<string, unknown> {
  const { isAdmin, initial } = options
  const before = initial ? keyDraftOf(initial, isAdmin) : null
  const body: Record<string, unknown> = {}

  const name = draft.name.trim()
  if (!name) throw new Error('请填写名称')
  if (name !== before?.name) body.name = name

  for (const [field, label] of AMOUNTS) {
    const value = draft[field]
    if (!Number.isFinite(value) || value < 0)
      throw new Error(`${label}要填 0 或更大的数字`)
    if ((field === 'quota_requests' || field === 'rpm') && value % 1)
      throw new Error(`${label}必须是整数`)
    if (value !== (before?.[field] ?? 0)) body[field] = value
  }
  if (
    draft.max_concurrency !== null &&
    draft.max_concurrency !== before?.max_concurrency
  )
    body.max_concurrency = draft.max_concurrency

  if (draft.expires_in_days !== null) {
    if (!initial) {
      if (draft.expires_in_days > 0)
        body.expires_in_days = draft.expires_in_days
    } else {
      body.expires_at = draft.expires_in_days
        ? new Date(
            Date.now() + draft.expires_in_days * 86_400_000
          ).toISOString()
        : null
    }
  }

  if (draft.image) {
    if (!isAdmin) throw new Error('仅管理员可签发生图专属密钥')
    const image = draft.image
    const all = image.pool_binding_mode === 'all_resources'
    if (
      (all
        ? image.default_pool_id !== null || image.allowed_pool_ids.length > 0
        : !image.default_pool_id ||
          !image.allowed_pool_ids.includes(image.default_pool_id)) ||
      !image.allowed_models.length
    )
      throw new Error('请检查生图模型与默认池')
    if (initial && !draft.imageVersion)
      throw new Error('缺少配置版本，请刷新后重试')
    return { ...body, ...image, category: 'oauth', group_type: 'all' }
  }

  if (!initial && !draft.scope) throw new Error('请选择密钥能用什么')
  // 新版范围字段会让后端清空 allowed_vms，两种请求必须互斥。
  if (draft.vmPins !== undefined) {
    if (initial) throw new Error('仅新建密钥时可以选择可用 VM')
    const pins = draft.vmPins
    if (!pins.length || pins.some((pin) => !pin.id.trim()))
      throw new Error('至少选择一台 VM')
    if (pins.some((pin) => pin.group !== pins[0].group))
      throw new Error('请选择同一平台的 VM')
    body.category = 'oauth'
    body.group_type = pins[0].group
    body.allowed_vms = [...new Set(pins.map((pin) => pin.id))]
    if (isAdmin) body.owner_id = draft.scope?.owner_id ?? null
  } else if (
    draft.scope &&
    (!before || scopeKey(draft.scope) !== scopeKey(before.scope))
  ) {
    const scope = draft.scope
    if (scopeIsEmpty(scope))
      throw new Error(`请至少选一个平台${isAdmin ? '或分组池' : ''}`)
    body.access_mode = scope.access_mode
    body.platforms = scope.access_mode === 'all' ? [] : scope.platforms
    if (isAdmin) {
      body.allowed_pool_ids = scope.allowed_pool_ids
      body.default_pool_id = scope.default_pool_id
      body.owner_id = scope.owner_id
    }
  }

  const models = parseModelList(draft.allowed_models)
  if (models.length > KEY_ALLOWED_MODELS_MAX)
    throw new Error(`允许的模型最多 ${KEY_ALLOWED_MODELS_MAX} 个`)
  if (
    models.join('\n') !==
    parseModelList(before?.allowed_models ?? '').join('\n')
  )
    body.allowed_models = models

  if (isAdmin) {
    if (draft.group_id !== undefined && draft.group_id !== initial?.group_id)
      body.group_id = draft.group_id
    if (draft.device_id_trust !== (before?.device_id_trust ?? 'trusted'))
      body.device_id_trust = draft.device_id_trust
  }
  return body
}
