import type { NodePreflight, PreflightCheck } from '@/types/panel-cluster'
import type {
  ComputerOsOption,
  VmDefaultDataplane,
  VmDefaultPlatform,
  VmRoutingConfig,
} from '@/types/panel-routing'
import type { KvmProbe, RuntimeType, Vm } from '@/types/panel-vm'
import {
  KERNELS,
  VM_LOCALES,
  VM_REGION_AUTO,
  VM_REGIONS,
  isCragDebian13Kernel,
} from '@/features/vm/create-options'

export const VM_KERNEL_OPTIONS = KERNELS.map((k) => k.id)
export const VM_REGION_OPTIONS = VM_REGIONS.map(([id]) => id)
export const VM_LOCALE_OPTIONS = VM_LOCALES.map(([id]) => id)

export const VM_MEMORY_OPTIONS = [
  '256m',
  '512m',
  '1g',
  '1536m',
  '2g',
  '3g',
  '4g',
  '8g',
  '16g',
] as const

export type VmMemoryOption = (typeof VM_MEMORY_OPTIONS)[number]

export const VM_MEMORY_LABELS: Record<VmMemoryOption, string> = {
  '256m': '256 MB',
  '512m': '512 MB',
  '1g': '1 GB',
  '1536m': '1.5 GB',
  '2g': '2 GB',
  '3g': '3 GB',
  '4g': '4 GB',
  '8g': '8 GB',
  '16g': '16 GB',
}

export const VM_CPU_MODELS = [
  'host',
  'qemu64',
  'Skylake-Client-v4',
  'Cascadelake-Server-v5',
  'EPYC-v4',
  'Haswell-noTSX-IBRS',
] as const

export type VmCpuModel = (typeof VM_CPU_MODELS)[number]

export const VM_CPU_MODEL_LABELS: Record<VmCpuModel, string> = {
  host: 'host（宿主）',
  qemu64: 'qemu64（通用）',
  'Skylake-Client-v4': 'Skylake-Client-v4',
  'Cascadelake-Server-v5': 'Cascadelake-Server-v5',
  'EPYC-v4': 'EPYC-v4',
  'Haswell-noTSX-IBRS': 'Haswell-noTSX-IBRS',
}

export const VM_VCPU_MIN = 1
export const VM_VCPU_MAX = 16
export const VM_DISK_GB_MIN = 1
export const VM_DISK_GB_MAX = 200
export const VM_VCPU_OPTIONS = Array.from(
  { length: VM_VCPU_MAX - VM_VCPU_MIN + 1 },
  (_, i) => VM_VCPU_MIN + i
)

export const MAC_OUI_RE = /^[0-9a-fA-F]{2}(:[0-9a-fA-F]{2}){2}$/

export const TCG_WARNING = '当前为 TCG 软件模拟，速度很慢，仅供测试。'

export const DEFAULT_COMPUTER_OS: ComputerOsOption = 'macos'

export const VM_CONFIG_DEFAULTS: VmRoutingConfig = {
  default_platform: 'anthropic',
  default_dataplane: 'wrap',
  default_runtime: 'docker',
  default_computer_os: DEFAULT_COMPUTER_OS,
  default_kernel: KERNELS[0].id,
  default_region: VM_REGION_AUTO,
  default_locale: VM_LOCALES[0][0],
  memory: '512m',
  vcpus: 2,
  disk_gb: 1,
  cpu_model: 'host',
  smbios: {
    manufacturer: 'Dell Inc.',
    product: 'OptiPlex 7090',
    version: '1.0',
    family: 'OptiPlex',
  },
  mac_oui: '52:54:00',
  allow_tcg: false,
}

export function isRuntimeType(value: unknown): value is RuntimeType {
  return value === 'host' || value === 'docker' || value === 'kvm'
}

/** `macos` / `linux` / `windows` / `auto`，别名 `darwin`、`win32`；非法为 null。对齐后端 `normalize_computer_os`。 */
export function normalizeComputerOs(value: unknown): ComputerOsOption | null {
  if (typeof value !== 'string') return null
  switch (value.trim().toLowerCase()) {
    case 'macos':
    case 'darwin':
      return 'macos'
    case 'linux':
      return 'linux'
    case 'windows':
    case 'win32':
      return 'windows'
    case 'auto':
      return 'auto'
    default:
      return null
  }
}

export function isDefaultPlatform(value: unknown): value is VmDefaultPlatform {
  return value === 'anthropic' || value === 'openai'
}

export function isDefaultDataplane(
  value: unknown
): value is VmDefaultDataplane {
  return value === 'wrap' || value === 'crag'
}

function normalizeKernelId(value: unknown): string {
  if (typeof value !== 'string') return ''
  const raw = value.trim()
  return raw === 'debian-13' ? 'crag-debian13' : raw
}

export function isDefaultKernel(value: unknown): value is string {
  return VM_KERNEL_OPTIONS.includes(normalizeKernelId(value))
}

export function isDefaultRegion(value: unknown): value is string {
  return typeof value === 'string' && VM_REGION_OPTIONS.includes(value.trim())
}

export function isDefaultLocale(value: unknown): value is string {
  return typeof value === 'string' && VM_LOCALE_OPTIONS.includes(value.trim())
}

export function isMemoryOption(value: unknown): value is VmMemoryOption {
  return (
    typeof value === 'string' &&
    (VM_MEMORY_OPTIONS as readonly string[]).includes(value)
  )
}

export function isCpuModel(value: unknown): value is VmCpuModel {
  return (
    typeof value === 'string' &&
    (VM_CPU_MODELS as readonly string[]).includes(value)
  )
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  return value as Record<string, unknown>
}

function intInRange(
  value: unknown,
  min: number,
  max: number,
  fallback: number
): number {
  const n = typeof value === 'number' ? value : Number(value)
  if (!Number.isInteger(n) || n < min || n > max) return fallback
  return n
}

function textOf(value: unknown, fallback: string): string {
  return typeof value === 'string' ? value : fallback
}

/** 缺省填默认，非法值回默认。对齐后端 `normalizeVmConfig`。 */
export function normalizeVmConfig(raw: unknown): VmRoutingConfig {
  const src = asRecord(raw) || {}
  const smbios = asRecord(src.smbios) || {}
  const default_platform: VmDefaultPlatform = isDefaultPlatform(
    src.default_platform
  )
    ? src.default_platform
    : VM_CONFIG_DEFAULTS.default_platform
  const parsedKernel = isDefaultKernel(src.default_kernel)
    ? normalizeKernelId(src.default_kernel)
    : VM_CONFIG_DEFAULTS.default_kernel
  const default_kernel =
    default_platform === 'openai' && isCragDebian13Kernel(parsedKernel)
      ? VM_CONFIG_DEFAULTS.default_kernel
      : parsedKernel
  const rawDataplane: VmDefaultDataplane = isDefaultDataplane(
    src.default_dataplane
  )
    ? src.default_dataplane
    : VM_CONFIG_DEFAULTS.default_dataplane
  const default_dataplane: VmDefaultDataplane =
    default_platform === 'openai'
      ? 'wrap'
      : isCragDebian13Kernel(default_kernel)
        ? 'crag'
        : rawDataplane
  const default_region = isDefaultRegion(src.default_region)
    ? String(src.default_region).trim()
    : VM_CONFIG_DEFAULTS.default_region
  const default_locale = isDefaultLocale(src.default_locale)
    ? String(src.default_locale).trim()
    : VM_CONFIG_DEFAULTS.default_locale
  return {
    default_platform,
    default_dataplane,
    default_runtime: isRuntimeType(src.default_runtime)
      ? src.default_runtime
      : VM_CONFIG_DEFAULTS.default_runtime,
    default_computer_os:
      normalizeComputerOs(src.default_computer_os) ?? DEFAULT_COMPUTER_OS,
    default_kernel,
    default_region,
    default_locale,
    memory: isMemoryOption(src.memory) ? src.memory : VM_CONFIG_DEFAULTS.memory,
    vcpus: intInRange(
      src.vcpus,
      VM_VCPU_MIN,
      VM_VCPU_MAX,
      VM_CONFIG_DEFAULTS.vcpus
    ),
    disk_gb: intInRange(
      src.disk_gb,
      VM_DISK_GB_MIN,
      VM_DISK_GB_MAX,
      VM_CONFIG_DEFAULTS.disk_gb
    ),
    cpu_model: isCpuModel(src.cpu_model)
      ? src.cpu_model
      : VM_CONFIG_DEFAULTS.cpu_model,
    smbios: {
      manufacturer: textOf(
        smbios.manufacturer,
        VM_CONFIG_DEFAULTS.smbios.manufacturer
      ),
      product: textOf(smbios.product, VM_CONFIG_DEFAULTS.smbios.product),
      version: textOf(smbios.version, VM_CONFIG_DEFAULTS.smbios.version),
      family: textOf(smbios.family, VM_CONFIG_DEFAULTS.smbios.family),
    },
    mac_oui: textOf(src.mac_oui, VM_CONFIG_DEFAULTS.mac_oui),
    allow_tcg: src.allow_tcg === true,
  }
}

export type VmConfigField =
  | 'default_platform'
  | 'default_dataplane'
  | 'default_runtime'
  | 'default_computer_os'
  | 'default_kernel'
  | 'default_region'
  | 'default_locale'
  | 'memory'
  | 'vcpus'
  | 'disk_gb'
  | 'cpu_model'
  | 'mac_oui'

export type VmConfigFieldErrors = Partial<Record<VmConfigField, string>>

/** 轻量校验，对齐后端 `validateVmConfigPatch`：非法即应被拒绝。 */
export function vmConfigFieldErrors(raw: unknown): VmConfigFieldErrors {
  const src = asRecord(raw) || {}
  const errors: VmConfigFieldErrors = {}
  if (
    src.default_platform != null &&
    !isDefaultPlatform(src.default_platform)
  ) {
    errors.default_platform = '默认平台须为 Claude 或 GPT'
  }
  if (
    src.default_dataplane != null &&
    !isDefaultDataplane(src.default_dataplane)
  ) {
    errors.default_dataplane = '默认推理内核须为 cli-node 或 CRAG'
  }
  if (src.default_kernel != null && !isDefaultKernel(src.default_kernel)) {
    errors.default_kernel = '默认系统不在允许列表'
  }
  if (src.default_region != null && !isDefaultRegion(src.default_region)) {
    errors.default_region = '默认区域不在允许列表'
  }
  if (src.default_locale != null && !isDefaultLocale(src.default_locale)) {
    errors.default_locale = '默认语言不在允许列表'
  }
  if (src.default_platform === 'openai' && src.default_dataplane === 'crag') {
    errors.default_dataplane = 'GPT 平台不支持 CRAG 推理内核'
  }
  if (
    src.default_platform === 'openai' &&
    isCragDebian13Kernel(String(src.default_kernel || ''))
  ) {
    errors.default_kernel = 'CRAG Debian 13 仅支持 Claude / CRAG 槽位'
  }
  if (src.default_runtime != null && !isRuntimeType(src.default_runtime)) {
    errors.default_runtime = '默认形态须为容器或虚拟机'
  }
  if (
    src.default_computer_os != null &&
    normalizeComputerOs(src.default_computer_os) == null
  ) {
    errors.default_computer_os = '必须是 macos、linux、windows 或 auto'
  }
  if (src.memory != null && !isMemoryOption(src.memory)) {
    errors.memory = `内存须为 ${VM_MEMORY_OPTIONS.join(' / ')}`
  }
  if (src.vcpus != null) {
    const n = typeof src.vcpus === 'number' ? src.vcpus : Number(src.vcpus)
    if (!Number.isInteger(n) || n < VM_VCPU_MIN || n > VM_VCPU_MAX) {
      errors.vcpus = `vCPU须为 ${VM_VCPU_MIN}–${VM_VCPU_MAX} 的整数`
    }
  }
  if (src.disk_gb != null) {
    const n =
      typeof src.disk_gb === 'number' ? src.disk_gb : Number(src.disk_gb)
    if (!Number.isInteger(n) || n < VM_DISK_GB_MIN || n > VM_DISK_GB_MAX) {
      errors.disk_gb = `磁盘须为 ${VM_DISK_GB_MIN}–${VM_DISK_GB_MAX} 的整数`
    }
  }
  if (src.cpu_model != null && !isCpuModel(src.cpu_model)) {
    errors.cpu_model = 'CPU 型号不在允许列表'
  }
  if (src.mac_oui != null) {
    const oui = String(src.mac_oui).trim()
    if (!MAC_OUI_RE.test(oui)) {
      errors.mac_oui = 'MAC 前缀须为 xx:xx:xx（三位十六进制）'
    }
  }
  return errors
}

export function validateVmConfigPatch(
  patch: unknown
): { ok: true } | { ok: false; error: string; field?: VmConfigField } {
  const errors = vmConfigFieldErrors(patch)
  const field = (Object.keys(errors) as VmConfigField[])[0]
  if (!field) return { ok: true }
  return { ok: false, error: errors[field] || '配置不合法', field }
}

export type CreateMachinePayload = {
  runtime_type: RuntimeType
  machine?: { memory: string; vcpus?: number; disk_gb?: number }
}

/** 创建槽位提交体：宿主机 `host` 不发送容器/KVM 规格；容器发送内存；KVM 发送内存 + vCPU + 磁盘。 */
export function createMachinePayload(input: {
  runtimeType: RuntimeType
  memory: string
  vcpus: number
  diskGb: number
}): CreateMachinePayload {
  if (input.runtimeType === 'host') {
    return { runtime_type: 'host' }
  }
  const memory = isMemoryOption(input.memory)
    ? input.memory
    : VM_CONFIG_DEFAULTS.memory
  const machine: NonNullable<CreateMachinePayload['machine']> = { memory }
  if (input.runtimeType === 'kvm') {
    machine.vcpus = intInRange(
      input.vcpus,
      VM_VCPU_MIN,
      VM_VCPU_MAX,
      VM_CONFIG_DEFAULTS.vcpus
    )
    machine.disk_gb = intInRange(
      input.diskGb,
      VM_DISK_GB_MIN,
      VM_DISK_GB_MAX,
      VM_CONFIG_DEFAULTS.disk_gb
    )
  }
  return { runtime_type: input.runtimeType, machine }
}

export function runtimeTypeOf(
  vm: Pick<Vm, 'runtime_type' | 'runtime'> | null | undefined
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

export function runtimeTypeLabel(
  type: RuntimeType
): '宿主机 Rust 内核' | '容器' | 'KVM' {
  if (type === 'host') return '宿主机 Rust 内核'
  return type === 'kvm' ? 'KVM' : '容器'
}

export type KvmAvailability =
  | { status: 'loading' }
  | { status: 'ok'; accel: 'kvm' | 'tcg' | null }
  | { status: 'disabled'; reason: string }
  | { status: 'unknown'; reason: string }

export function kvmAvailabilityFromLocal(input: {
  fetching: boolean
  error: unknown
  kvm?: KvmProbe
}): KvmAvailability {
  if (input.error) {
    const msg =
      input.error instanceof Error ? input.error.message : '无法探测宿主 KVM'
    return { status: 'unknown', reason: msg || '无法探测宿主 KVM' }
  }
  if (input.fetching && input.kvm == null) return { status: 'loading' }
  if (!input.kvm) {
    return { status: 'unknown', reason: '宿主未返回 KVM 探测结果' }
  }
  if (input.kvm.ok) return { status: 'ok', accel: input.kvm.accel }
  return {
    status: 'disabled',
    reason: input.kvm.error || '宿主无 /dev/kvm',
  }
}

export function kvmAvailabilityFromPreflight(input: {
  fetching: boolean
  error: unknown
  data?: NodePreflight
}): KvmAvailability {
  if (input.fetching && !input.data) return { status: 'loading' }
  if (input.error) {
    const msg =
      input.error instanceof Error ? input.error.message : '节点预检失败'
    return { status: 'unknown', reason: msg || '节点预检失败' }
  }
  const check = input.data?.checks.find((c) => c.id === 'kvm')
  return kvmAvailabilityFromCheck(check)
}

/** 节点 docker 预检可能没有 kvm 项：选项保持可选，真正选 KVM 后再跑带 runtime_type 的预检。 */
export function kvmAvailabilityFromCheck(
  check: PreflightCheck | undefined
): KvmAvailability {
  if (!check) return { status: 'ok', accel: null }
  if (check.ok) return { status: 'ok', accel: 'kvm' }
  if (check.level === 'warn') return { status: 'ok', accel: 'tcg' }
  return { status: 'disabled', reason: check.message || '宿主无 /dev/kvm' }
}

/** 可在线提升到的内存档（只升不降）；当前值不在档位里按 512m 算。 */
export function memoryRaiseOptions(current: string): VmMemoryOption[] {
  const idx = VM_MEMORY_OPTIONS.indexOf(current as VmMemoryOption)
  const base = idx >= 0 ? idx : VM_MEMORY_OPTIONS.indexOf('512m')
  return VM_MEMORY_OPTIONS.filter((_, i) => i > base)
}

/** 记住的目标已不在可选档里（刚提升过、配置变了）时回落到最小可提档。 */
export function memoryRaiseTarget(
  picked: string | null | undefined,
  options: readonly VmMemoryOption[]
): VmMemoryOption | null {
  if (picked && options.includes(picked as VmMemoryOption)) {
    return picked as VmMemoryOption
  }
  return options[0] ?? null
}
