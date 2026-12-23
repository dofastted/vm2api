import { useEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import {
  Check,
  CheckCircle2,
  Copy,
  Download,
  ExternalLink,
  HardDriveDownload,
  Loader2,
  Lock,
  Package,
  RefreshCw,
} from 'lucide-react'
import { api, isApiError } from '@/lib/api'
import { apiBase, sessionToken } from '@/lib/session'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { geminiInventoryOptions } from '@/features/import/gemini-operations'
import {
  compareGeminiVersions,
  GEMINI_INSTALL_COMMAND,
  geminiMaintenanceErrorMessage,
  geminiPhaseLabels,
  geminiReleaseVersionLabel,
  maintenanceQueryOptions,
  startMaintenance,
  type MaintenanceRequest,
} from '@/features/settings/gemini-maintenance'

export type ArtifactProduct = 'crag' | 'craggemini'

export const ARTIFACT_ACCESS_QUERY_KEY = ['panel', 'artifact-access'] as const
export const artifactCatalogQueryKey = (product: ArtifactProduct) =>
  ['panel', 'artifact-catalog', product] as const

export const CRAG_ASSETS = [
  'crag-v2-licensed-amd64.tar.gz',
  'manifest.json',
] as const

export const CRAGGEMINI_ASSETS = [
  'craggemini',
  'craggemini.payload.enc',
  'libagy_bridge.so',
  'crag-license-public.pem',
  'manifest.json',
] as const

type Access = {
  crag_asset?: string
  products: Record<
    ArtifactProduct,
    { download_available: boolean; code?: string }
  >
}

export type ArtifactCatalogRelease = {
  tag: string
  version: string
  channel: string
  assets: Record<string, { size: number; sha256: string }>
}

type CatalogResponse = {
  product: ArtifactProduct
  arch: string
  broker_url?: string
  releases: ArtifactCatalogRelease[]
}

type TemporaryLink = {
  url: string
  expires_at: string
  tag?: string
  asset?: string
  size?: number
  sha256?: string
}

type PackageDownloadResult = {
  tag: string
  version: string
  filename: string
  size: number
}

function formatBytes(size?: number) {
  if (!size || size <= 0) return ''
  if (size >= 1024 * 1024) return `${(size / (1024 * 1024)).toFixed(2)} MiB`
  if (size >= 1024) return `${(size / 1024).toFixed(1)} KiB`
  return `${size} B`
}

function totalReleaseBytes(release: ArtifactCatalogRelease | null): number {
  if (!release?.assets) return 0
  return Object.values(release.assets).reduce(
    (sum, item) => sum + (item?.size > 0 ? item.size : 0),
    0
  )
}

function triggerBrowserDownload(href: string, filename: string) {
  if (typeof document === 'undefined') return
  const anchor = document.createElement('a')
  anchor.href = href
  anchor.download = filename
  anchor.rel = 'noreferrer'
  anchor.style.display = 'none'
  document.body.appendChild(anchor)
  anchor.click()
  anchor.remove()
}

export function useArtifactAccess(enabled = true) {
  return useQuery({
    queryKey: ARTIFACT_ACCESS_QUERY_KEY,
    queryFn: () => api<Access>('/api/panel/artifacts'),
    enabled,
    staleTime: 30_000,
    refetchInterval: enabled ? 30_000 : false,
    retry: false,
  })
}

export function useArtifactCatalog(product: ArtifactProduct, enabled = true) {
  return useQuery({
    queryKey: artifactCatalogQueryKey(product),
    queryFn: () =>
      api<CatalogResponse>(
        `/api/panel/artifacts/catalog?product=${encodeURIComponent(product)}`
      ),
    enabled,
    staleTime: 30_000,
    retry: false,
  })
}

export function ArtifactDownload({
  product,
  tag,
  enabled = true,
  showVersionPicker = false,
  hideSubscribeLink = false,
  showSystemInstall = true,
  variant = 'inline',
  refreshSignal,
}: {
  product: ArtifactProduct
  tag?: string | null
  enabled?: boolean
  showVersionPicker?: boolean
  hideSubscribeLink?: boolean
  showSystemInstall?: boolean
  variant?: 'inline' | 'card'
  refreshSignal?: string | number | boolean | null
}) {
  const qc = useQueryClient()
  const access = useArtifactAccess(enabled)
  const allowed = access.data?.products?.[product]?.download_available === true
  const needCatalog = enabled && allowed && (showVersionPicker || !tag)
  const catalog = useArtifactCatalog(product, needCatalog)
  const cragAsset =
    access.data?.crag_asset === 'crag-v2-licensed-arm64.tar.gz' ||
    (product === 'crag' && catalog.data?.arch === 'linux-arm64')
      ? 'crag-v2-licensed-arm64.tar.gz'
      : CRAG_ASSETS[0]
  const isGemini = product === 'craggemini'
  const maintenanceEnabled = enabled && isGemini && allowed && showSystemInstall
  const maintenance = useQuery({
    ...maintenanceQueryOptions,
    enabled: maintenanceEnabled,
  })
  const releases = useMemo(
    () => catalog.data?.releases ?? [],
    [catalog.data?.releases]
  )

  const productLabel = product === 'crag' ? 'CRAG' : 'CRAGGemini'
  const [pickedTag, setPickedTag] = useState('')
  const [singleLink, setSingleLink] = useState<
    (TemporaryLink & { tag: string; asset: string }) | null
  >(null)
  const [packageResult, setPackageResult] =
    useState<PackageDownloadResult | null>(null)
  const [pendingMode, setPendingMode] = useState<
    'install' | 'package' | 'single' | null
  >(null)
  const [copiedText, setCopiedText] = useState<string | null>(null)
  const [error, setError] = useState('')
  const live = useRef(false)
  const trackedJobId = useRef<string | null>(null)

  useEffect(() => {
    live.current = true
    return () => {
      live.current = false
    }
  }, [])

  useEffect(() => {
    if (!enabled || refreshSignal === undefined) return
    void qc.invalidateQueries({ queryKey: ARTIFACT_ACCESS_QUERY_KEY })
    void qc.invalidateQueries({ queryKey: artifactCatalogQueryKey(product) })
  }, [enabled, product, qc, refreshSignal])

  const effectiveTag = useMemo(() => {
    if (showVersionPicker) {
      if (pickedTag && releases.some((item) => item.tag === pickedTag)) {
        return pickedTag
      }
      if (tag && releases.some((item) => item.tag === tag)) {
        return tag
      }
      return releases[0]?.tag || tag || ''
    }
    return tag || releases[0]?.tag || ''
  }, [pickedTag, releases, showVersionPicker, tag])

  const selectedRelease = useMemo(
    () => releases.find((item) => item.tag === effectiveTag) ?? null,
    [effectiveTag, releases]
  )

  const snapshot =
    maintenance.data?.available === true ? maintenance.data : undefined
  const unavailable =
    maintenance.data?.available === false ? maintenance.data : undefined
  const hostJob = snapshot?.job ?? null
  const jobRunning = hostJob?.status === 'running'
  const hasInstalledPayload = Boolean(
    snapshot?.payload?.version &&
    ['installed', 'awaiting_redemption'].includes(snapshot.payload.state)
  )
  const installedVersion = snapshot?.payload?.version ?? null
  const selectedVersion =
    selectedRelease?.version ||
    (effectiveTag ? geminiReleaseVersionLabel(effectiveTag) : '')
  const versionOrder =
    hasInstalledPayload && installedVersion && selectedVersion
      ? compareGeminiVersions(installedVersion, selectedVersion)
      : null
  const isDowngrade = versionOrder !== null && versionOrder > 0
  const isSameVersion = versionOrder === 0

  useEffect(() => {
    if (
      !hostJob?.id ||
      (hostJob.status !== 'completed' && hostJob.status !== 'failed')
    )
      return
    if (trackedJobId.current !== hostJob.id) return
    void qc.invalidateQueries({ queryKey: geminiInventoryOptions().queryKey })
    void qc.invalidateQueries({ queryKey: ARTIFACT_ACCESS_QUERY_KEY })
  }, [hostJob?.id, hostJob?.status, qc])

  useEffect(() => {
    const expiryIso = singleLink?.expires_at
    if (!expiryIso) return
    const ms = Math.max(0, Date.parse(expiryIso) - Date.now())
    const timer = setTimeout(() => {
      setSingleLink(null)
    }, ms)
    return () => clearTimeout(timer)
  }, [singleLink])

  const visibleSingle =
    allowed &&
    singleLink &&
    singleLink.tag === effectiveTag &&
    Date.parse(singleLink.expires_at) > Date.now()
      ? singleLink
      : null

  const visiblePackage =
    allowed && packageResult && packageResult.tag === effectiveTag
      ? packageResult
      : null

  async function copyText(text: string) {
    try {
      await navigator.clipboard.writeText(text)
      if (live.current) {
        setCopiedText(text)
        setTimeout(() => {
          if (live.current) setCopiedText((cur) => (cur === text ? null : cur))
        }, 2000)
      }
    } catch {
      if (live.current) setError('无法访问剪贴板，请手动复制。')
    }
  }

  async function installToSystem() {
    if (
      !allowed ||
      !isGemini ||
      !effectiveTag ||
      !snapshot ||
      isDowngrade ||
      jobRunning ||
      pendingMode
    )
      return
    setPendingMode('install')
    setError('')
    const request: MaintenanceRequest = !hasInstalledPayload
      ? { action: 'install', release_id: effectiveTag }
      : isSameVersion
        ? { action: 'repair' }
        : { action: 'update_native', release_id: effectiveTag }
    try {
      const next = await startMaintenance(request)
      if (next.job?.id) trackedJobId.current = next.job.id
      qc.setQueryData(maintenanceQueryOptions.queryKey, next)
    } catch (err) {
      if (live.current) {
        const code = isApiError(err) ? err.code : undefined
        setError(
          geminiMaintenanceErrorMessage(
            code || (err instanceof Error ? err.message : '')
          )
        )
      }
    } finally {
      if (live.current) setPendingMode(null)
    }
  }

  async function downloadGeminiPackage() {
    if (!allowed || !isGemini || !effectiveTag || pendingMode) return
    setPendingMode('package')
    setError('')
    setPackageResult(null)
    try {
      const headers: Record<string, string> = {
        'Content-Type': 'application/json',
      }
      const token = sessionToken()
      if (token) headers.Authorization = `Bearer ${token}`
      const res = await fetch(`${apiBase()}/api/panel/artifacts/package`, {
        method: 'POST',
        credentials: 'same-origin',
        headers,
        body: JSON.stringify({ product: 'craggemini', tag: effectiveTag }),
      })
      if (!res.ok) {
        let code = ''
        try {
          const body = (await res.json()) as {
            error?: { code?: string }
          }
          code = body?.error?.code || ''
        } catch {
          // ignore non-json error bodies
        }
        throw new Error(code || `http_${res.status}`)
      }
      const blob = await res.blob()
      const version =
        res.headers.get('X-Artifact-Version') ||
        selectedVersion ||
        geminiReleaseVersionLabel(effectiveTag)
      const filename = `craggemini-${version}-linux-amd64.tar.gz`
      const objectUrl = URL.createObjectURL(blob)
      try {
        triggerBrowserDownload(objectUrl, filename)
      } finally {
        setTimeout(() => URL.revokeObjectURL(objectUrl), 60_000)
      }
      if (live.current) {
        setPackageResult({
          tag: effectiveTag,
          version,
          filename,
          size: blob.size,
        })
      }
    } catch (err) {
      if (live.current) {
        const msg = err instanceof Error ? err.message : ''
        setError(
          msg.includes('purchase_required') || msg === 'artifact_forbidden'
            ? '宿主机订阅未生效或已过期，请确认订阅状态后重试。'
            : msg === 'artifact_integrity_failed'
              ? '云端安装包签名或摘要校验未通过，已中止下载。'
              : '下载 CRAGGemini 完整安装包失败，请确认宿主机订阅与网络后重试。'
        )
      }
    } finally {
      if (live.current) setPendingMode(null)
    }
  }

  async function downloadCragDirect() {
    if (!allowed || isGemini || !effectiveTag || pendingMode) return
    const asset = cragAsset
    setPendingMode('single')
    setError('')
    setSingleLink(null)
    try {
      const result = await api<TemporaryLink>('/api/panel/artifacts/link', {
        method: 'POST',
        body: JSON.stringify({
          product: 'crag',
          tag: effectiveTag,
          asset,
          ttl_seconds: 300,
        }),
      })
      triggerBrowserDownload(result.url, asset)
      if (live.current) {
        setSingleLink({ ...result, tag: effectiveTag, asset })
      }
    } catch {
      if (live.current)
        setError('获取 CF 短期下载链接失败，请确认宿主机订阅有效后重试。')
    } finally {
      if (live.current) setPendingMode(null)
    }
  }

  if (!enabled) return null

  const code = access.data?.products?.[product]?.code
  const githubCragUrl =
    product === 'crag' && effectiveTag && access.data
      ? `https://github.com/dofastted/vm2api/releases/download/${encodeURIComponent(effectiveTag)}/${cragAsset}`
      : null
  const bundleBytes = totalReleaseBytes(selectedRelease)
  const canInstallToSystem = Boolean(isGemini && showSystemInstall && snapshot)
  const installLabel = !hasInstalledPayload
    ? '一键下载并安装到系统'
    : isSameVersion
      ? '重新校验并修复安装'
      : selectedVersion
        ? `一键下载并更新到 v${selectedVersion}`
        : '一键下载并更新到系统'
  const showCompletedBanner =
    isGemini &&
    showSystemInstall &&
    hostJob?.status === 'completed' &&
    trackedJobId.current === hostJob.id
  const showFailedBanner =
    isGemini &&
    showSystemInstall &&
    hostJob?.status === 'failed' &&
    trackedJobId.current === hostJob.id

  const content = (
    <div className='min-w-0 space-y-3 text-sm'>
      {!allowed ? (
        <div className='flex flex-wrap items-center gap-2 text-muted-foreground'>
          <Lock aria-hidden='true' className='size-4 shrink-0' />
          <span>
            {access.isPending
              ? '正在向云端授权中心验证下载权益…'
              : code?.includes('purchase_required')
                ? `购买或兑换有效 ${productLabel} 宿主机订阅后解锁一键下载并安装到系统。`
                : '暂时无法验证云端下载权益，请刷新重试；已安装载荷不受影响。'}
          </span>
          {!hideSubscribeLink ? (
            <Link
              to='/crag-subscription'
              search={{
                product: isGemini ? 'craggemini' : undefined,
              }}
              hash={isGemini ? 'craggemini-cf-download' : 'crag-cf-download'}
              className='text-primary underline underline-offset-4'
            >
              购买或兑换订阅
            </Link>
          ) : null}
          {githubCragUrl ? (
            <a
              href={githubCragUrl}
              target='_blank'
              rel='noreferrer'
              className='inline-flex items-center gap-1 text-primary underline underline-offset-4'
            >
              <ExternalLink aria-hidden='true' className='size-3.5' />
              GitHub 渠道下载
            </a>
          ) : null}
        </div>
      ) : (
        <>
          <div className='flex flex-wrap items-end gap-3'>
            {showVersionPicker ? (
              <label className='grid min-w-0 gap-1 text-xs text-muted-foreground'>
                选择版本（Cloudflare R2 专线）
                <select
                  aria-label={`${productLabel} 下载版本`}
                  className='h-11 max-w-full rounded-md border bg-background px-2.5 text-sm text-foreground'
                  value={effectiveTag}
                  disabled={catalog.isPending || releases.length === 0}
                  onChange={(event) => {
                    setPickedTag(event.target.value)
                    setSingleLink(null)
                    setPackageResult(null)
                    setError('')
                  }}
                >
                  {catalog.isPending ? (
                    <option value=''>正在读取云端版本列表…</option>
                  ) : releases.length === 0 ? (
                    <option value=''>暂无可下载版本</option>
                  ) : (
                    releases.map((item, idx) => {
                      const bytes = totalReleaseBytes(item)
                      return (
                        <option key={item.tag} value={item.tag}>
                          v{item.version}
                          {idx === 0 ? '（最新）' : ''}
                          {bytes ? ` · ${formatBytes(bytes)}` : ''}
                        </option>
                      )
                    })
                  )}
                </select>
              </label>
            ) : null}

            <div className='flex flex-wrap items-center gap-2'>
              {isGemini ? (
                <>
                  {canInstallToSystem ? (
                    <Button
                      type='button'
                      variant='default'
                      className='min-h-11'
                      disabled={
                        !effectiveTag ||
                        isDowngrade ||
                        jobRunning ||
                        Boolean(pendingMode)
                      }
                      loading={pendingMode === 'install' || jobRunning}
                      onClick={() => void installToSystem()}
                    >
                      <HardDriveDownload
                        aria-hidden='true'
                        className='size-4'
                      />
                      {jobRunning
                        ? `正在${geminiPhaseLabels[hostJob?.phase || ''] ?? '安装到系统'}…`
                        : installLabel}
                    </Button>
                  ) : null}
                  <Button
                    type='button'
                    variant={canInstallToSystem ? 'outline' : 'default'}
                    className='min-h-11'
                    disabled={!effectiveTag || Boolean(pendingMode)}
                    loading={pendingMode === 'package'}
                    onClick={() => void downloadGeminiPackage()}
                  >
                    <Package aria-hidden='true' className='size-4' />
                    {pendingMode === 'package'
                      ? '正在打包并校验签名…'
                      : `下载完整安装包 (.tar.gz)${bundleBytes ? ` · ${formatBytes(bundleBytes)}` : ''}`}
                  </Button>
                </>
              ) : (
                <>
                  <Button
                    type='button'
                    variant='default'
                    className='min-h-11'
                    disabled={!effectiveTag || Boolean(pendingMode)}
                    loading={pendingMode === 'single'}
                    onClick={() => void downloadCragDirect()}
                  >
                    <Download aria-hidden='true' className='size-4' />
                    CF R2 专线直接下载
                  </Button>
                  {githubCragUrl ? (
                    <Button
                      type='button'
                      variant='outline'
                      className='min-h-11'
                      asChild
                    >
                      <a href={githubCragUrl} target='_blank' rel='noreferrer'>
                        <ExternalLink aria-hidden='true' className='size-3.5' />
                        GitHub 渠道下载
                      </a>
                    </Button>
                  ) : null}
                </>
              )}
            </div>
          </div>

          {isGemini && showSystemInstall && hasInstalledPayload ? (
            <p className='flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground'>
              <CheckCircle2
                aria-hidden='true'
                className='size-3.5 text-emerald-600 dark:text-emerald-400'
              />
              <span>
                当前系统已安装 CRAGGemini{' '}
                <strong className='font-mono text-foreground'>
                  v{installedVersion}
                </strong>
                （服务{snapshot?.service?.active ? '运行中' : '未启动'}）
                {isDowngrade
                  ? '；所选版本低于当前已安装版本，如需退回请前往「设置 › Google › 宿主」执行回滚。'
                  : '。'}
              </span>
            </p>
          ) : null}

          {isGemini && showSystemInstall && jobRunning ? (
            <div
              role='status'
              className='flex items-center gap-2 rounded-md border bg-muted/30 px-3 py-2 text-xs text-foreground'
            >
              <Loader2
                aria-hidden='true'
                className='size-3.5 shrink-0 animate-spin text-primary motion-reduce:animate-none'
              />
              <span>
                正在从 Cloudflare R2 下载并安装到系统：
                {geminiPhaseLabels[hostJob?.phase || ''] ?? hostJob?.phase}…
              </span>
            </div>
          ) : null}

          {showCompletedBanner ? (
            <div
              role='status'
              className='flex items-center gap-2 rounded-md border border-emerald-500/30 bg-emerald-500/5 px-3 py-2 text-xs text-emerald-700 dark:text-emerald-300'
            >
              <CheckCircle2 aria-hidden='true' className='size-3.5 shrink-0' />
              <span>
                CRAGGemini{' '}
                {snapshot?.payload?.version
                  ? `v${snapshot.payload.version} `
                  : ''}
                已下载并安装到系统，服务
                {snapshot?.service?.active ? '运行中' : '已就绪'}。
              </span>
            </div>
          ) : null}

          {showFailedBanner ? (
            <p role='alert' className='text-xs text-destructive'>
              系统安装失败：
              {geminiMaintenanceErrorMessage(hostJob?.error_code)}
            </p>
          ) : null}

          {isGemini && showSystemInstall && unavailable?.bootstrap_required ? (
            <div className='space-y-2 rounded-md border bg-muted/30 p-3 text-xs'>
              <p className='text-muted-foreground'>
                当前宿主机尚未初始化 Gemini
                宿主安装服务：可直接点击上方按钮下载完整安装包（解压后运行{' '}
                <code className='font-mono text-foreground'>
                  sudo bash install.sh
                </code>
                ），或在宿主机执行一键初始化命令自动拉取并安装：
              </p>
              <div className='flex flex-wrap items-center gap-2'>
                <code className='min-w-0 flex-1 rounded bg-background px-2 py-1 font-mono text-[11px] break-all text-foreground'>
                  {GEMINI_INSTALL_COMMAND}
                </code>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  className='min-h-11 shrink-0 px-3 text-xs'
                  onClick={() => void copyText(GEMINI_INSTALL_COMMAND)}
                >
                  {copiedText === GEMINI_INSTALL_COMMAND ? (
                    <Check aria-hidden='true' className='size-3.5' />
                  ) : (
                    <Copy aria-hidden='true' className='size-3.5' />
                  )}
                  {copiedText === GEMINI_INSTALL_COMMAND
                    ? '已复制'
                    : '复制一键安装命令'}
                </Button>
              </div>
            </div>
          ) : null}

          {catalog.isError && showVersionPicker ? (
            <div className='flex flex-wrap items-center gap-2 text-xs text-destructive'>
              <span>读取 Cloudflare 版本目录失败，请重试。</span>
              <Button
                type='button'
                size='sm'
                variant='ghost'
                className='min-h-11 px-3'
                onClick={() => void catalog.refetch()}
              >
                <RefreshCw aria-hidden='true' className='size-3.5' />
                重试
              </Button>
            </div>
          ) : null}
        </>
      )}

      {visiblePackage ? (
        <div
          role='status'
          className='space-y-1 rounded-md border border-emerald-500/30 bg-emerald-500/5 p-3 text-xs'
        >
          <p className='font-medium text-emerald-700 dark:text-emerald-300'>
            已开始下载完整可安装包：{visiblePackage.filename}（
            {formatBytes(visiblePackage.size)}）
          </p>
          <p className='text-muted-foreground'>
            压缩包已内置全部 5 个校验通过的签名文件与自动安装脚本{' '}
            <code className='font-mono text-foreground'>install.sh</code>
            ；解压后执行{' '}
            <code className='font-mono text-foreground'>
              sudo bash install.sh
            </code>{' '}
            即可直接安装到系统。
          </p>
        </div>
      ) : null}

      {visibleSingle ? (
        <div
          role='status'
          className='space-y-2 rounded-md border bg-muted/30 p-3 text-xs'
        >
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <a
              href={visibleSingle.url}
              download={visibleSingle.asset}
              rel='noreferrer'
              referrerPolicy='no-referrer'
              className='inline-flex items-center gap-1.5 font-medium text-primary underline underline-offset-4'
            >
              <ExternalLink aria-hidden='true' className='size-3.5' />
              已开始下载 {visibleSingle.asset}
              {visibleSingle.size
                ? `（${formatBytes(visibleSingle.size)}）`
                : ''}
              （若未自动开始请点此）
            </a>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='min-h-11 px-3 text-xs'
              onClick={() => void copyText(visibleSingle.url)}
            >
              {copiedText === visibleSingle.url ? (
                <Check aria-hidden='true' className='size-3.5' />
              ) : (
                <Copy aria-hidden='true' className='size-3.5' />
              )}
              {copiedText === visibleSingle.url ? '已复制' : '复制直链'}
            </Button>
          </div>
          <p className='text-muted-foreground'>
            版本：{visibleSingle.tag} · 到期时间：
            {new Date(visibleSingle.expires_at).toLocaleString()}
            {visibleSingle.sha256
              ? ` · SHA-256: ${visibleSingle.sha256.slice(0, 16)}…`
              : ''}
            。短期签名链接仅限已购宿主机使用，请勿公开分享。
          </p>
        </div>
      ) : null}

      {error ? (
        <p role='alert' className='text-destructive'>
          {error}
        </p>
      ) : null}
    </div>
  )

  if (variant === 'card') {
    const sectionId =
      product === 'crag' ? 'crag-cf-download' : 'craggemini-cf-download'
    const headingId = `${sectionId}-heading`
    return (
      <section
        id={sectionId}
        aria-labelledby={headingId}
        className='scroll-mt-20 space-y-3 rounded-lg border bg-card p-4'
      >
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <div className='flex flex-wrap items-center gap-2'>
            <h2 id={headingId} className='font-semibold'>
              {product === 'crag'
                ? 'CRAG 内核下载（CF R2 / GitHub）'
                : 'CRAGGemini 一键下载与安装'}
            </h2>
            <Badge variant={allowed ? 'secondary' : 'outline'}>
              {allowed ? '已解锁 · CF R2 专线' : '需先订阅'}
            </Badge>
          </div>
          {allowed ? (
            <Button
              type='button'
              size='sm'
              variant='ghost'
              className='min-h-11'
              loading={catalog.isFetching}
              onClick={() => {
                void access.refetch()
                void catalog.refetch()
                if (maintenanceEnabled) void maintenance.refetch()
              }}
            >
              <RefreshCw aria-hidden='true' className='size-3.5' />
              刷新版本
            </Button>
          ) : null}
        </div>
        <p className='text-xs text-muted-foreground'>
          {product === 'crag'
            ? '支持双渠道下载 CRAG 完整内核包：已订阅宿主机可点击 CF R2 专线直接下载，或通过 GitHub Releases 下载。'
            : '无需手动挑选单个文件：选择版本后可直接点击一键下载并安装到本机系统，或直接下载含自动安装脚本的完整安装包 (.tar.gz)。'}
        </p>
        {content}
      </section>
    )
  }

  return <div className='mt-2'>{content}</div>
}
