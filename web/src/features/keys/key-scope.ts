import type {
  ApiKeyItem,
  KeyConversionReason,
  KeyPlatform,
  KeyScope,
  KeyScopeChange,
  KeyScopePreview,
  KeyScopeSummary,
} from '@/types/panel-keys'

export const KEY_PLATFORMS: KeyPlatform[] = ['anthropic', 'openai', 'google']

export const KEY_PLATFORM_LABELS: Record<KeyPlatform, string> = {
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  google: 'Google',
}

/** 旧配置现在能用什么，以及为什么不能直接按新规则显示。 */
const LEGACY_TEXT: Record<KeyConversionReason, [now: string, why: string]> = {
  channel_only: ['只用 API 渠道', '新规则按平台只给账号，渠道要通过分组池选。'],
  pinned_resources: [
    '只用指定的资源',
    '现在只能用当时指定的资源，以后新增的不会自动加入。',
  ],
  no_resources: ['没有可用资源', '现在的请求都会被拒绝，需要重新选择范围。'],
  multiple_pools: [
    '多个分组池，平时只用默认池',
    '新规则会自动使用所有已选的分组池。',
  ],
  pool_missing: [
    '绑定的分组池已失效',
    '绑定的分组池不存在或不完整，需要重新选择。',
  ],
  pool_with_platform: [
    '分组池加平台限制',
    '旧配置同时限定了平台，新规则里两者是相加关系。',
  ],
  google_included: [
    '全部账号，含 Google',
    '新规则下普通用户的密钥不能使用 Google。',
  ],
  downgrade_channels: [
    '还能用降级池里的 API 渠道',
    '新规则只使用降级池里的账号。',
  ],
  scope_differs: ['范围和新规则不一致', '实际能用的资源和新规则不完全相同。'],
}

export type KeyScopeView =
  | { kind: 'image' }
  | { kind: 'unknown' }
  | {
      kind: 'scope'
      all: boolean
      platforms: KeyPlatform[]
      vms: string[]
      pools: { id: string; name: string }[]
      /** 新规则下渠道只可能来自分组池。 */
      hasChannels: boolean
    }
  | { kind: 'legacy'; text: string; why: string }

/**
 * 普通用户的「全部可用」由后端存成 Anthropic 加 OpenAI 两个平台，给本人看时还原。
 * 管理员的「全部可用」还包含 Google，两者不同，所以不还原。
 */
function isUserAll(s: KeyScopeSummary, isAdmin: boolean): boolean {
  return (
    !isAdmin &&
    s.kind === 'new' &&
    !s.pool_ids.length &&
    [...(s.platforms ?? [])].sort().join() === 'anthropic,openai'
  )
}

/** 一把密钥该怎么显示。与新规则完全一致的旧密钥按新样式显示。 */
export function keyScopeView(k: ApiKeyItem, isAdmin = true): KeyScopeView {
  if (k.key_mode === 'image_only') return { kind: 'image' }
  const s = k.scope_summary
  if (!s) return { kind: 'unknown' }
  if (s.kind === 'legacy' && !s.conversion?.equivalent) {
    const reason = s.conversion?.reason
    if (
      (!reason || reason === 'pinned_resources') &&
      k.category === 'oauth' &&
      (k.group_type === 'anthropic' || k.group_type === 'openai') &&
      k.allowed_vms?.length === 1 &&
      !s.pool_ids.length &&
      !k.vm_pool_id
    ) {
      return {
        kind: 'legacy',
        text: `${KEY_PLATFORM_LABELS[k.group_type]} · 1 台 · ${k.allowed_vms[0]}`,
        why: '改用平台或分组池后会解除单台 VM 限制。',
      }
    }
    const [text, why] = reason
      ? LEGACY_TEXT[reason]
      : ['沿用旧规则', '暂时算不出和新规则的差别。']
    return { kind: 'legacy', text, why }
  }
  const from = s.kind === 'legacy' ? s.conversion! : s
  const ids = s.kind === 'legacy' ? s.conversion!.allowed_pool_ids : s.pool_ids
  const userAll = isUserAll(s, isAdmin)
  const names = new Map((s.pools ?? []).map((p) => [p.id, p.name]))
  return {
    kind: 'scope',
    all: userAll || from.access_mode === 'all',
    platforms: userAll ? [] : (from.platforms ?? []),
    vms: from.allowed_vms ?? k.allowed_vms ?? [],
    pools: ids.map((id) => ({
      id,
      name: names.get(id) || (id === k.vm_pool_id && k.vm_pool_name) || id,
    })),
    hasChannels: (s.channel_count ?? 0) > 0,
  }
}

/** 编辑窗口的初始范围。null = 旧配置，点「改用新规则」之前不动范围。 */
export function keyScopeOf(k: ApiKeyItem, isAdmin = true): KeyScope | null {
  const s = k.scope_summary
  if (!s || s.kind === 'image_only') return null
  if (s.kind === 'legacy')
    return s.conversion?.equivalent ? convertedScope(k) : null
  const userAll = isUserAll(s, isAdmin)
  return {
    access_mode: userAll ? 'all' : (s.access_mode ?? 'scoped'),
    platforms: userAll ? [] : (s.platforms ?? []),
    allowed_vms: s.allowed_vms ?? k.allowed_vms ?? [],
    allowed_pool_ids: s.pool_ids,
    default_pool_id: k.default_pool_id ?? null,
    owner_id: k.owner_id ?? null,
  }
}

/** 「改用新规则」的起点，由后端给出；没有建议时返回空选择，让用户自己选。 */
export function convertedScope(k: ApiKeyItem): KeyScope {
  const c = k.scope_summary?.conversion
  return {
    access_mode: c?.access_mode ?? 'scoped',
    platforms: c?.platforms ?? [],
    allowed_vms: c?.allowed_vms ?? k.allowed_vms ?? [],
    allowed_pool_ids: c?.allowed_pool_ids ?? [],
    default_pool_id:
      c?.default_pool_id && c.allowed_pool_ids.includes(c.default_pool_id)
        ? c.default_pool_id
        : null,
    owner_id: k.owner_id ?? null,
  }
}

export function scopeIsEmpty(scope: KeyScope): boolean {
  return (
    scope.access_mode === 'scoped' &&
    !scope.platforms.length &&
    !(scope.allowed_vms ?? []).length &&
    !scope.allowed_pool_ids.length
  )
}

/** 账号和渠道分开写；数量未知时不写成 0。 */
export function resourceCountText(
  accounts: number | null | undefined,
  channels: number | null | undefined
): string {
  if (accounts == null || channels == null) return '数量暂时不可用'
  return channels
    ? `${accounts} 个账号、${channels} 个 API 渠道`
    : `${accounts} 个账号，没有 API 渠道`
}

/** 「多 2 个账号，少 1 个 API 渠道」；没有增减时返回空串。 */
export function scopeChangeText(change: KeyScopeChange): string {
  const part = (verb: string, accounts: number, channels: number) => {
    const items = [
      accounts ? `${accounts} 个账号` : '',
      channels ? `${channels} 个 API 渠道` : '',
    ].filter(Boolean)
    return items.length ? `${verb} ${items.join('、')}` : ''
  }
  return [
    part('多', change.accounts_added, change.channels_added),
    part('少', change.accounts_removed, change.channels_removed),
  ]
    .filter(Boolean)
    .join('，')
}

/** 编辑窗口底部的一句话。 */
export function scopeSentence(
  scope: KeyScope,
  options: {
    isAdmin: boolean
    poolName: (id: string) => string
    ownerName?: string
    preview?: KeyScopePreview
  }
): { tone: 'ok' | 'warn'; text: string } {
  if (scopeIsEmpty(scope)) {
    return {
      tone: 'warn',
      text: `还没选资源。至少选一个平台${options.isAdmin ? '或分组池' : ''}才能保存。`,
    }
  }
  const whose = options.isAdmin
    ? options.ownerName
      ? `${options.ownerName} 名下`
      : ''
    : '你名下'
  const parts: string[] = []
  if (scope.access_mode === 'all') {
    parts.push(
      options.isAdmin
        ? `${whose}全部账号`
        : `${whose}全部 Anthropic 和 OpenAI 账号`
    )
  } else if (scope.platforms.length) {
    const names = scope.platforms.map((p) => KEY_PLATFORM_LABELS[p])
    parts.push(`${whose}全部 ${names.join('、')} 账号`)
  }
  if (scope.allowed_pool_ids.length) {
    const names = scope.allowed_pool_ids.map(
      (id) => `「${options.poolName(id)}」`
    )
    parts.push(`分组池${names.join('')}里的资源`)
  }
  if (scope.allowed_vms?.length) {
    parts.push(`指定 ${scope.allowed_vms.length} 个 VM 槽位`)
  }
  const auto =
    !scope.allowed_vms?.length &&
    (scope.access_mode === 'all' || scope.platforms.length)
      ? '以后新增的账号也自动可用。'
      : ''
  const head = `能用${parts.join('，再加上')}。${auto}`
  const preview = options.preview
  if (!preview) return { tone: 'ok', text: head }
  if (preview.account_count === 0 && preview.channel_count === 0) {
    return {
      tone: 'warn',
      text: `${head}但现在一个可用资源都没有，请求会失败。`,
    }
  }
  const count = resourceCountText(preview.account_count, preview.channel_count)
  return {
    tone: 'ok',
    text:
      preview.account_count == null
        ? `${head}${count}。`
        : `${head}现在共 ${count}。`,
  }
}
