import {
  Component,
  createElement,
  type ReactNode,
  Suspense,
  useState,
} from 'react'
import {
  accentColorOf,
  modelIconUrl,
} from '@/lib/model-vendor/vendor-icon-files'
import {
  getVendorEntry,
  type VendorIconLoader,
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
  const [failedFile, setFailedFile] = useState<string | null>(null)
  if (failedFile === file) {
    return <MonogramIcon seed={fallbackSeed} className={className} />
  }
  return (
    <img
      src={modelIconUrl(file)}
      alt=''
      aria-hidden='true'
      loading='lazy'
      onError={() => setFailedFile(file)}
      className={cn('select-none', mono && 'dark:invert', className)}
    />
  )
}

class VendorIconErrorBoundary extends Component<
  {
    resetKey: VendorIconLoader
    fallback: ReactNode
    children: ReactNode
  },
  { hasError: boolean; resetKey: VendorIconLoader }
> {
  state = {
    hasError: false,
    resetKey: this.props.resetKey,
  }

  static getDerivedStateFromError() {
    return { hasError: true }
  }

  static getDerivedStateFromProps(
    props: { resetKey: VendorIconLoader },
    state: { hasError: boolean; resetKey: VendorIconLoader }
  ) {
    if (props.resetKey !== state.resetKey) {
      return { hasError: false, resetKey: props.resetKey }
    }
    return null
  }

  render() {
    if (this.state.hasError) {
      return this.props.fallback
    }
    return this.props.children
  }
}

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

  if (!entry) {
    return <MonogramIcon seed={modelId} className={cls} />
  }
  if (entry.icon) {
    return createElement(entry.icon, { className: cls })
  }
  if (entry.lazyIcon && entry.iconLoader) {
    const pendingFallback = <MonogramIcon seed={vendor} className={cls} />
    const errorFallback = entry.iconFile ? (
      <StaticVendorIcon
        file={entry.iconFile.file}
        mono={entry.iconFile.mono === true}
        fallbackSeed={vendor}
        className={cls}
      />
    ) : (
      pendingFallback
    )
    return (
      <VendorIconErrorBoundary
        resetKey={entry.iconLoader}
        fallback={errorFallback}
      >
        <Suspense fallback={pendingFallback}>
          {createElement(entry.lazyIcon, { className: cls })}
        </Suspense>
      </VendorIconErrorBoundary>
    )
  }
  if (entry.iconFile) {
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
