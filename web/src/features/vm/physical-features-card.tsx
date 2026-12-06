import { useState } from 'react'
import type {
  Vm,
  VmComputerProfile,
  VmPhysicalFeatures,
  VmProxySnap,
} from '@/types/panel-vm'
import {
  Check,
  Copy,
  Fingerprint,
  Globe,
  Monitor,
  RotateCcw,
} from 'lucide-react'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { fmtAgo, fmtBytes, fmtExpiresAt } from '@/lib/format'
import { cn } from '@/lib/utils'
import { isCodexVm, isHostRuntimeVm } from '@/lib/vm-kind'
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from '@/components/ui/alert-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import {
  classifyGeoSource,
  formatGeminiGeoLocation,
  formatGeminiPlatform,
  shortFingerprintValue,
} from '@/features/import/gemini-identity-section'
import { Field } from '@/features/vm/detail-section-primitives'

function dash(value: unknown, empty = '未采集') {
  if (value == null) return empty
  const text = String(value).trim()
  return text ? text : empty
}

function Mono({ children }: { children: string }) {
  return <span className='font-mono text-xs'>{children}</span>
}

function Fact({
  label,
  value,
  empty = '未采集',
}: {
  label: string
  value: unknown
  empty?: string
}) {
  const text = dash(value, empty)
  return (
    <Field label={label}>
      {text === empty ? (
        <span className='text-muted-foreground'>{empty}</span>
      ) : (
        <Mono>{text}</Mono>
      )}
    </Field>
  )
}

function osLabel(features: VmPhysicalFeatures) {
  const pretty = dash(features.os_pretty, '')
  const id = dash(features.os_id, '')
  if (pretty && id && pretty !== id) return `${pretty} (${id})`
  return pretty || id || null
}

function memoryLabel(bytes: number | null | undefined) {
  if (bytes == null || !Number.isFinite(Number(bytes))) return null
  return fmtBytes(bytes)
}

function observedLabel(at: string | null | undefined) {
  const abs = fmtExpiresAt(at)
  if (!at || abs === '—') return null
  const ago = fmtAgo(at)
  return ago ? `${abs} · ${ago}` : abs
}

function CopyableCodeValue({
  label,
  value,
  display,
}: {
  label: string
  value?: string | null
  display?: string
}) {
  const [copied, setCopied] = useState(false)
  const full = String(value || '').trim()
  if (!full) {
    return <span className='font-mono text-xs text-muted-foreground'>—</span>
  }
  const shown = display || full
  const handleCopy = async () => {
    if (await copyText(full)) {
      setCopied(true)
      toast.success(`已复制${label}`)
      window.setTimeout(() => setCopied(false), 1600)
    } else {
      toast.error(`复制${label}失败`)
    }
  }
  return (
    <span className='inline-flex max-w-full min-w-0 items-center gap-1'>
      <code title={full} className='truncate font-mono text-xs text-foreground'>
        {shown}
      </code>
      <button
        type='button'
        aria-label={`复制${label}`}
        title={`复制完整${label}`}
        onClick={handleCopy}
        className='inline-flex size-5 shrink-0 cursor-pointer items-center justify-center rounded text-muted-foreground transition-colors hover:bg-muted hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring'
      >
        {copied ? (
          <Check className='size-3 text-emerald-600 dark:text-emerald-400' />
        ) : (
          <Copy className='size-3' />
        )}
      </button>
    </span>
  )
}

function formatCodexOsRelease(profile: VmComputerProfile | null | undefined) {
  const device = profile?.device
  const rel = device?.os_release
  const id = String(rel?.id || device?.os_id || '').trim()
  const ver = String(rel?.version_id || device?.os_version || '').trim()
  if (id && ver) return `${id} ${ver}`
  return String(device?.os_name || id || ver || '').trim() || null
}

function CodexPhysicalFeaturesCard({
  vm,
  proxy,
  resetting = false,
  onResetFingerprint,
}: {
  vm: Vm
  proxy?: VmProxySnap | null
  resetting?: boolean
  onResetFingerprint?: () => void
}) {
  const [resetDialogOpen, setResetDialogOpen] = useState(false)
  const profile = vm.computer_profile ?? null
  const device = profile?.device ?? null
  const egress = profile?.egress ?? null
  const geo = egress?.geo ?? null
  const geoSource =
    classifyGeoSource(geo?.source) ??
    (geo && (geo.city || geo.region || geo.country || geo.iso3166)
      ? ({ kind: 'measured', label: '实测' } as const)
      : null)
  const requestIp = String(egress?.request_ip_address || '').trim()
  const boundIp = String(egress?.bound_ip || '').trim()
  const proxyIp = String(proxy?.geo?.ip || vm.proxy?.geo?.ip || '').trim()
  const primaryIp = requestIp || boundIp || proxyIp || null
  const secondaryBoundIp = boundIp && boundIp !== primaryIp ? boundIp : null
  const geoLocation = formatGeminiGeoLocation(geo)
  const timezone =
    String(geo?.timezone || device?.timezone || vm.timezone || '').trim() || '—'
  const locale = String(device?.locale || geo?.locale || '').trim()
  const platformLabel = formatGeminiPlatform(profile?.platform || 'linux')
  const machineArch = String(device?.machine || 'x86_64').trim()
  const osReleaseLabel = formatCodexOsRelease(profile)
  const installationId =
    device?.installation_id ||
    (typeof vm.device_id === 'string' ? vm.device_id : null)
  const hasDeviceSummary = Boolean(
    device?.hostname ||
    device?.mac_address ||
    device?.installation_id ||
    device?.machine_id ||
    device?.hardware_identifier ||
    device?.device_fingerprint ||
    device?.source_profile ||
    osReleaseLabel
  )
  const hostMode = isHostRuntimeVm(vm)

  return (
    <Card>
      <CardHeader className='flex flex-row flex-wrap items-center justify-between gap-2 space-y-0 pb-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <CardTitle className='inline-flex items-center gap-1.5 text-sm'>
            <Fingerprint className='size-4 text-muted-foreground' />
            物理机特征
          </CardTitle>
          <Badge variant='outline' className='gap-1 font-normal'>
            <Monitor className='size-3' />
            {platformLabel} · {machineArch}
            {typeof profile?.fingerprint_rev === 'number'
              ? ` · v${profile.fingerprint_rev}`
              : ''}
          </Badge>
          {hostMode ? (
            <Badge
              variant='outline'
              className='border-emerald-500/40 bg-emerald-500/10 font-normal text-emerald-700 dark:text-emerald-300'
            >
              宿主机 Rust 内核
            </Badge>
          ) : null}
        </div>
        {onResetFingerprint ? (
          <AlertDialog open={resetDialogOpen} onOpenChange={setResetDialogOpen}>
            <AlertDialogTrigger asChild>
              <Button
                type='button'
                size='sm'
                variant='outline'
                className='h-7 gap-1 px-2.5 text-xs'
                loading={resetting}
                disabled={resetting}
              >
                <RotateCcw className='size-3' />
                重置硬件指纹
              </Button>
            </AlertDialogTrigger>
            <AlertDialogContent>
              <AlertDialogHeader>
                <AlertDialogTitle>确认重置硬件指纹？</AlertDialogTitle>
                <AlertDialogDescription>
                  将为 Codex 槽位「{vm.name || vm.id}」重新生成一套全新的原生{' '}
                  {platformLabel} ({machineArch}) 电脑特征（hostname、MAC
                  地址、系统发行版与硬件标识）及新的
                  installation_id，并同步到宿主机 Codex 内核；已绑定的 OAuth
                  凭证、出口代理与统计保持不变。
                </AlertDialogDescription>
              </AlertDialogHeader>
              <AlertDialogFooter>
                <AlertDialogCancel disabled={resetting}>取消</AlertDialogCancel>
                <AlertDialogAction
                  disabled={resetting}
                  onClick={(event) => {
                    event.preventDefault()
                    setResetDialogOpen(false)
                    onResetFingerprint()
                  }}
                >
                  {resetting ? '重置中…' : '确认重置'}
                </AlertDialogAction>
              </AlertDialogFooter>
            </AlertDialogContent>
          </AlertDialog>
        ) : null}
      </CardHeader>
      <CardContent className='space-y-3 pt-1'>
        <div className='grid gap-2.5 sm:grid-cols-3'>
          <div className='rounded-md border bg-muted/15 px-3 py-2'>
            <div className='flex items-center gap-1 text-[11px] text-muted-foreground'>
              <Globe className='size-3' />
              出口 IP
            </div>
            <div className='mt-1'>
              <CopyableCodeValue label='出口 IP' value={primaryIp} />
            </div>
            {secondaryBoundIp ? (
              <div className='mt-0.5 font-mono text-[11px] text-muted-foreground'>
                初始绑定 {secondaryBoundIp}
              </div>
            ) : null}
          </div>
          <div className='rounded-md border bg-muted/15 px-3 py-2'>
            <div className='flex items-center justify-between gap-1.5 text-[11px] text-muted-foreground'>
              <span>地理地址</span>
              {geoSource ? (
                <Badge
                  variant={
                    geoSource.kind === 'fallback' ? 'secondary' : 'outline'
                  }
                  className={cn(
                    'h-4 px-1.5 text-[10px]',
                    geoSource.kind === 'measured' &&
                      'border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                  )}
                >
                  {geoSource.label}
                </Badge>
              ) : null}
            </div>
            <div
              className='mt-1 truncate text-xs font-medium text-foreground'
              title={geoLocation}
            >
              {geoLocation}
            </div>
          </div>
          <div className='rounded-md border bg-muted/15 px-3 py-2'>
            <div className='text-[11px] text-muted-foreground'>时区 / 语言</div>
            <div
              className='mt-1 truncate font-mono text-xs text-foreground'
              title={locale ? `${timezone} · ${locale}` : timezone}
            >
              {timezone}
            </div>
            {locale ? (
              <div className='mt-0.5 font-mono text-[11px] text-muted-foreground'>
                {locale}
              </div>
            ) : null}
          </div>
        </div>

        {hasDeviceSummary ? (
          <div className='space-y-2 rounded-md border bg-muted/15 px-3 py-2.5'>
            <div className='grid gap-x-4 gap-y-2 text-xs sm:grid-cols-2 lg:grid-cols-3'>
              <div className='min-w-0'>
                <div className='text-[11px] text-muted-foreground'>主机名</div>
                <div className='mt-0.5'>
                  <CopyableCodeValue label='主机名' value={device?.hostname} />
                </div>
              </div>
              <div className='min-w-0'>
                <div className='text-[11px] text-muted-foreground'>
                  系统发行版
                </div>
                <div className='mt-0.5 font-mono text-xs text-foreground'>
                  {osReleaseLabel || '—'}
                </div>
              </div>
              <div className='min-w-0'>
                <div className='text-[11px] text-muted-foreground'>
                  架构 / 终端
                </div>
                <div className='mt-0.5 font-mono text-xs text-foreground'>
                  {device?.term
                    ? `${machineArch} · ${device.term}`
                    : machineArch}
                </div>
              </div>
              <div className='min-w-0'>
                <div className='text-[11px] text-muted-foreground'>
                  MAC 地址
                </div>
                <div className='mt-0.5'>
                  <CopyableCodeValue
                    label='MAC 地址'
                    value={device?.mac_address}
                  />
                </div>
              </div>
              <div className='min-w-0'>
                <div className='text-[11px] text-muted-foreground'>
                  Installation ID
                </div>
                <div className='mt-0.5'>
                  <CopyableCodeValue
                    label='Installation ID'
                    value={installationId}
                    display={shortFingerprintValue(installationId)}
                  />
                </div>
              </div>
              <div className='min-w-0'>
                <div className='text-[11px] text-muted-foreground'>
                  Machine ID
                </div>
                <div className='mt-0.5'>
                  <CopyableCodeValue
                    label='Machine ID'
                    value={device?.machine_id}
                    display={shortFingerprintValue(device?.machine_id)}
                  />
                </div>
              </div>
            </div>
            {device?.hardware_identifier ||
            device?.device_fingerprint ||
            device?.source_profile ? (
              <div className='flex flex-wrap items-center gap-x-4 gap-y-1 border-t pt-2 text-[11px] text-muted-foreground'>
                {device?.source_profile ? (
                  <span>
                    机型画像：
                    <span className='font-mono text-foreground'>
                      {device.source_profile}
                    </span>
                  </span>
                ) : null}
                {device?.hardware_identifier ? (
                  <span className='inline-flex items-center gap-1'>
                    <span>硬件标识：</span>
                    <CopyableCodeValue
                      label='硬件标识'
                      value={device.hardware_identifier}
                      display={shortFingerprintValue(
                        device.hardware_identifier
                      )}
                    />
                  </span>
                ) : null}
                {device?.device_fingerprint ? (
                  <span className='inline-flex items-center gap-1'>
                    <span>设备指纹：</span>
                    <CopyableCodeValue
                      label='设备指纹'
                      value={device.device_fingerprint}
                      display={shortFingerprintValue(device.device_fingerprint)}
                    />
                  </span>
                ) : null}
              </div>
            ) : null}
          </div>
        ) : (
          <p className='rounded-md border border-dashed px-3 py-2 text-xs text-muted-foreground'>
            尚未生成原生 Linux
            物理机特征档案；启动宿主机内核、迁移至宿主机或点击「重置硬件指纹」后自动生成。
          </p>
        )}
      </CardContent>
    </Card>
  )
}

export function VmPhysicalFeaturesCard({
  vm,
  proxy,
  collecting = false,
  resetting = false,
  onCollect,
  onResetFingerprint,
}: {
  vm: Vm
  proxy?: VmProxySnap | null
  collecting?: boolean
  resetting?: boolean
  onCollect: () => void
  onResetFingerprint?: () => void
}) {
  if (isCodexVm(vm)) {
    return (
      <CodexPhysicalFeaturesCard
        vm={vm}
        proxy={proxy}
        resetting={resetting}
        onResetFingerprint={onResetFingerprint}
      />
    )
  }

  const features = vm.physical_features || {}
  const dmi = features.dmi || {}
  return (
    <Card>
      <CardHeader className='flex flex-row items-center justify-between space-y-0 pb-2'>
        <CardTitle className='text-sm'>物理特征</CardTitle>
        <Button
          size='sm'
          variant='outline'
          className='h-7'
          loading={collecting}
          onClick={onCollect}
        >
          采集
        </Button>
      </CardHeader>
      <CardContent className='divide-y pt-0'>
        <Fact
          label='形态'
          value={features.runtime_type || vm.runtime_type}
          empty='—'
        />
        <Fact label='采集时间' value={observedLabel(features.observed_at)} />
        <Fact label='主机名' value={features.hostname} />
        <Fact label='系统' value={osLabel(features)} />
        <Fact label='内核' value={features.kernel_release} />
        <Fact label='架构' value={features.arch} />
        <Fact label='CPU' value={features.cpu_model} />
        <Fact label='核数' value={features.cpu_cores} />
        <Fact label='内存' value={memoryLabel(features.memory_bytes)} />
        <Fact label='磁盘' value={features.root_disk} />
        <Fact label='MAC' value={features.mac} />
        <Fact label='厂商' value={dmi.manufacturer} />
        <Fact label='产品' value={dmi.product} />
        <Fact label='版本' value={dmi.version} />
        <Fact label='系列' value={dmi.family} />
        <Fact label='序列号' value={dmi.serial} />
        <Fact label='UUID' value={dmi.uuid} />
        <Fact label='Shell' value={features.shell} />
        <Fact label='包管理' value={features.package_managers} />
        <Fact label='工具链' value={features.runtimes} />
        <Fact label='时区' value={features.timezone} />
        <Fact label='区域' value={features.locale} />
        <Field label='machine-id'>
          {features.machine_id_present ? (
            <Mono>有</Mono>
          ) : (
            <span className='text-muted-foreground'>
              {features.observed_at ? '无' : '未采集'}
            </span>
          )}
        </Field>
      </CardContent>
    </Card>
  )
}
