import type { RuntimeType, Vm } from '@/types/panel-vm'
import { parseSlotCode, parseVmNum } from './vm-name'

export type VmKind = 'claude' | 'codex'

function labelOf(vm: Vm | undefined, key: 'platform' | 'family' | 'kind') {
  return String(vm?.[key] || '')
    .trim()
    .toLowerCase()
}

export function vmKindOf(vm: Vm | undefined): VmKind {
  if (!vm) return 'claude'
  const platform = labelOf(vm, 'platform')
  const family = labelOf(vm, 'family')
  const kind = labelOf(vm, 'kind')
  if (
    platform === 'openai' ||
    family === 'codex' ||
    kind === 'codex' ||
    kind === 'gpt'
  ) {
    return 'codex'
  }
  if (platform === 'anthropic' || family === 'claude' || kind === 'claude') {
    return 'claude'
  }
  if (vm.codex_kernel === true) return 'codex'
  if (String(vm.inference_engine || '').trim() === 'codex') return 'codex'
  if (String(vm.runtime?.codex_kernel || '').trim() === '1') return 'codex'
  return 'claude'
}

export function isCodexVm(vm: Vm | undefined): boolean {
  return vmKindOf(vm) === 'codex'
}

export function vmRuntimeTypeOf(
  vm?: Pick<Vm, 'runtime_type' | 'runtime'> | null
): RuntimeType {
  const raw = String(
    (vm?.runtime as { type?: unknown } | undefined)?.type ||
      vm?.runtime_type ||
      ''
  )
    .trim()
    .toLowerCase()
  if (raw === 'host') return 'host'
  if (raw === 'kvm' || raw === 'qemu') return 'kvm'
  return 'docker'
}

export function isHostRuntimeVm(
  vm?: Pick<Vm, 'runtime_type' | 'runtime'> | null
): boolean {
  return vmRuntimeTypeOf(vm) === 'host'
}

export function isHostCodexVm(vm?: Vm | null): boolean {
  return Boolean(vm && isCodexVm(vm) && isHostRuntimeVm(vm))
}

export function isLegacyContainerCodexVm(vm?: Vm | null): boolean {
  return Boolean(vm && isCodexVm(vm) && !isHostRuntimeVm(vm))
}

export function platformLabel(vm: Vm | undefined): 'Claude' | 'GPT' {
  return isCodexVm(vm) ? 'GPT' : 'Claude'
}

export function platformLabelOf(kind: VmKind): 'Claude' | 'GPT' {
  return kind === 'codex' ? 'GPT' : 'Claude'
}

export function indexVms(vms: Vm[] | undefined | null): Map<string, Vm> {
  const map = new Map<string, Vm>()
  for (const vm of vms || []) {
    if (vm?.id) map.set(vm.id, vm)
  }
  return map
}

/** 没有槽位对象时，用模型名 / 协议猜平台。 */
export function kindFromModel(
  model?: string | null,
  protocol?: string | null
): VmKind {
  const proto = String(protocol || '')
    .trim()
    .toLowerCase()
  if (
    proto === 'openai' ||
    proto === 'codex' ||
    proto === 'gpt' ||
    proto.includes('openai')
  ) {
    return 'codex'
  }
  if (isGptCatalogId(String(model || ''), proto)) return 'codex'
  return 'claude'
}

/** Account line on rack cards: credential presence is independent of the email. */
export function slotCredentialLabel(
  vm?: Pick<Vm, 'email' | 'has_token' | 'has_refresh'>,
  compact = false
): string {
  const email = String(vm?.email || '').trim()
  if (email) return compact ? email.split('@')[0] : email
  return vm?.has_token || vm?.has_refresh ? '已导入账号 · 邮箱未知' : '空槽'
}

export function slotAccountLabel(
  vm?: Vm,
  fallback?: {
    email?: string | null
    vmId?: string | null
    /** Shown when there is no VM at all, e.g. a request that never got an execution seat. */
    emptyLabel?: string
  }
): string {
  const email = String(vm?.email || fallback?.email || '').trim()
  if (email) return email
  const id = String(fallback?.vmId || vm?.id || '').trim()
  return id || fallback?.emptyLabel || '未绑定账号'
}

const AUTO_SLOT_NAME_RE =
  /^(?:0*\d+|vm-(?:[ac]-|codex-)?0*\d+|(?:gemini:)?(?:g|gemini)-0*\d+)$/i

/** 是否属于系统自动生成的槽位编号/纯数字名称，而非用户自定义备注名。 */
export function isAutoSlotName(value?: string | null): boolean {
  const text = String(value || '').trim()
  return Boolean(text) && AUTO_SLOT_NAME_RE.test(text)
}

/** 无邮箱且无自定义名时展示的占位文案（不泄露槽位编号）。 */
export function slotUnboundLabel(
  vm?: Pick<Vm, 'has_token' | 'has_refresh' | 'gemini'> | null,
  emptyLabel?: string
): string {
  if (emptyLabel) return emptyLabel
  if (vm?.gemini) {
    return vm.gemini.auth_state === 'authorized' ? '未绑定邮箱' : '空槽'
  }
  return vm?.has_token || vm?.has_refresh ? '未绑定邮箱' : '空槽'
}

/** `vm-01` / `vm-c-01` with only its creation number is unbound. A distinct display name stays visible. */
export function slotNameLabel(vm?: {
  id?: string | null
  name?: string | null
  email?: string | null
  slot_code?: string | null
  slot_seq?: number | null
}): string {
  const id = String(vm?.id || '').trim()
  const rawName = String(vm?.name || '').trim()
  const email = String(vm?.email || '').trim()
  const code = String(vm?.slot_code || '').trim()
  const nameNum = slotNumber(rawName)
  const idNum = slotNumber(id)
  const sameNumber = nameNum != null && idNum != null && nameNum === idNum
  const autoName =
    Boolean(rawName) &&
    (rawName.toLowerCase() === id.toLowerCase() ||
      (Boolean(code) && rawName.toLowerCase() === code.toLowerCase()) ||
      sameNumber ||
      isAutoSlotName(rawName))
  if (rawName && !autoName) return rawName
  const name = rawName || id
  if (email || (name && !isAutoSlotName(id) && !isAutoSlotName(name))) {
    return name || '未绑定账号'
  }
  return '未绑定账号'
}

function slotNumber(value: string): number | null {
  return parseVmNum(value)
}

/** 槽位创建编号（SSOT）：优先后端 `slot_code`，回退 `slot_seq` 或规范 ID/名称。 */
export function slotCodeOf(
  vm?: Pick<
    Vm,
    | 'id'
    | 'name'
    | 'slot_code'
    | 'slot_seq'
    | 'gemini'
    | 'platform'
    | 'family'
    | 'codex_kernel'
    | 'inference_engine'
    | 'runtime'
  > | null
): string {
  if (!vm) return ''
  const direct = String(vm.slot_code || vm.gemini?.slot_code || '').trim()
  if (direct) return direct
  const seq =
    typeof vm.slot_seq === 'number' &&
    Number.isFinite(vm.slot_seq) &&
    vm.slot_seq > 0
      ? Math.trunc(vm.slot_seq)
      : typeof vm.gemini?.slot_seq === 'number' &&
          Number.isFinite(vm.gemini.slot_seq) &&
          vm.gemini.slot_seq > 0
        ? Math.trunc(vm.gemini.slot_seq)
        : null
  if (seq != null) {
    const prefix = vm.gemini ? 'g' : isCodexVm(vm as Vm) ? 'vm-c' : 'vm-a'
    return `${prefix}-${String(seq).padStart(2, '0')}`
  }
  const parsedId = parseSlotCode(vm.id)
  const parsedName = parseSlotCode(vm.name)
  if (parsedId && parsedId.prefix !== 'vm') {
    return parsedId.code
  }
  if (parsedName && parsedName.prefix !== 'vm') {
    return parsedName.code
  }
  if (parsedId) {
    if (vm.gemini) return `g-${String(parsedId.seq).padStart(2, '0')}`
    return String(vm.id || '').trim()
  }
  if (parsedName) return parsedName.code
  return ''
}

/** 槽位顺序号（1-based 整数），供自然排序使用。 */
export function slotSeqOf(
  vm?: Pick<Vm, 'id' | 'name' | 'slot_code' | 'slot_seq' | 'gemini'> | null
): number | null {
  if (!vm) return null
  if (
    typeof vm.slot_seq === 'number' &&
    Number.isFinite(vm.slot_seq) &&
    vm.slot_seq > 0
  ) {
    return Math.trunc(vm.slot_seq)
  }
  if (
    typeof vm.gemini?.slot_seq === 'number' &&
    Number.isFinite(vm.gemini.slot_seq) &&
    vm.gemini.slot_seq > 0
  ) {
    return Math.trunc(vm.gemini.slot_seq)
  }
  const fromCode = parseSlotCode(vm.slot_code || vm.gemini?.slot_code)
  if (fromCode) return fromCode.seq
  return parseVmNum(vm.id) ?? parseVmNum(vm.name)
}

/** 平台分组自然顺序：Claude (`vm-a`) → Codex (`vm-c`) → Gemini (`g`)。 */
export function slotProviderOrder(vm?: Vm | null): number {
  if (!vm) return 99
  if (vm.gemini) return 2
  return isCodexVm(vm) ? 1 : 0
}

/** 按平台 + 创建编号自然排序（`vm-a-01`, `vm-a-02`, `vm-c-01`, `g-01`, `g-02`）。 */
export function compareSlotOrder(a: Vm, b: Vm): number {
  const pa = slotProviderOrder(a)
  const pb = slotProviderOrder(b)
  if (pa !== pb) return pa - pb
  const sa = slotSeqOf(a)
  const sb = slotSeqOf(b)
  if (sa != null && sb != null && sa !== sb) return sa - sb
  if (sa != null && sb == null) return -1
  if (sa == null && sb != null) return 1
  const ca = slotCodeOf(a)
  const cb = slotCodeOf(b)
  if (ca !== cb) return ca.localeCompare(cb, undefined, { numeric: true })
  return String(a.id || '').localeCompare(String(b.id || ''), undefined, {
    numeric: true,
  })
}

/**
 * 槽位邮箱脱敏展示（兼容导出，列表面请优先使用完整邮箱 + CSS truncate）。
 */
export function formatSlotEmail(
  email: string,
  prefixLen = 5,
  domainLen = 5
): string {
  const value = String(email || '').trim()
  if (!value) return ''
  const at = value.lastIndexOf('@')
  if (at <= 0 || at === value.length - 1) return clipLabel(value)
  const localChars = Array.from(value.slice(0, at))
  const domainChars = Array.from(value.slice(at + 1))
  const localShown =
    localChars.length > prefixLen
      ? `${localChars.slice(0, prefixLen).join('')}...`
      : localChars.join('')
  const domainShown = domainChars.slice(0, domainLen).join('')
  return `${localShown}@${domainShown}`
}

/** 读取任意槽位（Claude / Codex / Gemini）探测到的原始邮箱（全来源 SSOT）。 */
export function slotRawEmail(
  vm?: Pick<
    Vm,
    'email' | 'gemini' | 'computer_profile' | 'credential_lifecycle'
  > | null,
  fallbackEmail?: string | null
): string {
  return String(
    vm?.email ||
      vm?.computer_profile?.account?.email ||
      vm?.computer_profile?.account?.principal_email ||
      vm?.gemini?.email ||
      vm?.gemini?.account?.email ||
      vm?.gemini?.account?.principal_email ||
      vm?.gemini?.computer_profile?.account?.principal_email ||
      vm?.credential_lifecycle?.email ||
      fallbackEmail ||
      ''
  ).trim()
}

/** 仅在自定义名称与邮箱/编号/ID有实质区别时返回，避免重复展示。 */
export function slotCustomName(
  vm?: Pick<
    Vm,
    | 'id'
    | 'name'
    | 'email'
    | 'slot_code'
    | 'slot_seq'
    | 'gemini'
    | 'credential_lifecycle'
    | 'platform'
    | 'family'
    | 'codex_kernel'
    | 'inference_engine'
    | 'runtime'
  > | null,
  fallbackEmail?: string | null
): string {
  const name = String(vm?.name || '').trim()
  if (!name) return ''
  const email = slotRawEmail(vm, fallbackEmail)
  if (email && name.toLowerCase() === email.toLowerCase()) return ''
  const id = String(vm?.id || '').trim()
  const code = slotCodeOf(vm)
  if (
    (id && name.toLowerCase() === id.toLowerCase()) ||
    (code && name.toLowerCase() === code.toLowerCase()) ||
    isAutoSlotName(name)
  ) {
    return ''
  }
  return name
}

/**
 * 槽位展示标题（邮箱优先 SSOT）：
 * 邮箱 → 有区分度的自定义名称 → 槽位编号 → ID → 未绑定账号。
 */
export function slotDisplayTitle(
  vm?: Pick<
    Vm,
    | 'id'
    | 'name'
    | 'email'
    | 'slot_code'
    | 'slot_seq'
    | 'gemini'
    | 'credential_lifecycle'
    | 'platform'
    | 'family'
    | 'codex_kernel'
    | 'inference_engine'
    | 'runtime'
  > | null,
  fallbackEmail?: string | null
): string {
  const raw = slotRawEmail(vm, fallbackEmail)
  if (raw) return raw
  const custom = slotCustomName(vm, fallbackEmail)
  if (custom) return custom
  const code = slotCodeOf(vm)
  if (code) return code
  const name = String(vm?.name || '').trim()
  if (name) return name
  return String(vm?.id || '').trim() || '未绑定账号'
}

/** 卡片 / 表格用：本地段优先，域名过长只留尾标。完整地址走 title。 */
export function compactEmail(email: string, max = 22): string {
  const value = String(email || '').trim()
  if (!value || value.length <= max) return value
  const at = value.lastIndexOf('@')
  if (at <= 0) return `${value.slice(0, Math.max(1, max - 1))}…`
  const local = value.slice(0, at)
  const domain = value.slice(at + 1)
  const keepDomain = domain.length <= 12 ? domain : domainTail(domain, 12)
  if (local.length + 1 + keepDomain.length <= max) {
    return `${local}@${keepDomain}`
  }
  const localKeep = Math.max(3, max - keepDomain.length - 2)
  return `${local.slice(0, localKeep)}…@${keepDomain}`
}

/** 左侧名称：固定字符数，超出用省略号。完整原文放 title。 */
export const SLOT_LABEL_MAX = 10

export function clipLabel(value: string, max = SLOT_LABEL_MAX): string {
  const text = String(value || '')
  const chars = Array.from(text)
  if (chars.length <= max) return text
  return `${chars.slice(0, max).join('')}…`
}

function domainTail(domain: string, max: number): string {
  const labels = domain.split('.')
  if (labels.length >= 2) {
    const tail = labels.slice(-2).join('.')
    if (tail.length <= max) return tail
  }
  return `${domain.slice(0, Math.max(1, max - 1))}…`
}

export function isGptCatalogId(id: string, family?: string) {
  const fam = String(family || '')
    .trim()
    .toLowerCase()
  if (fam === 'codex') return true
  return /^gpt/i.test(String(id || '')) && !/^gpt-image/i.test(String(id || ''))
}

export function catalogForVm<T extends { id: string; family?: string }>(
  items: T[],
  vm: Vm | undefined
): T[] {
  const gpt = isCodexVm(vm)
  return items.filter((item) =>
    isGptCatalogId(item.id, item.family) ? gpt : !gpt
  )
}
