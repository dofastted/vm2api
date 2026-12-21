import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import {
  useMutation,
  useQuery,
  useQueryClient,
  type UseMutationResult,
} from '@tanstack/react-query'
import { Link, useNavigate } from '@tanstack/react-router'
import type { PreflightCheck } from '@/types/panel-cluster'
import type {
  ComputerSource,
  CreateOptionDatabase,
  CreateOptionSpec,
} from '@/types/panel-computer-specs'
import type { ComputerOsOption, VmRoutingConfig } from '@/types/panel-routing'
import type { RuntimeType } from '@/types/panel-vm'
import { ChevronRight } from 'lucide-react'
import { toast } from 'sonner'
import { api, isApiError } from '@/lib/api'
import { importErrorMessage } from '@/lib/import-errors'
import { cn } from '@/lib/utils'
import { vmIdOf } from '@/lib/vm-name'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { ChoiceTiles, Segmented } from '@/components/choice-tiles'
import { PlatformChip } from '@/components/platform-chip'
import { meQueryOptions } from '@/features/auth/queries'
import { dashboardQueryOptions } from '@/features/overview/queries'
import {
  COMPUTER_SOURCE_OPTIONS,
  claudeComputerFields,
  computerSourceBlockedReason,
  createLocaleField,
  databaseCountForOs,
} from '@/features/specs/custom-spec-model'
import {
  CreateExitField,
  useCreateExit,
  type CreateExit,
} from '@/features/vm/create-exit-field'
import {
  CRAG_DEBIAN13_SLOT_NOTICE,
  KERNELS,
  VM_COMPUTER_OS_OPTIONS,
  VM_CREATE_AFTER,
  VM_LOCALES,
  VM_REGION_AUTO,
  VM_REGIONS,
  computerOsLabel,
  isCragDebian13Kernel,
  kernelProfile,
} from '@/features/vm/create-options'
import {
  DEFAULT_COMPUTER_OS,
  TCG_WARNING,
  VM_DISK_GB_MAX,
  VM_DISK_GB_MIN,
  VM_MEMORY_LABELS,
  VM_MEMORY_OPTIONS,
  VM_VCPU_OPTIONS,
  createMachinePayload,
  isMemoryOption,
  kvmAvailabilityFromLocal,
  kvmAvailabilityFromPreflight,
  normalizeVmConfig,
  type KvmAvailability,
  type VmMemoryOption,
} from '@/features/vm/machine-spec'
import { preflightChecksFromError } from '@/features/vm/placement'
import {
  PlacementField,
  PreflightCheckList,
  usePlacement,
  type Placement,
} from '@/features/vm/placement-field'
import {
  vmCreateOptionsQueryOptions,
  vmsListQueryOptions,
} from '@/features/vm/queries'
import { PendingVmWrite } from './pending-vm-write'
import { VmDialogActions } from './vm-dialog-actions'

/** 「之后」的 5 档，对齐 index.html `createVmFromPage()` 的派生逻辑。 */
export type CreateVmAfter = 'idle' | 'start' | 'proxy' | 'active' | 'full'

type Platform = 'anthropic' | 'openai'

type CreateVmDataplane = 'wrap' | 'crag'

const DATAPLANE_LABEL: Record<CreateVmDataplane, string> = {
  wrap: 'cli-node（标准，默认）',
  crag: 'CRAG（需授权）',
}

const CRAG_UNSUPPORTED = '此机器不支持 CRAG，只安装标准内核'

function cragDisabledReason(
  placement: Placement,
  localSupported: boolean | undefined,
  localPending: boolean
): string | null {
  if (!placement.nodeId) {
    if (localSupported === true) return null
    return localPending ? '正在检测本机 CRAG 支持情况…' : CRAG_UNSUPPORTED
  }

  const node = placement.nodes.find((n) => n.id === placement.nodeId)
  const preflight = placement.preflight.data
  if (
    node?.platform === 'darwin' ||
    preflight?.checks.some((c) => c.id === 'arch' && !c.ok)
  ) {
    return CRAG_UNSUPPORTED
  }
  // Older nodes without a platform are Linux; their preflight already checks amd64.
  return preflight?.ok === true ? null : '目标节点通过 Linux amd64 预检后可选。'
}

type CreateVmResponse = {
  id?: string
  vm_id?: string
  vm?: { id?: string }
  start_error?: string
  /** 指定出口在创建瞬间没绑上（被别处占满等）。 */
  proxy_error?: string
}

/**
 * 「之后」→ 三个布尔的派生。index.html `createVmFromPage()`:
 *   start = after !== 'idle'
 *   auto_allocate_proxy = after === 'proxy' || after === 'full'
 *   activate = after === 'active' || after === 'full'
 */
function deriveAfter(after: string) {
  return {
    start: after !== 'idle',
    auto_allocate_proxy: after === 'proxy' || after === 'full',
    activate: after === 'active' || after === 'full',
  }
}

const MEMORY_SHORT: Record<VmMemoryOption, string> = {
  '256m': '256M',
  '512m': '512M',
  '1g': '1G',
  '1536m': '1.5G',
  '2g': '2G',
  '3g': '3G',
  '4g': '4G',
  '8g': '8G',
  '16g': '16G',
}

type CreateVmResult = { id: string; startError: string; proxyError: string }

/** 创建表单的草稿：表单与规格单读同一份。 */
export interface CreateVmDraft {
  isAdmin: boolean
  pinnedAfter?: CreateVmAfter
  platform: Platform
  setPlatform: (next: Platform) => void
  dataplane: CreateVmDataplane
  setDataplane: (next: CreateVmDataplane) => void
  cragDisabledReason: string | null
  cragOsSelected?: boolean
  cragOsDisabledReason?: string | null
  kernel: string
  setKernel: (next: string) => void
  name: string
  setName: (next: string) => void
  typedName: string
  after: string
  setAfter: (next: string) => void
  region: string
  setRegion: (next: string) => void
  locale: string
  setLocale: (next: string) => void
  /** 模拟计算机系统（仅 Claude 槽提交）。 */
  computerOs: ComputerOsOption
  setComputerOs: (next: ComputerOsOption) => void
  /** 规格来源（仅 Claude 槽提交；builtin 时不发任何新字段）。 */
  computerSource: ComputerSource
  setComputerSource: (next: ComputerSource) => void
  computerSpecId: string
  setComputerSpecId: (next: string) => void
  customSpecs: CreateOptionSpec[]
  /** 系统唯一的共享真机数据库（条目统计）。 */
  computerDatabase: CreateOptionDatabase | null
  /** 已选来源但缺选项 / 系统不匹配 / 远端节点：提交按钮禁用的原因。 */
  computerSourceBlocked: string | null
  runtimeType: RuntimeType
  setRuntime: (next: RuntimeType) => void
  memory: string
  setMemory: (next: string) => void
  vcpus: number
  setVcpus: (next: number) => void
  diskGb: number
  setDiskGb: (next: number) => void
  placement: Placement
  kvmAvail: KvmAvailability
  /** 本机不支持 KVM：选项禁用，草稿回落容器。 */
  kvmBlocked: boolean
  exit: CreateExit
  wantsExit: boolean
  /** 浏览器桌面伴生（仅 Claude 容器槽可勾选）。 */
  desktop: boolean
  setDesktop: (next: boolean) => void
  /** 管理员 + Claude 容器槽才显示勾选项并提交。 */
  desktopAllowed: boolean
  create: UseMutationResult<CreateVmResult, Error, void>
  /** 预检未过 / KVM 仍在检测：提交按钮禁用。 */
  blocked: boolean
  placementChecks: PreflightCheck[]
}

/**
 * 按「规格默认值 + 用户本次手动覆盖 + 目标宿主能力」推导新建/导入槽位的有效字段。
 * 纯函数便于单测覆盖，也避免首屏 create-options 尚未返回时误清规格默认值。
 */
export function resolveCreateVmDefaults(input: {
  vmCfg: VmRoutingConfig
  platformOverride: Platform | null
  dataplaneOverride: CreateVmDataplane | null
  kernelOverride: string | null
  regionOverride: string | null
  localeOverride: string | null
  computerOsOverride?: ComputerOsOption | null
  cragDisabledReason: string | null
}): {
  platform: Platform
  kernel: string
  dataplane: CreateVmDataplane
  region: string
  locale: string
  computerOs: ComputerOsOption
  cragOsSelected: boolean
  cragOsDisabledReason: string | null
} {
  const platform = input.platformOverride ?? input.vmCfg.default_platform
  const cragOsDisabledReason =
    platform === 'openai'
      ? 'CRAG Debian 13 仅支持 Claude / CRAG 槽位'
      : input.cragDisabledReason
  const preferredKernel = input.kernelOverride ?? input.vmCfg.default_kernel
  const kernel =
    isCragDebian13Kernel(preferredKernel) && cragOsDisabledReason !== null
      ? KERNELS[0].id
      : preferredKernel
  const cragOsSelected = isCragDebian13Kernel(kernel)
  const preferredDataplane =
    input.dataplaneOverride ?? input.vmCfg.default_dataplane
  const dataplane: CreateVmDataplane =
    platform === 'anthropic' && input.cragDisabledReason === null
      ? cragOsSelected
        ? 'crag'
        : preferredDataplane
      : 'wrap'
  const region = input.regionOverride ?? input.vmCfg.default_region
  const locale = input.localeOverride ?? input.vmCfg.default_locale
  const computerOs =
    input.computerOsOverride ??
    input.vmCfg.default_computer_os ??
    DEFAULT_COMPUTER_OS
  return {
    platform,
    kernel,
    dataplane,
    region,
    locale,
    computerOs,
    cragOsSelected,
    cragOsDisabledReason,
  }
}

/** 推导有效运行形态：GPT 默认宿主机服务（可选切回容器/KVM），Claude 仅容器/KVM。 */
export function resolveCreateVmRuntime(input: {
  platform: Platform
  defaultRuntime: RuntimeType
  runtimeOverride: RuntimeType | null
  kvmBlocked: boolean
}): RuntimeType {
  const fallback: RuntimeType =
    input.platform === 'openai'
      ? 'host'
      : input.defaultRuntime === 'host'
        ? 'docker'
        : input.defaultRuntime
  const candidate: RuntimeType =
    input.runtimeOverride == null
      ? fallback
      : input.platform !== 'openai' && input.runtimeOverride === 'host'
        ? fallback
        : input.runtimeOverride
  if (candidate === 'kvm' && input.kvmBlocked) {
    return input.platform === 'openai' ? 'host' : 'docker'
  }
  return candidate
}

/**
 * 创建槽位的全部草稿状态 + 提交。表单与规格单是同一份草稿的两种呈现，
 * 所以状态放在外层，导入流程把规格单放右栏，弹窗把它省掉。
 *
 * pinnedAfter：传入即固定「之后」档位（导入流程用 idle，出口在下一步手选）。
 */
export function useCreateVmDraft({
  pinnedAfter,
  onCreated,
  nodeId,
}: {
  pinnedAfter?: CreateVmAfter
  onCreated?: (id: string) => void
  /** 预选的目标机器；空 = 本机。 */
  nodeId?: string
} = {}): CreateVmDraft {
  const qc = useQueryClient()
  const navigate = useNavigate()
  const [platformOverride, setPlatformOverride] = useState<Platform | null>(
    null
  )
  const [dataplaneOverride, setDataplaneOverride] =
    useState<CreateVmDataplane | null>(null)
  const [kernelOverride, setKernelOverride] = useState<string | null>(null)
  const [name, setName] = useState('')
  const [after, setAfter] = useState<string>(pinnedAfter || 'start')
  const [regionOverride, setRegionOverride] = useState<string | null>(null)
  const [localeOverride, setLocaleOverride] = useState<string | null>(null)
  const [computerOsOverride, setComputerOsOverride] =
    useState<ComputerOsOption | null>(null)
  const [runtimeOverride, setRuntimeOverride] = useState<RuntimeType | null>(
    null
  )
  const [computerSource, setComputerSource] =
    useState<ComputerSource>('builtin')
  const [computerSpecId, setComputerSpecId] = useState('')
  const [memoryOverride, setMemoryOverride] = useState<string | null>(null)
  const [vcpusOverride, setVcpusOverride] = useState<number | null>(null)
  const [diskOverride, setDiskOverride] = useState<number | null>(null)

  const me = useQuery(meQueryOptions())
  const createOptions = useQuery(vmCreateOptionsQueryOptions())
  const vmCfg = normalizeVmConfig(createOptions.data?.vm)
  const platform = platformOverride ?? vmCfg.default_platform
  const preferredRuntime: RuntimeType =
    runtimeOverride ?? (platform === 'openai' ? 'host' : vmCfg.default_runtime)
  const memory = memoryOverride ?? vmCfg.memory
  const vcpus = vcpusOverride ?? vmCfg.vcpus
  const diskGb = diskOverride ?? vmCfg.disk_gb
  const rawPreferredKernel = kernelOverride ?? vmCfg.default_kernel
  const placementKernel =
    platform === 'openai' && isCragDebian13Kernel(rawPreferredKernel)
      ? KERNELS[0].id
      : rawPreferredKernel

  const typedName = name.trim()
  const placement = usePlacement(
    placementKernel,
    preferredRuntime === 'host' ? 'docker' : preferredRuntime,
    platform === 'openai' ? undefined : nodeId
  )
  const disabledReason = cragDisabledReason(
    placement,
    createOptions.data?.crag_supported,
    createOptions.isPending
  )
  const resolved = resolveCreateVmDefaults({
    vmCfg,
    platformOverride,
    dataplaneOverride,
    kernelOverride,
    regionOverride,
    localeOverride,
    computerOsOverride,
    cragDisabledReason: disabledReason,
  })
  const {
    kernel: effectiveKernel,
    dataplane,
    region,
    locale,
    computerOs,
    cragOsSelected,
    cragOsDisabledReason,
  } = resolved
  const optionsSettled =
    !createOptions.isPending && !placement.preflight.isFetching
  // 仅当用户手动覆盖后又切到明确不支持的目标时清除手动覆盖，不覆盖默认规格继承。
  useEffect(() => {
    if (
      optionsSettled &&
      kernelOverride !== null &&
      kernelOverride !== effectiveKernel
    ) {
      setKernelOverride(effectiveKernel)
    }
  }, [optionsSettled, kernelOverride, effectiveKernel])
  useEffect(() => {
    if (
      optionsSettled &&
      dataplaneOverride !== null &&
      dataplaneOverride !== dataplane
    ) {
      setDataplaneOverride(dataplane)
    }
  }, [optionsSettled, dataplaneOverride, dataplane])
  const kvmAvail: KvmAvailability = placement.nodeId
    ? kvmAvailabilityFromPreflight({
        fetching: placement.preflight.isFetching,
        error: placement.preflight.error,
        data: placement.preflight.data,
      })
    : kvmAvailabilityFromLocal({
        fetching: createOptions.isFetching,
        error: createOptions.error,
        kvm: createOptions.data?.kvm,
      })
  const kvmBlocked =
    !placement.nodeId &&
    (kvmAvail.status === 'disabled' || kvmAvail.status === 'unknown')
  // OpenAI/Codex 默认走宿主机服务（不使用容器 / KVM），也允许按需显式改选 Docker / KVM；
  // Claude 槽仅支持 Docker / KVM，宿主不支持 KVM 时静默回落容器。
  const runtimeType = resolveCreateVmRuntime({
    platform,
    defaultRuntime: vmCfg.default_runtime,
    runtimeOverride,
    kvmBlocked,
  })
  const isHostCodex = platform === 'openai' && runtimeType === 'host'
  const kvmPending =
    !isHostCodex &&
    runtimeType === 'kvm' &&
    !placement.nodeId &&
    kvmAvail.status === 'loading'
  const exit = useCreateExit(platform === 'openai' ? '' : placement.nodeId)
  const customSpecs = createOptions.data?.custom_specs ?? []
  const computerDatabase = createOptions.data?.computer_database ?? null
  const pickedSpec =
    computerSource === 'custom_spec'
      ? customSpecs.find((s) => s.id === computerSpecId)
      : undefined
  // 指定自定义规格时，规格自己的系统说了算。
  const submitComputerOs: ComputerOsOption = pickedSpec?.os ?? computerOs
  const computerSourceBlocked =
    platform !== 'anthropic' || computerSource === 'builtin'
      ? null
      : placement.nodeId
        ? '自定义规格 / 共享真机数据库只能在本机建槽'
        : computerSourceBlockedReason({
            source: computerSource,
            specId: computerSpecId,
            specs: customSpecs,
            database: computerDatabase,
            computerOs,
          })
  const wantsExit = after !== 'idle'
  const [desktop, setDesktop] = useState(false)
  // 桌面伴生仅管理员可开（后端同口径），且只对 Claude 容器槽有意义。
  const desktopAllowed =
    me.data?.role === 'admin' &&
    platform === 'anthropic' &&
    runtimeType !== 'kvm'

  const create = useMutation({
    mutationFn: async () => {
      // 纯非 ASCII 名称（如「测试槽」）清洗后为空：不发 id，让后端自动编号。
      const id = typedName ? vmIdOf(typedName) || undefined : undefined
      const nodeId = platform === 'openai' ? '' : placement.nodeId
      const payload = isHostCodex
        ? {
            id,
            ...(typedName ? { name: typedName } : {}),
            locale,
            // 「自动」是纯 UI 哨兵值，不发给后端。
            region: region === VM_REGION_AUTO ? undefined : region,
            ...deriveAfter(after),
            platform,
            family: 'codex',
            runtime_type: 'host' as const,
            ...(wantsExit && exit.proxyId ? { proxy_id: exit.proxyId } : {}),
          }
        : {
            id,
            ...(typedName ? { name: typedName } : {}),
            kernel: effectiveKernel,
            // 自定义规格且没手选语言：不发，让规格预设生效（后端：手选 > 预设 > 默认）。
            ...createLocaleField({
              source: platform === 'anthropic' ? computerSource : 'builtin',
              localeOverride,
              locale,
            }),
            // 「自动」是纯 UI 哨兵值，不发给后端。
            region: region === VM_REGION_AUTO ? undefined : region,
            // 并发、权重不在创建时定：后端按设置里的全局默认（Claude / OpenAI 各自）填。
            ...deriveAfter(after),
            platform,
            family: platform === 'openai' ? 'codex' : 'claude',
            ...(platform === 'anthropic'
              ? claudeComputerFields({
                  dataplane,
                  computerOs,
                  source: computerSource,
                  specId: computerSpecId,
                  specs: customSpecs,
                })
              : {}),
            ...(nodeId ? { node_id: nodeId } : {}),
            ...(wantsExit && exit.proxyId ? { proxy_id: exit.proxyId } : {}),
            ...(desktopAllowed && desktop ? { desktop: true } : {}),
            ...createMachinePayload({ runtimeType, memory, vcpus, diskGb }),
          }
      const data = await api<CreateVmResponse>('/api/panel/vms/create', {
        method: 'POST',
        body: JSON.stringify(payload),
      })
      return {
        id: data.id || data.vm_id || data.vm?.id || id || '',
        startError: data.start_error || '',
        proxyError: data.proxy_error || '',
      }
    },
    onSuccess: async (created) => {
      if (created.proxyError) {
        toast.warning(`出口未绑定：${created.proxyError}`)
      }
      // 建完不跳转：连着建好几台时不被打断。要去这台槽里配出口、导账号的，从提示上直接
      // 进详情；默认 4 秒太短，按钮还没看清就没了。
      const openCreated = created.id
        ? {
            duration: 8000,
            action: {
              label: '打开槽位详情',
              onClick: () =>
                void navigate({ to: '/vm/$id', params: { id: created.id } }),
            },
          }
        : undefined
      if (created.startError) {
        toast.warning(
          created.id
            ? `已创建 ${created.id}，开机失败：${created.startError}`
            : `已创建，开机失败：${created.startError}`,
          openCreated
        )
      } else {
        toast.success(
          created.id ? `已创建 ${created.id}` : '已创建',
          openCreated
        )
      }
      setName('')
      await Promise.all([
        qc.invalidateQueries({ queryKey: dashboardQueryOptions().queryKey }),
        qc.invalidateQueries({ queryKey: vmsListQueryOptions().queryKey }),
      ])
      // 拿不到 id 时不回调：导入流程会把空 id 当成取消选中。
      if (created.id) onCreated?.(created.id)
    },
    onError: (error: Error) => {
      const message = importErrorMessage(error)
      toast.error(
        pinnedAfter
          ? message
          : `创建槽位 ${typedName || '（自动编号）'} 失败 · ${message}`
      )
      // 预检在提交前后可能变了（节点掉线 / 镜像被删），刷新一次让检查项同步。
      if (isApiError(error) && error.code === 'placement_preflight_failed') {
        void placement.preflight.refetch()
      }
    },
  })

  return {
    isAdmin: me.data?.role === 'admin',
    pinnedAfter,
    platform,
    setPlatform: (next: Platform) => {
      setPlatformOverride(next)
      setRuntimeOverride((prev) => {
        if (next === 'openai') return null
        return prev === 'host' ? null : prev
      })
    },
    dataplane,
    setDataplane: (next: CreateVmDataplane) => setDataplaneOverride(next),
    cragDisabledReason: disabledReason,
    cragOsSelected,
    cragOsDisabledReason,
    kernel: effectiveKernel,
    setKernel: (next: string) => setKernelOverride(next),
    name,
    setName,
    typedName,
    after,
    setAfter,
    region,
    setRegion: (next: string) => setRegionOverride(next),
    locale,
    setLocale: (next: string) => setLocaleOverride(next),
    computerOs: submitComputerOs,
    setComputerOs: (next: ComputerOsOption) => setComputerOsOverride(next),
    computerSource,
    setComputerSource,
    computerSpecId,
    setComputerSpecId,
    customSpecs,
    computerDatabase,
    computerSourceBlocked,
    runtimeType,
    setRuntime: (next: RuntimeType) => setRuntimeOverride(next),
    memory,
    setMemory: (next: string) => {
      if (isMemoryOption(next)) setMemoryOverride(next)
    },
    vcpus,
    setVcpus: (n: number) => setVcpusOverride(n),
    diskGb,
    setDiskGb: (n: number) =>
      setDiskOverride(
        Math.min(VM_DISK_GB_MAX, Math.max(VM_DISK_GB_MIN, Math.round(n)))
      ),
    placement,
    kvmAvail,
    kvmBlocked,
    exit,
    wantsExit,
    desktop,
    setDesktop,
    desktopAllowed,
    create,
    blocked: isHostCodex
      ? false
      : (platform !== 'openai' && placement.blocked) ||
        kvmPending ||
        computerSourceBlocked !== null,
    placementChecks:
      platform === 'openai' ? [] : preflightChecksFromError(create.error),
  }
}

/** 规格的一句话：宿主机不配容器/KVM 规格；容器只读内存；KVM 带 vCPU 与磁盘。 */
export function machineLine(
  runtime: RuntimeType,
  memory?: string,
  vcpus?: number,
  diskGb?: number
): string {
  if (runtime === 'host') return '宿主机进程（无需容器 / 虚拟机）'
  const mem = memory
    ? VM_MEMORY_LABELS[memory as VmMemoryOption] || memory
    : '默认内存'
  if (runtime !== 'kvm') return `${mem} 内存`
  return [mem, vcpus ? `${vcpus} vCPU` : null, diskGb ? `${diskGb} GB` : null]
    .filter(Boolean)
    .join(' · ')
}

export type SpecRow = { label: string; value: ReactNode }

/** 右栏规格单：标签左、值右，数值等宽对齐。 */
export function SpecSheet({
  rows,
  className,
}: {
  rows: SpecRow[]
  className?: string
}) {
  return (
    <dl
      className={cn('grid grid-cols-[4.5rem_minmax(0,1fr)] gap-y-2', className)}
    >
      {rows.map((r) => (
        <div key={r.label} className='contents'>
          <dt className='text-xs leading-5 text-muted-foreground'>{r.label}</dt>
          <dd className='min-w-0 text-sm leading-5 break-words tabular-nums'>
            {r.value}
          </dd>
        </div>
      ))}
    </dl>
  )
}

export function draftSpecRows(d: CreateVmDraft): SpecRow[] {
  const isHostCodex = d.platform === 'openai' && d.runtimeType === 'host'
  const node =
    d.platform !== 'openai' && d.placement.nodeId
      ? d.placement.nodes.find((n) => n.id === d.placement.nodeId)
      : null
  if (isHostCodex) {
    return [
      {
        label: '平台',
        value: <PlatformChip kind='codex' />,
      },
      {
        label: '形态',
        value: '宿主机服务（无容器 / KVM）',
      },
      {
        label: '放置',
        value: '本机',
      },
      {
        label: '名称',
        value: d.typedName || (
          <span className='text-muted-foreground'>自动编号</span>
        ),
      },
    ]
  }
  return [
    {
      label: '平台',
      value: (
        <PlatformChip kind={d.platform === 'openai' ? 'codex' : 'claude'} />
      ),
    },
    ...(d.platform === 'anthropic'
      ? [{ label: '推理内核', value: DATAPLANE_LABEL[d.dataplane] }]
      : []),
    {
      label: '形态',
      value:
        d.runtimeType === 'kvm'
          ? d.kvmAvail.status === 'ok' && d.kvmAvail.accel === 'tcg'
            ? '虚拟机 (KVM · TCG)'
            : '虚拟机 (KVM)'
          : '容器 (Docker)',
    },
    {
      label: '系统',
      value: isCragDebian13Kernel(d.kernel)
        ? `${kernelProfile(d.kernel)?.name || d.kernel}（占用 CRAG 槽位）`
        : kernelProfile(d.kernel)?.name || d.kernel,
    },
    ...(d.platform === 'anthropic'
      ? [{ label: '模拟计算机', value: computerOsLabel(d.computerOs) }]
      : []),
    {
      label: '规格',
      value: machineLine(d.runtimeType, d.memory, d.vcpus, d.diskGb),
    },
    ...(d.desktopAllowed
      ? [{ label: '浏览器桌面', value: d.desktop ? '启用' : '关闭' }]
      : []),
    {
      label: '放置',
      value: node ? node.label || node.host : '本机',
    },
    {
      label: '名称',
      value: d.typedName || (
        <span className='text-muted-foreground'>自动编号</span>
      ),
    },
  ]
}

function Section({
  title,
  hint,
  action,
  summary,
  summaryCaution = false,
  children,
}: {
  title: string
  hint?: ReactNode
  action?: ReactNode
  /** 传入后该节默认收起，标题旁显示这一行；点标题再展开配置。 */
  summary?: ReactNode
  summaryCaution?: boolean
  children: ReactNode
}) {
  const [open, setOpen] = useState(summary == null)
  const head = (
    <div className='flex items-baseline justify-between gap-3'>
      {summary == null ? (
        <h4 className='text-sm font-semibold'>{title}</h4>
      ) : (
        <CollapsibleTrigger className='flex min-w-0 flex-1 cursor-pointer items-baseline gap-1.5 rounded-sm text-left outline-none focus-visible:ring-[3px] focus-visible:ring-select-border/40 data-[state=open]:[&_svg]:rotate-90'>
          <ChevronRight className='size-3.5 shrink-0 translate-y-px text-muted-foreground transition-transform duration-150' />
          <span className='text-sm font-semibold'>{title}</span>
          <span
            className={cn(
              'min-w-0 truncate text-sm font-normal tabular-nums',
              open && 'sr-only',
              summaryCaution
                ? 'text-[color:var(--status-caution)]'
                : 'text-muted-foreground'
            )}
          >
            {summary}
          </span>
        </CollapsibleTrigger>
      )}
      {action}
    </div>
  )
  const body = (
    <>
      {hint ? (
        <p className='text-xs leading-relaxed text-muted-foreground'>{hint}</p>
      ) : null}
      {children}
    </>
  )
  if (summary == null) {
    return (
      <section className='space-y-3 border-t pt-5 first:border-t-0 first:pt-0'>
        <div className='space-y-0.5'>
          {head}
          {hint ? (
            <p className='text-xs leading-relaxed text-muted-foreground'>
              {hint}
            </p>
          ) : null}
        </div>
        {children}
      </section>
    )
  }
  return (
    <Collapsible
      open={open}
      onOpenChange={setOpen}
      className='space-y-3 border-t pt-5 first:border-t-0 first:pt-0'
    >
      {head}
      <CollapsibleContent className='space-y-3'>{body}</CollapsibleContent>
    </Collapsible>
  )
}

function kvmDetail(avail: KvmAvailability, remote: boolean): ReactNode {
  if (avail.status === 'loading') return '正在检测宿主 KVM…'
  if (avail.status === 'disabled' || avail.status === 'unknown') {
    return remote ? `节点：${avail.reason}` : avail.reason
  }
  if (avail.accel === 'tcg') {
    return (
      <span className='text-[color:var(--status-caution)]'>{TCG_WARNING}</span>
    )
  }
  return '独立内核与硬件指纹（SMBIOS、MAC、磁盘序列号），需宿主 /dev/kvm。'
}

/**
 * 创建槽位的表单。先定账号平台与推理内核，再定机器形态、系统与规格，
 * 最后才是放置与名称这类可以不管的项。
 *
 * variant=flow：导入流程第 1 步，规格单在页面右栏，按钮是「创建空槽」。
 * variant=dialog：槽位页快捷创建，多一节「创建后」，带取消。
 */
export function CreateVmForm({
  draft: d,
  variant,
  onCancel,
}: {
  draft: CreateVmDraft
  variant: 'flow' | 'dialog'
  onCancel?: () => void
}) {
  const isHostCodex = d.platform === 'openai' && d.runtimeType === 'host'
  const remote = d.platform !== 'openai' && !!d.placement.nodeId
  const kvm = !isHostCodex && d.runtimeType === 'kvm'
  const cragOs = d.cragOsSelected ?? isCragDebian13Kernel(d.kernel)
  const cragOsDisabled =
    d.cragOsDisabledReason ??
    (d.platform === 'openai'
      ? 'CRAG Debian 13 仅支持 Claude / CRAG 槽位'
      : (d.cragDisabledReason ?? null))

  const formId = useId()
  const submitting = useRef(false)
  const desktopCheckboxId = `${formId}-desktop`

  return (
    <form
      id={formId}
      autoComplete='off'
      className='space-y-5'
      onSubmit={(e) => {
        e.preventDefault()
        if (d.create.isPending || d.blocked || submitting.current) return
        if (variant === 'flow') return d.create.mutate()
        submitting.current = true
        d.create.mutate(undefined, {
          onSettled: () => {
            submitting.current = false
          },
        })
      }}
    >
      <Section title='平台' hint='决定槽里跑哪种账号，创建后不能改。'>
        <ChoiceTiles
          label='槽位平台'
          value={d.platform}
          onChange={d.setPlatform}
          choices={[
            {
              value: 'anthropic',
              title: <PlatformChip kind='claude' />,
              detail: 'OAuth、Setup Token 或 Console Key，可跑官方初装。',
            },
            {
              value: 'openai',
              title: <PlatformChip kind='codex' />,
              detail:
                '支持宿主机服务直跑（默认，不使用容器 / KVM），也可按需选择 Docker 或 KVM。',
            },
          ]}
        />
      </Section>

      {d.platform === 'openai' ? (
        <Section
          title='形态'
          hint='推荐直接使用宿主机服务（复用宿主机 Rust Codex 内核，无需容器 / KVM，自动生成独立 Linux 物理机特征）；如确需兼容旧方式也可切换为 Docker 容器或 KVM 虚拟机。'
        >
          <ChoiceTiles
            label='槽位形态'
            value={d.runtimeType}
            onChange={d.setRuntime}
            choices={[
              {
                value: 'host',
                title: '宿主机服务（推荐）',
                detail:
                  '不使用容器 / KVM，零容器开销；自动生成独立 Linux 物理机特征并走出口代理。',
              },
              {
                value: 'docker',
                title: '容器 (Docker)',
                detail:
                  '兼容旧形态：创建轻量占位容器，推理仍走宿主机 Codex 内核。',
              },
              {
                value: 'kvm',
                title: '虚拟机 (KVM)',
                detail: kvmDetail(d.kvmAvail, false),
                disabled: d.kvmBlocked,
              },
            ]}
          />
          {isHostCodex ? (
            <div className='rounded-md border border-emerald-500/30 bg-emerald-500/5 px-3 py-2 text-xs text-foreground'>
              宿主机服务模式 · 无需配置容器 / KVM、系统镜像或 CPU / 内存 / 磁盘
            </div>
          ) : null}
        </Section>
      ) : null}

      {d.platform === 'anthropic' ? (
        <Section
          title='推理内核'
          hint={
            cragOs
              ? '已选 CRAG Debian 13：自动锁定 CRAG 推理内核，使用会占用 CRAG 槽位。'
              : d.cragDisabledReason === null
                ? '两套内核均预装，此处只选择运行内核'
                : undefined
          }
        >
          <ChoiceTiles
            label='推理内核'
            value={cragOs ? 'crag' : d.dataplane}
            onChange={d.setDataplane}
            choices={[
              {
                value: 'wrap',
                title: DATAPLANE_LABEL.wrap,
                disabled: cragOs,
                detail: cragOs ? 'CRAG Debian 13 仅支持 CRAG 推理内核' : null,
              },
              {
                value: 'crag',
                title: DATAPLANE_LABEL.crag,
                disabled: d.cragDisabledReason !== null,
                detail: d.cragDisabledReason,
              },
            ]}
          />
        </Section>
      ) : null}

      {d.platform === 'anthropic' ? (
        <Section
          title='形态'
          hint='容器轻、快；虚拟机给每个槽一台独立的机器。勾选浏览器桌面会为 Claude 槽创建伴生容器，共享本槽出口；创建后也可在详情页「更多操作 → 浏览器桌面」随时开启或关闭。'
          action={
            d.desktopAllowed ? (
              <label
                htmlFor={desktopCheckboxId}
                className='flex cursor-pointer items-center gap-2 text-sm font-normal'
              >
                <Checkbox
                  id={desktopCheckboxId}
                  checked={d.desktop}
                  onCheckedChange={(v) => d.setDesktop(v === true)}
                  aria-label='创建时启用浏览器桌面'
                />
                浏览器桌面
              </label>
            ) : null
          }
        >
          <ChoiceTiles
            label='槽位形态'
            value={d.runtimeType}
            onChange={d.setRuntime}
            choices={[
              {
                value: 'docker',
                title: '容器 (Docker)',
                detail: '共享宿主内核，秒级开机。规格只读内存。',
              },
              {
                value: 'kvm',
                title: '虚拟机 (KVM)',
                detail: kvmDetail(d.kvmAvail, remote),
                disabled: d.kvmBlocked,
              },
            ]}
          />
        </Section>
      ) : null}

      {!isHostCodex ? (
        <>
          <Section
            title='系统'
            hint='客体操作系统，决定槽里的发行版与包管理器。'
          >
            <ChoiceTiles
              label='客体系统'
              value={d.kernel}
              onChange={d.setKernel}
              className='grid-cols-2 lg:grid-cols-4'
              choices={KERNELS.map((k) => {
                const isCragOs = isCragDebian13Kernel(k.id)
                return {
                  value: k.id,
                  title: k.name,
                  disabled: isCragOs && cragOsDisabled !== null,
                  detail: isCragOs
                    ? cragOsDisabled || k.feats.slice(0, 2).join(' · ')
                    : k.feats.slice(0, 2).join(' · '),
                }
              })}
            />
            {cragOs ? (
              <p
                role='note'
                className='text-xs text-[color:var(--status-caution)]'
              >
                {CRAG_DEBIAN13_SLOT_NOTICE}
              </p>
            ) : null}
          </Section>

          {d.platform === 'anthropic' ? (
            <Section
              title='模拟计算机系统'
              hint='槽位的机器以哪种真机身份出现，创建后固定；自动按槽位均衡落到三种系统之一。'
            >
              <Segmented
                label='模拟计算机系统'
                value={d.computerOs}
                onChange={d.setComputerOs}
                options={VM_COMPUTER_OS_OPTIONS.map(([value, label]) => ({
                  value,
                  label,
                }))}
              />
              {d.computerSource === 'custom_spec' && d.computerSpecId ? (
                <p className='text-xs text-muted-foreground'>
                  已指定自定义规格，系统按规格固定为{' '}
                  {computerOsLabel(d.computerOs)}。
                </p>
              ) : null}
            </Section>
          ) : null}

          {d.platform === 'anthropic' ? <ComputerSourceSection d={d} /> : null}

          <Section
            title='规格'
            summary={machineLine(d.runtimeType, d.memory, d.vcpus, d.diskGb)}
            summaryCaution={d.memory === '256m' || d.memory === '512m'}
            hint={
              kvm
                ? '固化到槽位，开机后不变（Max 账号低于 2 GB 时自动提至 2 GB）。'
                : '容器只用内存上限；vCPU 与磁盘只对虚拟机生效。'
            }
            action={
              d.isAdmin ? (
                <Link
                  to='/specs'
                  className='text-xs text-muted-foreground underline-offset-4 hover:text-foreground hover:underline'
                >
                  修改默认值
                </Link>
              ) : null
            }
          >
            <div className='flex flex-wrap items-end gap-x-6 gap-y-3'>
              <div className='space-y-1.5'>
                <Label id='vm-memory-label'>内存</Label>
                <Segmented
                  label='槽位内存'
                  value={d.memory as VmMemoryOption}
                  onChange={d.setMemory}
                  options={VM_MEMORY_OPTIONS.map((id) => ({
                    value: id,
                    label: MEMORY_SHORT[id],
                  }))}
                />
              </div>
              {kvm ? (
                <>
                  <div className='space-y-1.5'>
                    <Label htmlFor='vm-vcpus'>vCPU</Label>
                    <Select
                      value={String(d.vcpus)}
                      onValueChange={(v) => d.setVcpus(Number(v))}
                    >
                      <SelectTrigger
                        id='vm-vcpus'
                        className='w-24'
                        aria-label='槽位 vCPU'
                      >
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        {VM_VCPU_OPTIONS.map((n) => (
                          <SelectItem key={n} value={String(n)}>
                            {n}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='vm-disk'>磁盘</Label>
                    <div className='flex items-center gap-1.5'>
                      <Input
                        id='vm-disk'
                        type='number'
                        className='w-24 tabular-nums'
                        min={VM_DISK_GB_MIN}
                        max={VM_DISK_GB_MAX}
                        value={d.diskGb}
                        onChange={(e) => {
                          const n = Number(e.target.value)
                          if (Number.isFinite(n)) d.setDiskGb(n)
                        }}
                      />
                      <span className='text-sm text-muted-foreground'>GB</span>
                    </div>
                  </div>
                </>
              ) : null}
            </div>
            {d.memory === '256m' || d.memory === '512m' ? (
              <p className='text-xs text-[color:var(--status-caution)]'>
                低于 1G：常驻 CLI 与官方初装同时运行时可能被 OOM
                {kvm ? '，虚拟机系统本身还要占一部分' : ''}。
              </p>
            ) : null}
          </Section>
        </>
      ) : null}

      <Section
        title='环境'
        hint='写进槽位的地区标签与系统语言（LANG）。时区不在这里选：绑定出口并完成地理探测后自动写入。'
      >
        <div className='space-y-4'>
          <div className='space-y-1.5'>
            <Label>区域</Label>
            <Segmented
              label='区域'
              value={d.region}
              onChange={d.setRegion}
              options={VM_REGIONS.map(([value, label]) => ({ value, label }))}
            />
          </div>
          <div className='space-y-1.5'>
            <Label>语言</Label>
            <Segmented
              label='语言'
              value={d.locale}
              onChange={d.setLocale}
              options={VM_LOCALES.map(([value, label]) => ({
                value,
                label: (
                  <span className='inline-flex items-baseline gap-1.5'>
                    {label}
                    <span className='font-mono text-[11px] opacity-70'>
                      {value.replace('.UTF-8', '')}
                    </span>
                  </span>
                ),
              }))}
            />
          </div>
        </div>
      </Section>

      {d.platform !== 'openai' && d.placement.visible ? (
        <Section title='放置' hint='放到集群节点前会先预检。'>
          <PlacementField
            placement={d.placement}
            kernel={d.kernel}
            runtimeType={d.runtimeType}
          />
        </Section>
      ) : null}

      <Section title='名称'>
        <Input
          aria-label='槽位名称'
          aria-describedby='slot-name-help'
          value={d.name}
          onChange={(e) => d.setName(e.target.value)}
          placeholder={
            d.platform === 'openai'
              ? '留空自动编号，如 vm-c-01'
              : '留空自动编号，如 vm-a-01'
          }
          className='max-w-sm'
        />
        <p id='slot-name-help' className='text-xs text-muted-foreground'>
          名称会显示在列表中；可用的字母或数字也会用于生成槽位
          ID。留空或只填中文时自动编号。
        </p>
        <p className='text-xs text-muted-foreground'>
          并发跟随设置里的全局默认（创建后可在槽位详情钉住单槽值）。
        </p>
      </Section>

      {variant === 'dialog' && !d.pinnedAfter ? (
        <Section title='创建后'>
          <Field label='接着做' htmlFor={`${formId}-after`}>
            <Select value={d.after} onValueChange={d.setAfter}>
              <SelectTrigger id={`${formId}-after`} aria-label='接着做'>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {VM_CREATE_AFTER.map(([v, l]) => (
                  <SelectItem key={v} value={v}>
                    {l}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </Field>
          {d.wantsExit && d.exit.visible ? (
            <CreateExitField exit={d.exit} remote={remote} />
          ) : null}
        </Section>
      ) : null}

      {d.placementChecks.length ? (
        <div className='space-y-1 rounded-lg border border-[color:var(--status-bad)]/40 p-3'>
          <p className='text-xs text-[color:var(--status-bad)]'>
            目标节点预检未通过：
          </p>
          <PreflightCheckList checks={d.placementChecks} />
        </div>
      ) : null}

      {variant === 'flow' ? (
        <SpecSheet
          rows={draftSpecRows(d)}
          className='rounded-lg border bg-muted/30 p-3 lg:hidden'
        />
      ) : null}

      {d.create.error ? (
        <p
          role='alert'
          className='text-xs wrap-anywhere text-[color:var(--status-bad)]'
        >
          {importErrorMessage(d.create.error)}
        </p>
      ) : null}
      <VmDialogActions pending={d.create.isPending}>
        <div
          className={
            variant === 'flow'
              ? 'flex flex-wrap items-center justify-end gap-2 border-t pt-4'
              : 'contents'
          }
        >
          {!d.create.error && variant === 'flow' ? (
            <p className='me-auto text-xs text-muted-foreground'>
              创建后在下面绑出口、导入账号。
            </p>
          ) : null}
          {onCancel ? (
            <Button type='button' variant='outline' onClick={onCancel}>
              取消
            </Button>
          ) : null}
          <Button
            type='submit'
            form={formId}
            disabled={d.create.isPending || d.blocked}
            loading={d.create.isPending}
          >
            {variant === 'flow' ? '创建空槽' : '创建槽位'}
          </Button>
        </div>
      </VmDialogActions>
    </form>
  )
}

export function CreateVmBody({
  nodeId,
  onDone,
}: {
  nodeId?: string
  onDone: () => void
}) {
  const draft = useCreateVmDraft({ onCreated: onDone, nodeId })
  return (
    <>
      {draft.create.isPending ? <PendingVmWrite action='创建槽位' /> : null}
      <CreateVmForm draft={draft} variant='dialog' />
    </>
  )
}

export function ComputerSourceSection({ d }: { d: CreateVmDraft }) {
  const isSpec = d.computerSource === 'custom_spec'
  const usesDb =
    d.computerSource === 'user_db' || d.computerSource === 'merged_prefer_user'
  const dbCount = databaseCountForOs(d.computerDatabase, d.computerOs)
  const dbLine = d.computerDatabase
    ? `共享真机数据库：macOS ${d.computerDatabase.distribution.macos} 条 · PC ${d.computerDatabase.distribution.pc} 条` +
      (d.computerOs === 'auto' ? '' : `（当前系统可用 ${dbCount} 条）`)
    : '本机未启用共享真机数据库'
  return (
    <Section
      title='规格来源'
      hint='机器身份从哪份真机规格里抽：内置真机池，或全员共享的真机数据库 / 自定义规格。创建时固定一份副本到槽位。'
      action={
        <Link
          to='/specs'
          className='text-xs text-muted-foreground underline-offset-4 hover:text-foreground hover:underline'
        >
          管理共享规格
        </Link>
      }
    >
      <div className='flex flex-wrap items-end gap-x-6 gap-y-3'>
        <div className='space-y-1.5'>
          <Label htmlFor='vm-computer-source'>来源</Label>
          <Select
            value={d.computerSource}
            onValueChange={(v) => d.setComputerSource(v as ComputerSource)}
          >
            <SelectTrigger
              id='vm-computer-source'
              aria-label='规格来源'
              className='w-60'
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {COMPUTER_SOURCE_OPTIONS.map(([value, label]) => (
                <SelectItem key={value} value={value}>
                  {label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
        {isSpec && d.customSpecs.length ? (
          <div className='space-y-1.5'>
            <Label htmlFor='vm-computer-spec'>自定义规格</Label>
            <Select
              value={d.computerSpecId || undefined}
              onValueChange={d.setComputerSpecId}
            >
              <SelectTrigger
                id='vm-computer-spec'
                aria-label='自定义规格'
                className='w-64'
              >
                <SelectValue placeholder='请选择' />
              </SelectTrigger>
              <SelectContent>
                {d.customSpecs.map((s) => (
                  <SelectItem key={s.id} value={s.id}>
                    {s.name} · {computerOsLabel(s.os)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
        ) : null}
      </div>
      {usesDb ? (
        <p className='text-xs text-muted-foreground tabular-nums'>
          {dbLine}
          {d.computerSource === 'merged_prefer_user' && dbCount === 0
            ? '；当前系统没有共享模板，将回落内置真机池。'
            : ''}
        </p>
      ) : null}
      {isSpec && !d.customSpecs.length ? (
        <p className='text-xs text-muted-foreground'>
          还没有自定义规格，先到{' '}
          <Link to='/specs' className='underline underline-offset-4'>
            规格页
          </Link>{' '}
          添加。
        </p>
      ) : d.computerSourceBlocked ? (
        <p className='text-xs text-[color:var(--status-caution)]'>
          {d.computerSourceBlocked}
        </p>
      ) : null}
    </Section>
  )
}

function Field({
  label,
  htmlFor,
  children,
}: {
  label: string
  htmlFor?: string
  children: ReactNode
}) {
  return (
    <div className='space-y-1.5'>
      <Label htmlFor={htmlFor}>{label}</Label>
      {children}
    </div>
  )
}
