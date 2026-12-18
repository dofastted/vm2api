import { useEffect, useRef, useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { VIEW_TITLES } from '@/config/nav'
import type { VmRoutingConfig } from '@/types/panel-routing'
import type { StatusTone } from '@/types/status'
import { ChevronRight } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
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
import { Switch } from '@/components/ui/switch'
import { ChoiceTiles, Segmented } from '@/components/choice-tiles'
import { PageHeader } from '@/components/page-header'
import { SectionSkeleton } from '@/components/page-skeletons'
import { PlatformChip } from '@/components/platform-chip'
import { QueryGate } from '@/components/query-gate'
import { SettingRow } from '@/components/setting-row'
import { StatusMark } from '@/components/status-mark'
import { meQueryOptions } from '@/features/auth/queries'
import { routingQueryOptions } from '@/features/settings/queries'
import { SaveBar } from '@/features/settings/save-bar'
import {
  CRAG_DEBIAN13_SLOT_NOTICE,
  KERNELS,
  VM_COMPUTER_OS_OPTIONS,
  VM_LOCALES,
  VM_REGIONS,
  computerOsLabel,
  isCragDebian13Kernel,
  kernelProfile,
} from '@/features/vm/create-options'
import {
  TCG_WARNING,
  VM_CPU_MODEL_LABELS,
  VM_CPU_MODELS,
  VM_DISK_GB_MAX,
  VM_DISK_GB_MIN,
  VM_MEMORY_LABELS,
  VM_MEMORY_OPTIONS,
  VM_VCPU_OPTIONS,
  DEFAULT_COMPUTER_OS,
  isCpuModel,
  isMemoryOption,
  normalizeVmConfig,
  vmConfigFieldErrors,
  type VmMemoryOption,
} from '@/features/vm/machine-spec'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { ComputerDatabaseManager } from './computer-database-manager'
import { CustomSpecManager } from './custom-spec-manager'

/*
THESIS: 规格 is the factory sheet every new slot is stamped from; the guest's own view of its hardware proves it.
OWN-WORLD: Graphite Operate console. Teal only on the save action. StatusMark is the only health language.
FIRST VIEWPORT: form groups left in decision order; right rail = host KVM state + the DMI readout the guest will see.
ANTI-PATTERN: settings soup in one card, decorative chips, hero metrics.
*/

type Draft = Record<string, unknown>

const SMBIOS_FIELDS = [
  ['manufacturer', '厂商', 'Manufacturer'],
  ['product', '型号', 'Product Name'],
  ['version', '版本', 'Version'],
  ['family', '系列', 'Family'],
] as const

const DATAPLANE_LABEL = {
  wrap: 'cli-node（标准，默认）',
  crag: 'CRAG（需授权）',
} as const

function regionLabel(id: string): string {
  return VM_REGIONS.find(([v]) => v === id)?.[1] || id
}

function localeLabel(id: string): string {
  const row = VM_LOCALES.find(([v]) => v === id)
  return row ? `${row[1]} (${row[0].replace('.UTF-8', '')})` : id
}

function Group({
  title,
  desc,
  summary,
  forceOpen = false,
  children,
}: {
  title: string
  desc?: ReactNode
  summary: ReactNode
  /** 这一组有校验错误时展开，避免错误藏在收起的配置里。 */
  forceOpen?: boolean
  children: ReactNode
}) {
  const [open, setOpen] = useState(false)
  useEffect(() => {
    if (forceOpen) setOpen(true)
  }, [forceOpen])
  return (
    <Collapsible
      open={open}
      onOpenChange={setOpen}
      className='border-t first:border-t-0'
    >
      <h3 className='text-sm font-semibold'>
        <CollapsibleTrigger className='flex w-full cursor-pointer items-baseline gap-1.5 rounded-sm py-3 text-left outline-none focus-visible:ring-[3px] focus-visible:ring-select-border/40 data-[state=open]:[&_svg]:rotate-90'>
          <ChevronRight className='size-3.5 shrink-0 translate-y-px text-muted-foreground transition-transform duration-150' />
          <span className='text-sm font-semibold'>{title}</span>
          <span
            className={cn(
              'min-w-0 truncate text-sm font-normal text-muted-foreground tabular-nums',
              open && 'sr-only'
            )}
          >
            {summary}
          </span>
        </CollapsibleTrigger>
      </h3>
      <CollapsibleContent className='space-y-4 pb-6'>
        {desc ? (
          <p className='max-w-[60ch] text-xs leading-relaxed text-muted-foreground'>
            {desc}
          </p>
        ) : null}
        {children}
      </CollapsibleContent>
    </Collapsible>
  )
}

function FieldError({ id, text }: { id?: string; text?: string }) {
  if (!text) return null
  return (
    <p id={id} role='alert' className='text-xs text-[color:var(--status-bad)]'>
      {text}
    </p>
  )
}

/** 宿主 KVM 的一句话状态：create-options 的探测是按已保存配置跑的。 */
function hostTone(
  kvm: { ok: boolean; accel: 'kvm' | 'tcg' | null } | undefined
): StatusTone {
  if (!kvm) return { key: 'kvm', text: '探测中', cls: 'none' }
  if (kvm.ok && kvm.accel === 'kvm')
    return { key: 'kvm', text: 'KVM 可用', cls: 'ok' }
  if (kvm.ok) return { key: 'kvm', text: '仅软件模拟', cls: 'caution' }
  return { key: 'kvm', text: '不可用', cls: 'bad' }
}

/** 新建与导入页打开时默认预选的槽位项预览。 */
function SlotDefaultsReadout({ cfg }: { cfg: VmRoutingConfig }) {
  const rows: [string, string][] = [
    ['平台', cfg.default_platform === 'openai' ? 'GPT (Codex)' : 'Claude'],
    ...(cfg.default_platform === 'anthropic'
      ? [
          [
            '推理内核',
            cfg.default_dataplane === 'crag' ? 'CRAG' : 'cli-node',
          ] as [string, string],
        ]
      : []),
    [
      '形态',
      cfg.default_platform === 'openai'
        ? '宿主机服务（可选容器 / KVM）'
        : cfg.default_runtime === 'kvm'
          ? '虚拟机 (KVM)'
          : '容器 (Docker)',
    ],
    [
      '系统',
      cfg.default_platform === 'openai'
        ? `宿主机免镜像（容器回退：${kernelProfile(cfg.default_kernel)?.name || cfg.default_kernel}）`
        : kernelProfile(cfg.default_kernel)?.name || cfg.default_kernel,
    ],
    ...(cfg.default_platform === 'anthropic'
      ? [
          ['模拟计算机', computerOsLabel(cfg.default_computer_os)] as [
            string,
            string,
          ],
        ]
      : []),
    ['区域', regionLabel(cfg.default_region)],
    ['语言', localeLabel(cfg.default_locale)],
  ]
  return (
    <dl className='grid grid-cols-[5.5rem_minmax(0,1fr)] gap-x-2 gap-y-1.5 text-xs leading-5'>
      {rows.map(([k, v]) => (
        <div key={k} className='contents'>
          <dt className='text-muted-foreground'>{k}</dt>
          <dd className='min-w-0 font-medium break-words'>{v}</dd>
        </div>
      ))}
    </dl>
  )
}

/** 客户机里 dmidecode / ip link 会读到的值。每槽随机的部分如实标出。 */
function GuestReadout({ cfg }: { cfg: VmRoutingConfig }) {
  const rows: [string, string, boolean?][] = [
    ...SMBIOS_FIELDS.map(
      ([key, , dmi]) => [dmi, cfg.smbios[key] || '—'] as [string, string]
    ),
    ['Serial Number', '每槽随机', true],
    ['UUID', '每槽随机', true],
    ['CPU', cfg.cpu_model],
    [
      'Memory',
      `${VM_MEMORY_LABELS[cfg.memory as VmMemoryOption] || cfg.memory} · ${cfg.vcpus} vCPU`,
    ],
    ['Disk', `${cfg.disk_gb} GB · 序列号随机`],
    ['MAC', `${cfg.mac_oui || '??:??:??'}:xx:xx:xx`],
  ]
  return (
    <dl className='grid grid-cols-[7.5rem_minmax(0,1fr)] gap-x-2 gap-y-1.5 font-mono text-xs leading-5 tabular-nums'>
      {rows.map(([k, v, random]) => (
        <div key={k} className='contents'>
          <dt className='text-muted-foreground'>{k}</dt>
          <dd
            className={cn(
              'min-w-0 break-all',
              random && 'font-sans text-muted-foreground'
            )}
          >
            {v}
          </dd>
        </div>
      ))}
    </dl>
  )
}

function AdminDefaults() {
  const routing = useQuery(routingQueryOptions())
  const options = useQuery(vmCreateOptionsQueryOptions())
  const qc = useQueryClient()
  const server = (routing.data?.vm as Draft | undefined) ?? null
  const [draft, setDraft] = useState<Draft | null>(null)
  const hydrated = useRef(false)

  // 首次拿到服务端值时落草稿；之后只在保存成功后重新对齐。
  useEffect(() => {
    if (hydrated.current || !routing.data) return
    hydrated.current = true
    setDraft(server ? { ...server } : {})
  }, [routing.data, server])

  const value = draft ?? server ?? {}
  const cfg = normalizeVmConfig(value)
  const errors = vmConfigFieldErrors({
    ...cfg,
    mac_oui: 'mac_oui' in value ? value.mac_oui : cfg.mac_oui,
    vcpus: 'vcpus' in value ? value.vcpus : cfg.vcpus,
    disk_gb: 'disk_gb' in value ? value.disk_gb : cfg.disk_gb,
  })
  const macValue =
    typeof value.mac_oui === 'string' ? value.mac_oui : cfg.mac_oui
  const diskValue =
    'disk_gb' in value && value.disk_gb != null
      ? String(value.disk_gb)
      : String(cfg.disk_gb)
  const firstError = Object.values(errors)[0]
  // 比较原始输入（MAC、磁盘可能处在非法的中间态），不比较归一后的值。
  const serverCfg = normalizeVmConfig(server)
  const dirty =
    draft !== null &&
    JSON.stringify({ ...cfg, mac_oui: macValue, disk_gb: diskValue }) !==
      JSON.stringify({ ...serverCfg, disk_gb: String(serverCfg.disk_gb) })

  function set(patch: Draft) {
    const smbiosPatch = patch.smbios
    setDraft({
      ...cfg,
      ...value,
      ...patch,
      smbios: {
        ...cfg.smbios,
        ...(typeof smbiosPatch === 'object' && smbiosPatch
          ? (smbiosPatch as Draft)
          : {}),
      },
    })
  }

  const save = useMutation({
    mutationFn: () =>
      api('/api/panel/routing', {
        method: 'PUT',
        body: JSON.stringify({ vm: { ...cfg, mac_oui: macValue.trim() } }),
      }),
    onSuccess: async () => {
      toast.success('规格已保存，之后创建的槽按此生成')
      hydrated.current = false
      setDraft(null)
      await Promise.all([
        qc.invalidateQueries({ queryKey: routingQueryOptions().queryKey }),
        qc.invalidateQueries({
          queryKey: vmCreateOptionsQueryOptions().queryKey,
        }),
      ])
    },
    onError: (error: Error) => toast.error(error.message),
  })

  const kvm = options.data?.kvm
  const cragSupported = options.data?.crag_supported
  const tone = hostTone(kvm)
  const cragOs = isCragDebian13Kernel(cfg.default_kernel)
  const platformSummary =
    cfg.default_platform === 'openai'
      ? 'GPT'
      : `Claude · ${cfg.default_dataplane === 'crag' ? 'CRAG' : 'cli-node'}`
  const computerOs = cfg.default_computer_os ?? DEFAULT_COMPUTER_OS
  const systemEnvSummary = `${kernelProfile(cfg.default_kernel)?.name || cfg.default_kernel} · ${computerOsLabel(computerOs)} · ${regionLabel(cfg.default_region)} · ${cfg.default_locale.replace('.UTF-8', '')}`

  return (
    <>
      <QueryGate
        loading={routing.isLoading}
        error={routing.error}
        skeleton={<SectionSkeleton titleWidth='w-24' rows={10} />}
      >
        <div className='grid max-w-6xl items-start gap-x-12 gap-y-8 lg:grid-cols-[minmax(0,1fr)_20rem]'>
          <div className='min-w-0 space-y-0'>
            <h2 className='sr-only'>默认规格配置</h2>
            <Group
              title='默认形态'
              summary={
                cfg.default_runtime === 'kvm' ? '虚拟机 (KVM)' : '容器 (Docker)'
              }
              forceOpen={!!errors.default_runtime}
              desc='导入页与快捷创建打开时预选这一项（GPT 槽默认直接走宿主机服务，不使用容器 / KVM，创建时可按需切换）。宿主不支持 KVM 时仍回落到容器。'
            >
              <ChoiceTiles
                label='默认形态'
                value={cfg.default_runtime}
                onChange={(next) => set({ default_runtime: next })}
                choices={[
                  {
                    value: 'docker',
                    title: '容器 (Docker)',
                    detail: '共享宿主内核，秒级开机。只读下面的内存。',
                  },
                  {
                    value: 'kvm',
                    title: '虚拟机 (KVM)',
                    detail: '独立内核与下面全部硬件指纹。需宿主 /dev/kvm。',
                  },
                ]}
              />
            </Group>

            <Group
              title='默认平台与内核'
              summary={platformSummary}
              forceOpen={
                !!(errors.default_platform || errors.default_dataplane)
              }
              desc='新建与导入页打开时默认预选。若目标机器不支持 CRAG，创建时仍会自动回落到 cli-node。'
            >
              <div className='space-y-4'>
                <div className='space-y-2'>
                  <span className='block text-sm leading-none font-medium'>
                    平台
                  </span>
                  <ChoiceTiles
                    label='默认平台'
                    value={cfg.default_platform}
                    onChange={(next) => {
                      if (next === 'openai') {
                        set({
                          default_platform: 'openai',
                          default_dataplane: 'wrap',
                          ...(cragOs ? { default_kernel: KERNELS[0].id } : {}),
                        })
                      } else {
                        set({ default_platform: 'anthropic' })
                      }
                    }}
                    choices={[
                      {
                        value: 'anthropic',
                        title: <PlatformChip kind='claude' />,
                        detail:
                          'OAuth、Setup Token 或 Console Key，可跑官方初装。',
                      },
                      {
                        value: 'openai',
                        title: <PlatformChip kind='codex' />,
                        detail:
                          'Codex OAuth 或 auth.json。默认宿主机服务（不使用容器 / KVM），创建时可按需切换。',
                      },
                    ]}
                  />
                  <FieldError text={errors.default_platform} />
                </div>
                {cfg.default_platform === 'anthropic' ? (
                  <div className='space-y-2'>
                    <span className='block text-sm leading-none font-medium'>
                      推理内核
                    </span>
                    <ChoiceTiles
                      label='默认推理内核'
                      value={cragOs ? 'crag' : cfg.default_dataplane}
                      onChange={(next) => set({ default_dataplane: next })}
                      choices={[
                        {
                          value: 'wrap',
                          title: DATAPLANE_LABEL.wrap,
                          disabled: cragOs,
                          detail: cragOs
                            ? '已选 CRAG Debian 13，锁定 CRAG 推理内核'
                            : '两套内核均预装，默认使用标准 cli-node。',
                        },
                        {
                          value: 'crag',
                          title: DATAPLANE_LABEL.crag,
                          detail:
                            cragSupported === false
                              ? '本机暂不支持 CRAG；保存后仅在支持 CRAG 的 Linux amd64 节点生效，本机创建时自动回落 cli-node。'
                              : '新建与导入 Claude 槽时默认选中 CRAG 推理内核。',
                        },
                      ]}
                    />
                    <FieldError text={errors.default_dataplane} />
                  </div>
                ) : null}
              </div>
            </Group>

            <Group
              title='默认系统与环境'
              summary={systemEnvSummary}
              forceOpen={
                !!(
                  errors.default_kernel ||
                  errors.default_computer_os ||
                  errors.default_region ||
                  errors.default_locale
                )
              }
              desc='新建与导入页默认预选的客体系统、模拟计算机系统、区域标签与系统语言（LANG）；时区仍由出口地理探测自动写入。'
            >
              <div className='space-y-4'>
                <div className='space-y-2'>
                  <span className='block text-sm leading-none font-medium'>
                    客体系统
                  </span>
                  <ChoiceTiles
                    label='默认客体系统'
                    value={cfg.default_kernel}
                    onChange={(next) =>
                      set({
                        default_kernel: next,
                        ...(isCragDebian13Kernel(next)
                          ? { default_dataplane: 'crag' }
                          : {}),
                      })
                    }
                    className='grid-cols-2 lg:grid-cols-3'
                    choices={KERNELS.map((k) => {
                      const isCragKernel = isCragDebian13Kernel(k.id)
                      const disabled =
                        isCragKernel && cfg.default_platform === 'openai'
                      return {
                        value: k.id,
                        title: k.name,
                        disabled,
                        detail: disabled
                          ? 'CRAG Debian 13 仅支持 Claude / CRAG 槽位'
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
                  <FieldError text={errors.default_kernel} />
                </div>
                <div className='divide-y border-t pt-1'>
                  <SettingRow
                    label='模拟计算机系统'
                    desc='Claude 槽位的机器以哪种真机身份出现：macOS 为 Apple 真机，自动按槽位均衡落到三种系统之一。已建的槽不受影响。'
                  >
                    <div className='space-y-1'>
                      <Segmented
                        label='默认模拟计算机系统'
                        value={computerOs}
                        onChange={(next) => set({ default_computer_os: next })}
                        options={VM_COMPUTER_OS_OPTIONS.map(([id, label]) => ({
                          value: id,
                          label,
                        }))}
                      />
                      <FieldError text={errors.default_computer_os} />
                    </div>
                  </SettingRow>
                  <SettingRow
                    label='区域'
                    desc='写进槽位的地区标签，不影响出口选择。'
                  >
                    <div className='space-y-1'>
                      <Segmented
                        label='默认区域'
                        value={cfg.default_region}
                        onChange={(next) => set({ default_region: next })}
                        options={VM_REGIONS.map(([id, label]) => ({
                          value: id,
                          label,
                        }))}
                      />
                      <FieldError text={errors.default_region} />
                    </div>
                  </SettingRow>
                  <SettingRow label='语言' desc='槽内系统语言（LANG）。'>
                    <div className='space-y-1'>
                      <Segmented
                        label='默认语言'
                        value={cfg.default_locale}
                        onChange={(next) => set({ default_locale: next })}
                        options={VM_LOCALES.map(([id, label]) => ({
                          value: id,
                          label: (
                            <span className='inline-flex items-baseline gap-1.5'>
                              {label}
                              <span className='font-mono text-[11px] opacity-70'>
                                {id.replace('.UTF-8', '')}
                              </span>
                            </span>
                          ),
                        }))}
                      />
                      <FieldError text={errors.default_locale} />
                    </div>
                  </SettingRow>
                </div>
              </div>
            </Group>

            <Group
              title='资源'
              summary={`${VM_MEMORY_LABELS[cfg.memory as VmMemoryOption] || cfg.memory} · ${cfg.vcpus} vCPU · ${diskValue || '—'} GB`}
              forceOpen={!!(errors.memory || errors.vcpus || errors.disk_gb)}
              desc='内存对两种形态都生效；vCPU 与磁盘只对虚拟机生效。'
            >
              <div className='divide-y'>
                <SettingRow
                  label='内存'
                  desc={
                    cfg.memory === '256m' || cfg.memory === '512m' ? (
                      <span className='text-[color:var(--status-caution)]'>
                        低于 1G：常驻 CLI 与官方初装同时运行时可能被 OOM。
                      </span>
                    ) : (
                      '容器的内存上限，或虚拟机的内存。'
                    )
                  }
                >
                  <Segmented
                    label='默认内存'
                    value={cfg.memory as VmMemoryOption}
                    onChange={(next) => {
                      if (isMemoryOption(next)) set({ memory: next })
                    }}
                    options={VM_MEMORY_OPTIONS.map((id) => ({
                      value: id,
                      label: VM_MEMORY_LABELS[id].replace(/ ?([MG])B$/, '$1'),
                    }))}
                  />
                </SettingRow>
                <SettingRow label='vCPU' desc='1–16。'>
                  <div className='space-y-1'>
                    <Select
                      value={String(cfg.vcpus)}
                      onValueChange={(next) => set({ vcpus: Number(next) })}
                    >
                      <SelectTrigger
                        className='w-28'
                        aria-label='默认 vCPU'
                        aria-invalid={!!errors.vcpus}
                        aria-describedby={
                          errors.vcpus ? 'specs-vcpus-error' : undefined
                        }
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
                    <FieldError id='specs-vcpus-error' text={errors.vcpus} />
                  </div>
                </SettingRow>
                <SettingRow
                  label='磁盘'
                  desc={`${VM_DISK_GB_MIN}–${VM_DISK_GB_MAX} GB（默认 1 GB，Max 账号自动提至 2 GB）。超出部分不预占宿主空间。`}
                >
                  <div className='space-y-1'>
                    <div className='flex items-center gap-1.5'>
                      <Input
                        className='w-28 tabular-nums'
                        type='number'
                        min={VM_DISK_GB_MIN}
                        max={VM_DISK_GB_MAX}
                        value={diskValue}
                        onChange={(e) => {
                          const raw = e.target.value
                          set({ disk_gb: raw === '' ? raw : Number(raw) })
                        }}
                        aria-invalid={!!errors.disk_gb}
                        aria-describedby={
                          errors.disk_gb ? 'specs-disk-error' : undefined
                        }
                        aria-label='默认磁盘 GB'
                      />
                      <span className='text-sm text-muted-foreground'>GB</span>
                    </div>
                    <FieldError id='specs-disk-error' text={errors.disk_gb} />
                  </div>
                </SettingRow>
              </div>
            </Group>

            <Group
              title='硬件指纹'
              summary={`${isCpuModel(cfg.cpu_model) ? VM_CPU_MODEL_LABELS[cfg.cpu_model] : cfg.cpu_model} · ${macValue || '—'}`}
              forceOpen={!!(errors.cpu_model || errors.mac_oui)}
              desc='只对虚拟机生效。写进客户机的 CPU 型号与 DMI；序列号、UUID、MAC 后三字节与磁盘序列号每槽另行随机。'
            >
              <div className='divide-y'>
                <SettingRow
                  label='CPU 型号'
                  desc='host 把宿主 CPU 原样透传，软件模拟下按 max 处理。'
                >
                  <Select
                    value={cfg.cpu_model}
                    onValueChange={(next) => {
                      if (isCpuModel(next)) set({ cpu_model: next })
                    }}
                  >
                    <SelectTrigger className='w-56' aria-label='CPU 型号'>
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {VM_CPU_MODELS.map((id) => (
                        <SelectItem key={id} value={id}>
                          {VM_CPU_MODEL_LABELS[id]}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </SettingRow>
                <SettingRow
                  label='MAC 前缀'
                  desc='三字节十六进制，组播位须为 0。'
                >
                  <div className='space-y-1'>
                    <Input
                      className='w-36 font-mono tabular-nums'
                      placeholder='52:54:00'
                      value={macValue}
                      onChange={(e) => set({ mac_oui: e.target.value })}
                      aria-invalid={!!errors.mac_oui}
                      aria-describedby={
                        errors.mac_oui ? 'specs-mac-error' : undefined
                      }
                      aria-label='MAC 前缀'
                    />
                    <FieldError id='specs-mac-error' text={errors.mac_oui} />
                  </div>
                </SettingRow>
              </div>
              <div className='grid gap-3 pt-1 sm:grid-cols-2'>
                {SMBIOS_FIELDS.map(([key, label]) => (
                  <div key={key} className='space-y-1.5'>
                    <Label htmlFor={`spec-smbios-${key}`}>SMBIOS {label}</Label>
                    <Input
                      id={`spec-smbios-${key}`}
                      value={cfg.smbios[key]}
                      maxLength={64}
                      onChange={(e) =>
                        set({ smbios: { [key]: e.target.value } })
                      }
                    />
                  </div>
                ))}
              </div>
            </Group>

            <Group
              title='软件模拟'
              summary={cfg.allow_tcg ? '允许 TCG' : '关闭'}
            >
              <div className='divide-y'>
                <SettingRow
                  label='允许 TCG'
                  desc='宿主没有 /dev/kvm 时用 QEMU 纯软件跑虚拟机。开机要几分钟，只用于测试。'
                >
                  <Switch
                    checked={cfg.allow_tcg}
                    onCheckedChange={(checked) => set({ allow_tcg: checked })}
                    aria-label='允许 TCG 软件模拟'
                  />
                </SettingRow>
              </div>
              {cfg.allow_tcg ? (
                <p className='text-xs text-[color:var(--status-caution)]'>
                  {TCG_WARNING}
                </p>
              ) : null}
            </Group>
          </div>

          <aside className='space-y-6 lg:sticky lg:top-20'>
            <section className='space-y-2'>
              <h3 className='text-xs font-medium text-muted-foreground'>
                本机宿主
              </h3>
              <div className='flex items-center gap-2'>
                <StatusMark tone={tone} variant='pill' />
              </div>
              <p className='text-xs leading-relaxed text-muted-foreground'>
                {!kvm
                  ? '正在探测 /dev/kvm…'
                  : kvm.ok && kvm.accel === 'kvm'
                    ? '有 /dev/kvm，虚拟机走硬件加速。'
                    : kvm.ok
                      ? '没有 /dev/kvm，已允许 TCG 软件模拟。'
                      : kvm.error || '没有 /dev/kvm，只能创建容器。'}
              </p>
              <p className='text-xs leading-relaxed text-muted-foreground'>
                集群节点在创建时单独预检。
              </p>
            </section>
            <section className='space-y-3 border-t pt-5'>
              <div className='space-y-0.5'>
                <h3 className='text-xs font-medium text-muted-foreground'>
                  客户机读到的硬件
                </h3>
                <p className='text-xs text-muted-foreground'>
                  按当前草稿预览 dmidecode 与网卡。
                </p>
              </div>
              <GuestReadout cfg={{ ...cfg, mac_oui: macValue }} />
            </section>
            <section className='space-y-3 border-t pt-5'>
              <div className='space-y-0.5'>
                <h3 className='text-xs font-medium text-muted-foreground'>
                  新建 / 导入默认预选
                </h3>
                <p className='text-xs text-muted-foreground'>
                  打开新建弹窗或导入流程时自动填入。
                </p>
              </div>
              <SlotDefaultsReadout cfg={cfg} />
            </section>
          </aside>
        </div>
      </QueryGate>
      {dirty ? (
        <SaveBar
          blockedReason={firstError}
          saving={save.isPending}
          onSave={() => save.mutate()}
          onDiscard={() => setDraft(server ? { ...server } : {})}
        />
      ) : null}
    </>
  )
}

function SpecSection({
  title,
  desc,
  children,
}: {
  title: string
  desc: string
  children: ReactNode
}) {
  return (
    <section className='max-w-6xl space-y-3 border-t pt-6'>
      <div className='space-y-0.5'>
        <h2 className='text-sm font-medium'>{title}</h2>
        <p className='text-xs text-muted-foreground'>{desc}</p>
      </div>
      {children}
    </section>
  )
}

/**
 * 规格页（全部已登录成员可见）。管理员：全局默认（routing.vm）+ 共享自定义规格 + 共享真机数据库；
 * 非管理员（user / super）：只有两个共享区，不请求管理员专属的 /api/panel/routing。
 */
export function SpecsPage() {
  const me = useQuery(meQueryOptions())
  const isAdmin = me.data?.role === 'admin'
  return (
    <PageHeader
      title={VIEW_TITLES.specs}
      description={
        isAdmin
          ? '新建与导入槽位的默认平台、形态、系统、环境与硬件，以及全员共享的自定义规格与真机数据库。'
          : '全员共享的自定义规格与真机数据库：任何成员填写或导入后，所有人建槽时都能在「规格来源」里选用。'
      }
    >
      <QueryGate
        loading={me.isLoading}
        error={me.error}
        skeleton={<SectionSkeleton titleWidth='w-24' rows={6} />}
      >
        <div className='space-y-8'>
          {isAdmin ? <AdminDefaults /> : null}
          <SpecSection
            title='自定义规格（全员共享）'
            desc='手动填写一台真机的公开硬件规格。序列号、UUID、MAC 后三字节等由每个槽独立随机派生。'
          >
            <CustomSpecManager />
          </SpecSection>
          <SpecSection
            title='共享真机数据库'
            desc='系统唯一的一份真机库，按 macOS / PC 分类保存脱敏后的模板，所有成员共同维护。'
          >
            <ComputerDatabaseManager />
          </SpecSection>
        </div>
      </QueryGate>
    </PageHeader>
  )
}
