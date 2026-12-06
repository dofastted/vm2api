import { useEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import {
  Check,
  Copy,
  Download,
  ExternalLink,
  Lock,
  RefreshCw,
} from 'lucide-react'
import { api } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'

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

type BundleLinksResponse = {
  product: ArtifactProduct
  arch: string
  tag: string
  expires_at: string
  files: Array<
    Required<Pick<TemporaryLink, 'url' | 'expires_at' | 'tag' | 'asset'>> &
      Pick<TemporaryLink, 'size' | 'sha256'>
  >
}

function formatBytes(size?: number) {
  if (!size || size <= 0) return ''
  if (size >= 1024 * 1024) return `${(size / (1024 * 1024)).toFixed(2)} MiB`
  if (size >= 1024) return `${(size / 1024).toFixed(1)} KiB`
  return `${size} B`
}

export function useArtifactAccess(enabled = true) {
  return useQuery({
    queryKey: ARTIFACT_ACCESS_QUERY_KEY,
    queryFn: () => api<Access>('/api/panel/artifacts'),
    enabled,
    staleTime: 0,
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
  variant = 'inline',
  refreshSignal,
}: {
  product: ArtifactProduct
  tag?: string | null
  enabled?: boolean
  showVersionPicker?: boolean
  hideSubscribeLink?: boolean
  variant?: 'inline' | 'card'
  refreshSignal?: string | number | boolean | null
}) {
  const qc = useQueryClient()
  const access = useArtifactAccess(enabled)
  const allowed = access.data?.products?.[product]?.download_available === true
  const needCatalog = enabled && allowed && (showVersionPicker || !tag)
  const catalog = useArtifactCatalog(product, needCatalog)
  const releases = useMemo(
    () => catalog.data?.releases ?? [],
    [catalog.data?.releases]
  )

  const productLabel = product === 'crag' ? 'CRAG' : 'CRAGGemini'
  const assetOptions = product === 'crag' ? CRAG_ASSETS : CRAGGEMINI_ASSETS
  const defaultAsset = assetOptions[0]
  const [pickedTag, setPickedTag] = useState('')
  const [asset, setAsset] = useState<string>(defaultAsset)
  const [singleLink, setSingleLink] = useState<
    (TemporaryLink & { tag: string; asset: string }) | null
  >(null)
  const [bundleLinks, setBundleLinks] = useState<BundleLinksResponse | null>(
    null
  )
  const [pendingMode, setPendingMode] = useState<'single' | 'bundle' | null>(
    null
  )
  const [copiedUrl, setCopiedUrl] = useState<string | null>(null)
  const [error, setError] = useState('')
  const live = useRef(false)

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

  useEffect(() => {
    const expiryIso = singleLink?.expires_at || bundleLinks?.expires_at
    if (!expiryIso) return
    const ms = Math.max(0, Date.parse(expiryIso) - Date.now())
    const timer = setTimeout(() => {
      setSingleLink(null)
      setBundleLinks(null)
    }, ms)
    return () => clearTimeout(timer)
  }, [singleLink, bundleLinks])

  const visibleSingle =
    allowed &&
    singleLink &&
    singleLink.tag === effectiveTag &&
    singleLink.asset === asset &&
    Date.parse(singleLink.expires_at) > Date.now()
      ? singleLink
      : null

  const visibleBundle =
    allowed &&
    bundleLinks &&
    bundleLinks.tag === effectiveTag &&
    Date.parse(bundleLinks.expires_at) > Date.now()
      ? bundleLinks
      : null

  async function copyLink(url: string) {
    try {
      await navigator.clipboard.writeText(url)
      if (live.current) {
        setCopiedUrl(url)
        setTimeout(() => {
          if (live.current) setCopiedUrl((cur) => (cur === url ? null : cur))
        }, 2000)
      }
    } catch {
      if (live.current) setError('无法访问剪贴板，请直接点击下载链接。')
    }
  }

  async function createSingleLink() {
    if (!allowed || !effectiveTag || pendingMode) return
    setPendingMode('single')
    setError('')
    setSingleLink(null)
    setBundleLinks(null)
    try {
      const result = await api<TemporaryLink>('/api/panel/artifacts/link', {
        method: 'POST',
        body: JSON.stringify({
          product,
          tag: effectiveTag,
          asset,
          ttl_seconds: 300,
        }),
      })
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

  async function createAllLinks() {
    if (!allowed || !effectiveTag || pendingMode || product !== 'craggemini')
      return
    setPendingMode('bundle')
    setError('')
    setSingleLink(null)
    setBundleLinks(null)
    try {
      const result = await api<BundleLinksResponse>(
        '/api/panel/artifacts/links',
        {
          method: 'POST',
          body: JSON.stringify({
            product,
            tag: effectiveTag,
            ttl_seconds: 300,
          }),
        }
      )
      if (live.current) setBundleLinks(result)
    } catch {
      if (live.current)
        setError('获取全部必要文件 CF 链接失败，请确认宿主机订阅有效后重试。')
    } finally {
      if (live.current) setPendingMode(null)
    }
  }

  if (!enabled) return null

  const code = access.data?.products?.[product]?.code
  const githubCragUrl =
    product === 'crag' && effectiveTag
      ? `https://github.com/dofastted/vm2api/releases/download/${encodeURIComponent(effectiveTag)}/crag-v2-licensed-amd64.tar.gz`
      : null
  const content = (
    <div className='min-w-0 space-y-3 text-sm'>
      {!allowed ? (
        <div className='flex flex-wrap items-center gap-2 text-muted-foreground'>
          <Lock aria-hidden='true' className='size-4 shrink-0' />
          <span>
            {access.isPending
              ? '正在向云端授权中心验证下载权益…'
              : code?.includes('purchase_required')
                ? `购买或兑换有效 ${productLabel} 宿主机订阅后解锁版本选择与 Cloudflare R2 鉴权下载。`
                : '暂时无法验证云端下载权益，请刷新重试；已安装载荷不受影响。'}
          </span>
          {!hideSubscribeLink ? (
            <Link
              to='/crag-subscription'
              search={{
                product: product === 'craggemini' ? 'craggemini' : undefined,
              }}
              hash={
                product === 'craggemini'
                  ? 'craggemini-cf-download'
                  : 'crag-cf-download'
              }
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
                下载版本（Cloudflare R2 私有制品库）
                <select
                  aria-label={`${productLabel} 下载版本`}
                  className='h-9 max-w-full rounded-md border bg-background px-2.5 text-sm text-foreground'
                  value={effectiveTag}
                  disabled={catalog.isPending || releases.length === 0}
                  onChange={(event) => {
                    setPickedTag(event.target.value)
                    setSingleLink(null)
                    setBundleLinks(null)
                    setError('')
                  }}
                >
                  {catalog.isPending ? (
                    <option value=''>正在读取云端版本列表…</option>
                  ) : releases.length === 0 ? (
                    <option value=''>暂无可下载版本</option>
                  ) : (
                    releases.map((item, idx) => (
                      <option key={item.tag} value={item.tag}>
                        v{item.version}
                        {idx === 0 ? '（最新）' : ''} · {item.tag}
                      </option>
                    ))
                  )}
                </select>
              </label>
            ) : null}

            <label className='grid min-w-0 gap-1 text-xs text-muted-foreground'>
              下载文件
              <select
                aria-label={`${productLabel} 下载文件`}
                className='h-9 max-w-full rounded-md border bg-background px-2.5 text-sm text-foreground'
                value={asset}
                onChange={(event) => {
                  setAsset(event.target.value)
                  setSingleLink(null)
                  setError('')
                }}
              >
                {assetOptions.map((name) => {
                  const size = selectedRelease?.assets?.[name]?.size
                  return (
                    <option key={name} value={name}>
                      {name}
                      {size ? ` (${formatBytes(size)})` : ''}
                    </option>
                  )
                })}
              </select>
            </label>

            <div className='flex flex-wrap items-center gap-2'>
              <Button
                type='button'
                variant='default'
                size='sm'
                disabled={!effectiveTag || Boolean(pendingMode)}
                loading={pendingMode === 'single'}
                onClick={() => void createSingleLink()}
              >
                <Download aria-hidden='true' className='size-4' />
                生成 CF 短期下载链接
              </Button>
              {product === 'craggemini' ? (
                <Button
                  type='button'
                  variant='outline'
                  size='sm'
                  disabled={!effectiveTag || Boolean(pendingMode)}
                  loading={pendingMode === 'bundle'}
                  onClick={() => void createAllLinks()}
                >
                  获取全部 5 个必要文件链接
                </Button>
              ) : githubCragUrl ? (
                <Button type='button' variant='outline' size='sm' asChild>
                  <a href={githubCragUrl} target='_blank' rel='noreferrer'>
                    <ExternalLink aria-hidden='true' className='size-3.5' />
                    GitHub 渠道下载
                  </a>
                </Button>
              ) : null}
            </div>
          </div>

          {catalog.isError && showVersionPicker ? (
            <div className='flex flex-wrap items-center gap-2 text-xs text-destructive'>
              <span>读取 Cloudflare 版本目录失败，请重试。</span>
              <Button
                type='button'
                size='sm'
                variant='ghost'
                className='h-7 px-2'
                onClick={() => void catalog.refetch()}
              >
                <RefreshCw aria-hidden='true' className='size-3.5' />
                重试
              </Button>
            </div>
          ) : null}
        </>
      )}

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
              下载 {visibleSingle.asset}
              {visibleSingle.size
                ? `（${formatBytes(visibleSingle.size)}）`
                : ''}
            </a>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-7 px-2 text-xs'
              onClick={() => void copyLink(visibleSingle.url)}
            >
              {copiedUrl === visibleSingle.url ? (
                <Check aria-hidden='true' className='size-3.5' />
              ) : (
                <Copy aria-hidden='true' className='size-3.5' />
              )}
              {copiedUrl === visibleSingle.url ? '已复制' : '复制短期链接'}
            </Button>
          </div>
          <p className='font-mono break-all text-muted-foreground'>
            {visibleSingle.url}
          </p>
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

      {visibleBundle ? (
        <div
          role='status'
          className='space-y-2 rounded-md border bg-muted/30 p-3 text-xs'
        >
          <p className='font-medium text-foreground'>
            已为 {visibleBundle.tag} 生成全部 5 个必要签名文件 CF
            短期下载链接（到期：
            {new Date(visibleBundle.expires_at).toLocaleString()}）：
          </p>
          <ul className='divide-y rounded border bg-background'>
            {visibleBundle.files.map((item) => (
              <li
                key={item.asset}
                className='flex flex-wrap items-center justify-between gap-2 px-3 py-2'
              >
                <div className='min-w-0 space-y-0.5'>
                  <a
                    href={item.url}
                    download={item.asset}
                    rel='noreferrer'
                    referrerPolicy='no-referrer'
                    className='inline-flex items-center gap-1.5 font-mono text-xs font-medium text-primary underline underline-offset-4'
                  >
                    <Download aria-hidden='true' className='size-3.5' />
                    {item.asset}
                  </a>
                  <p className='font-mono text-[11px] text-muted-foreground'>
                    {item.size ? formatBytes(item.size) : ''}
                    {item.sha256
                      ? ` · sha256:${item.sha256.slice(0, 16)}…`
                      : ''}
                  </p>
                </div>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  className='h-7 px-2 text-xs'
                  onClick={() => void copyLink(item.url)}
                >
                  {copiedUrl === item.url ? (
                    <Check aria-hidden='true' className='size-3.5' />
                  ) : (
                    <Copy aria-hidden='true' className='size-3.5' />
                  )}
                  {copiedUrl === item.url ? '已复制' : '复制链接'}
                </Button>
              </li>
            ))}
          </ul>
          <p className='text-muted-foreground'>
            全部链接均经 Cloudflare 私有 Worker
            签名与云端授权校验，请勿公开分享。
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
                : 'CRAGGemini 云端鉴权下载'}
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
              disabled={catalog.isFetching}
              onClick={() => {
                void access.refetch()
                void catalog.refetch()
              }}
            >
              <RefreshCw aria-hidden='true' className='size-3.5' />
              刷新版本
            </Button>
          ) : null}
        </div>
        <p className='text-xs text-muted-foreground'>
          {product === 'crag'
            ? '支持双渠道下载 CRAG 内核：已订阅宿主机可使用 Cloudflare R2 云端鉴权专线加速，或直接通过 GitHub Releases 下载；也可在「内核」页一键切换渠道拉取。'
            : '购买或兑换有效 CRAGGemini 宿主机订阅后，可在此选择版本并生成 Cloudflare 短期签名下载链接；宿主机在线安装与更新同样需要云端鉴权。'}
        </p>
        {content}
      </section>
    )
  }

  return <div className='mt-2'>{content}</div>
}
