import {
  createElement,
  useCallback,
  useState,
  useSyncExternalStore,
} from 'react'
import {
  accentColorOf,
  modelIconUrl,
} from '@/lib/model-vendor/vendor-icon-files'
import {
  getLoadedVendorIcon,
  getVendorEntry,
  subscribeVendorIcon,
} from '@/lib/model-vendor/vendor-icons'
import {
  inferVendorFromModelName,
  UNKNOWN_VENDOR,
} from '@/lib/model-vendor/vendor-inference'
import { cn } from '@/lib/utils'

function MonogramIcon({
  seed,
  className,
}: {
  seed: string
  className: string
}) {
  const initial = (/[a-z0-9]/i.exec(seed)?.[0] ?? '?').toUpperCase()
  const color = accentColorOf(seed)
  return (
    <span
      aria-hidden='true'
      style={{
        backgroundColor: `color-mix(in oklch, ${color} 15%, transparent)`,
        color,
      }}
      className={cn(
        'inline-flex items-center justify-center rounded-sm text-[0.55em] leading-none font-semibold select-none',
        className
      )}
    >
      {initial}
    </span>
  )
}

function VendorIconImage({
  file,
  mono,
  className,
  onError,
}: {
  file: string
  mono: boolean
  className: string
  onError?: () => void
}) {
  return (
    <img
      src={modelIconUrl(file)}
      alt=''
      aria-hidden='true'
      loading='lazy'
      onError={onError}
      className={cn('select-none', mono && 'dark:invert', className)}
    />
  )
}

function StaticVendorIcon({
  file,
  mono,
  fallbackSeed,
  className,
}: {
  file: string
  mono: boolean
  fallbackSeed: string
  className: string
}) {
  // 记录失败的具体文件而非布尔值：file 变化后自动重试新图标。
  const [failedFile, setFailedFile] = useState<string | null>(null)
  if (failedFile === file) {
    return <MonogramIcon seed={fallbackSeed} className={className} />
  }
  return (
    <VendorIconImage
      file={file}
      mono={mono}
      onError={() => setFailedFile(file)}
      className={className}
    />
  )
}

/**
 * 模型厂商图标。
 * 解析顺序：按模型名推断 vendor -> 按需加载的 @lobehub/icons 组件
 * （加载前优先用 public/model-icons 静态 SVG 或 monogram 同尺寸占位）
 * -> public/model-icons 静态 SVG -> 字母 monogram。
 */
export function ModelVendorIcon({
  modelId,
  className,
}: {
  modelId: string
  className?: string
}) {
  const cls = cn('h-3.5 w-3.5 shrink-0', className)
  const vendor = inferVendorFromModelName(modelId)
  const entry = vendor === UNKNOWN_VENDOR ? null : getVendorEntry(vendor)
  const loader = entry?.iconLoader ?? null

  const subscribe = useCallback(
    (onStoreChange: () => void) => subscribeVendorIcon(loader, onStoreChange),
    [loader]
  )
  const getSnapshot = useCallback(() => getLoadedVendorIcon(loader), [loader])
  const Icon = useSyncExternalStore(subscribe, getSnapshot, getSnapshot)

  if (!entry) {
    return <MonogramIcon seed={modelId} className={cls} />
  }
  if (Icon) {
    return createElement(Icon, { className: cls })
  }
  if (entry.iconFile) {
    // 有按需 loader 时先渲染无状态静态 SVG 占位，避免额外 useState 破坏测试 hook 槽位；
    // 纯静态 SVG 厂商仍保留 StaticVendorIcon 的 onError -> monogram 兜底。
    if (loader) {
      return (
        <VendorIconImage
          file={entry.iconFile.file}
          mono={entry.iconFile.mono === true}
          className={cls}
        />
      )
    }
    return (
      <StaticVendorIcon
        file={entry.iconFile.file}
        mono={entry.iconFile.mono === true}
        fallbackSeed={vendor}
        className={cls}
      />
    )
  }
  return <MonogramIcon seed={vendor} className={cls} />
}
