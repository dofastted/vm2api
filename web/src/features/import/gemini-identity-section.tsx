import { useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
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
import { cn } from '@/lib/utils'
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
import type {
  GeminiComputerGeo,
  GeminiComputerProfile,
  GeminiEnvironment,
} from './gemini-environments'
import {
  GEMINI_INVENTORY_KEY,
  type GeminiProxy,
  type GeminiTelemetryOverride,
  patchGeminiEnvironmentTelemetry,
  resetGeminiEnvironmentFingerprint,
  syncGeminiEnvironment,
  unwrapGeminiEnvironment,
  useGeminiMutation,
} from './gemini-operations'

export type GeoSourceBadge = {
  kind: 'measured' | 'fallback' | 'explicit'
  label: string
}

export function formatGeminiPlatform(platform?: string | null): string {
  const normalized = String(platform || '')
    .trim()
    .toLowerCase()
  if (!normalized || normalized === 'windows' || normalized === 'win32') {
    return 'Windows'
  }
  if (normalized === 'darwin' || normalized === 'macos') return 'macOS'
  if (normalized === 'linux') return 'Linux'
  return String(platform).trim()
}

export function classifyGeoSource(
  source?: string | null
): GeoSourceBadge | null {
  const normalized = String(source || '')
    .trim()
    .toLowerCase()
  if (!normalized) return null
  if (normalized.includes('fallback') || normalized === 'default') {
    return { kind: 'fallback', label: '兜底' }
  }
  if (normalized === 'explicit' || normalized === 'manual') {
    return { kind: 'explicit', label: '指定' }
  }
  return { kind: 'measured', label: '实测' }
}

export function formatGeminiGeoLocation(
  geo?: GeminiComputerGeo | null
): string {
  if (!geo) return '—'
  const city = String(geo.city || '').trim()
  const region = String(geo.region || '').trim()
  const iso = String(geo.iso3166 || '').trim()
  const country = String(geo.country || '').trim()

  const locality: string[] = []
  if (city) locality.push(city)
  if (region && region.toLowerCase() !== city.toLowerCase()) {
    locality.push(region)
  }

  const tail = iso || country
  const parts: string[] = []
  if (locality.length) parts.push(locality.join(', '))
  if (tail) {
    const tailLower = tail.toLowerCase()
    const alreadyIncluded = locality.some(
      (item) => item.toLowerCase() === tailLower
    )
    if (!alreadyIncluded) parts.push(tail)
  }

  return parts.join(' · ') || '—'
}

export function shortFingerprintValue(
  value?: string | null,
  head = 8,
  tail = 4
): string {
  const raw = String(value || '').trim()
  if (!raw) return '—'
  if (raw.length <= head + tail + 1) return raw
  return `${raw.slice(0, head)}…${raw.slice(-tail)}`
}

export function resolveTelemetryOverride(
  value?: boolean | null
): GeminiTelemetryOverride {
  if (value === true) return true
  if (value === false) return false
  return null
}

export function resolveEffectiveTelemetry(
  environment: Pick<
    GeminiEnvironment,
    'telemetry_enabled' | 'effective_telemetry_enabled'
  >,
  globalEnabled = true
): boolean {
  if (typeof environment.effective_telemetry_enabled === 'boolean') {
    return environment.effective_telemetry_enabled
  }
  if (typeof environment.telemetry_enabled === 'boolean') {
    return environment.telemetry_enabled
  }
  return globalEnabled
}

const TELEMETRY_OPTIONS: readonly {
  value: GeminiTelemetryOverride
  key: 'inherit' | 'on' | 'off'
  label: string
}[] = [
  { value: null, key: 'inherit', label: '跟随全局' },
  { value: true, key: 'on', label: '开启' },
  { value: false, key: 'off', label: '关闭' },
]

export function GeminiTelemetryTriState({
  value,
  onChange,
  disabled = false,
  ariaLabel = 'Clearcut 遥测策略',
  globalEnabled,
}: {
  value: GeminiTelemetryOverride
  onChange: (next: GeminiTelemetryOverride) => void
  disabled?: boolean
  ariaLabel?: string
  globalEnabled?: boolean
}) {
  return (
    <div
      role='radiogroup'
      aria-label={ariaLabel}
      className='inline-flex flex-wrap items-center gap-1'
    >
      {TELEMETRY_OPTIONS.map((option) => {
        const selected = value === option.value
        const displayLabel =
          option.value === null && typeof globalEnabled === 'boolean'
            ? `跟随全局（${globalEnabled ? '开启' : '关闭'}）`
            : option.label
        return (
          <button
            key={option.key}
            type='button'
            role='radio'
            aria-checked={selected}
            disabled={disabled}
            onClick={() => {
              if (!selected) onChange(option.value)
            }}
            className={cn(
              'h-7 cursor-pointer rounded-md border px-2.5 text-xs font-medium transition-colors outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50',
              selected
                ? 'border-primary bg-primary text-primary-foreground'
                : 'border-border bg-background text-muted-foreground hover:bg-muted'
            )}
          >
            {displayLabel}
          </button>
        )
      })}
    </div>
  )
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

function resolveEgressSummary(
  profile: GeminiComputerProfile | null | undefined,
  proxy?: GeminiProxy | null
) {
  const requestIp = String(profile?.egress?.request_ip_address || '').trim()
  const boundIp = String(profile?.egress?.bound_ip || '').trim()
  const proxyIp = String(proxy?.geo?.ip || '').trim()
  const primaryIp = requestIp || boundIp || proxyIp || null
  const secondaryBoundIp = boundIp && boundIp !== primaryIp ? boundIp : null
  const geo = profile?.egress?.geo ?? null
  const geoSource =
    classifyGeoSource(geo?.source) ??
    (geo && (geo.city || geo.region || geo.country || geo.iso3166)
      ? ({ kind: 'measured', label: '实测' } as const)
      : null)
  return {
    primaryIp,
    secondaryBoundIp,
    geoLocation: formatGeminiGeoLocation(geo),
    geoSource,
    timezone:
      String(geo?.timezone || profile?.device?.timezone || '').trim() || '—',
  }
}

export function GeminiIdentitySection({
  environment,
  proxy,
  busy,
  globalTelemetryEnabled = true,
}: {
  environment: GeminiEnvironment
  proxy?: GeminiProxy | null
  busy: boolean
  globalTelemetryEnabled?: boolean
}) {
  const client = useQueryClient()
  const [resetDialogOpen, setResetDialogOpen] = useState(false)

  const override = resolveTelemetryOverride(environment.telemetry_enabled)
  const effectiveTelemetry = resolveEffectiveTelemetry(
    environment,
    globalTelemetryEnabled
  )

  const updateTelemetry = useGeminiMutation({
    mutationFn: (next: GeminiTelemetryOverride) =>
      patchGeminiEnvironmentTelemetry(environment.id, next),
    onSuccess: async (payload, next) => {
      const updated = unwrapGeminiEnvironment(payload)
      if (updated) {
        await syncGeminiEnvironment(client, updated)
      } else {
        await client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      }
      const modeText =
        next === null ? '跟随全局' : next ? '强制开启' : '强制关闭'
      toast.success(`已更新单账号 Clearcut 遥测：${modeText}`)
    },
    onError: (err: Error) =>
      toast.error(err.message || '更新单账号 Clearcut 遥测失败'),
  })

  const resetFingerprint = useGeminiMutation({
    mutationFn: () => resetGeminiEnvironmentFingerprint(environment.id),
    onSuccess: async (payload) => {
      const updated = unwrapGeminiEnvironment(payload)
      if (updated) {
        await syncGeminiEnvironment(client, updated)
      } else {
        await client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY })
      }
      setResetDialogOpen(false)
      toast.success('已重置硬件指纹并同步宿主环境')
    },
    onError: (err: Error) => toast.error(err.message || '重置硬件指纹失败'),
  })

  const profile = environment.computer_profile ?? null
  const device = profile?.device ?? null
  const egress = resolveEgressSummary(profile, proxy)
  const platformLabel = formatGeminiPlatform(profile?.platform)
  const hasDeviceSummary = Boolean(
    device?.hostname ||
    device?.mac_address ||
    device?.installation_id ||
    device?.hardware_identifier ||
    device?.device_fingerprint ||
    device?.source_profile
  )
  const controlsDisabled =
    busy || updateTelemetry.isPending || resetFingerprint.isPending

  return (
    <section
      className='space-y-3 border-b pb-4'
      aria-label='设备指纹与 Clearcut 遥测'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <h3 className='inline-flex items-center gap-1.5 text-base font-semibold'>
            <Fingerprint className='size-4 text-muted-foreground' />
            设备指纹与 Clearcut 遥测
          </h3>
          <Badge variant='outline' className='gap-1 font-normal'>
            <Monitor className='size-3' />
            {platformLabel}
            {typeof profile?.fingerprint_rev === 'number'
              ? ` · v${profile.fingerprint_rev}`
              : ''}
          </Badge>
          <Badge variant={effectiveTelemetry ? 'default' : 'secondary'}>
            {effectiveTelemetry ? '遥测生效：开启' : '遥测生效：关闭'}
          </Badge>
        </div>
        <AlertDialog open={resetDialogOpen} onOpenChange={setResetDialogOpen}>
          <AlertDialogTrigger asChild>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 gap-1 px-2.5 text-xs'
              disabled={controlsDisabled}
            >
              <RotateCcw className='size-3' />
              重置硬件指纹
            </Button>
          </AlertDialogTrigger>
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>确认重置硬件指纹？</AlertDialogTitle>
              <AlertDialogDescription>
                将为账号「{environment.name || environment.id}
                」重新生成一套全新的原生 {platformLabel} 电脑特征（hostname、MAC
                地址、硬件标识）与新的{' '}
                installation_id，并重载宿主实例；绑定的出口代理与地理配置保持不变。
              </AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel disabled={resetFingerprint.isPending}>
                取消
              </AlertDialogCancel>
              <AlertDialogAction
                disabled={resetFingerprint.isPending}
                onClick={(event) => {
                  event.preventDefault()
                  resetFingerprint.mutate(undefined)
                }}
              >
                {resetFingerprint.isPending ? '重置中…' : '确认重置'}
              </AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      </div>

      <div className='flex flex-wrap items-center justify-between gap-2 rounded-md border bg-muted/20 px-3 py-2.5'>
        <div className='space-y-0.5'>
          <div className='text-sm font-medium'>单账号 Clearcut 遥测</div>
          <p className='text-xs text-muted-foreground'>
            当前生效：
            <span className='font-medium text-foreground'>
              {effectiveTelemetry ? '开启' : '关闭'}
            </span>
            （{override === null ? '继承全局配置' : '单账号覆写'}）
          </p>
        </div>
        <GeminiTelemetryTriState
          value={override}
          onChange={(next) => updateTelemetry.mutate(next)}
          disabled={controlsDisabled}
          ariaLabel='单账号 Clearcut 遥测'
          globalEnabled={globalTelemetryEnabled}
        />
      </div>

      <div className='grid gap-2.5 sm:grid-cols-3'>
        <div className='rounded-md border bg-muted/15 px-3 py-2'>
          <div className='flex items-center gap-1 text-[11px] text-muted-foreground'>
            <Globe className='size-3' />
            出口 IP
          </div>
          <div className='mt-1'>
            <CopyableCodeValue label='出口 IP' value={egress.primaryIp} />
          </div>
          {egress.secondaryBoundIp ? (
            <div className='mt-0.5 font-mono text-[11px] text-muted-foreground'>
              绑定 {egress.secondaryBoundIp}
            </div>
          ) : null}
        </div>
        <div className='rounded-md border bg-muted/15 px-3 py-2'>
          <div className='flex items-center justify-between gap-1.5 text-[11px] text-muted-foreground'>
            <span>地理地址</span>
            {egress.geoSource ? (
              <Badge
                variant={
                  egress.geoSource.kind === 'fallback' ? 'secondary' : 'outline'
                }
                className={cn(
                  'h-4 px-1.5 text-[10px]',
                  egress.geoSource.kind === 'measured' &&
                    'border-emerald-500/40 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300'
                )}
              >
                {egress.geoSource.label}
              </Badge>
            ) : null}
          </div>
          <div
            className='mt-1 truncate text-xs font-medium text-foreground'
            title={egress.geoLocation}
          >
            {egress.geoLocation}
          </div>
        </div>
        <div className='rounded-md border bg-muted/15 px-3 py-2'>
          <div className='text-[11px] text-muted-foreground'>时区</div>
          <div
            className='mt-1 truncate font-mono text-xs text-foreground'
            title={egress.timezone}
          >
            {egress.timezone}
          </div>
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
              <div className='text-[11px] text-muted-foreground'>MAC 地址</div>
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
                  value={device?.installation_id}
                  display={shortFingerprintValue(device?.installation_id)}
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
                    display={shortFingerprintValue(device.hardware_identifier)}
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
          尚未生成原生 Windows
          电脑指纹摘要；刷新账号或点击「重置硬件指纹」后自动生成。
        </p>
      )}
    </section>
  )
}
