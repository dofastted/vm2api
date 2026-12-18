import type { CragHostStatus, GeminiHostStatus } from '@/features/vm/queries'
import { CragCloudOrdersPanel } from './crag-cloud-orders'
import type { OverviewContext, ShopProduct } from './crag-shop'

export function SubscriptionOverviewPanel({
  product,
  host,
  geminiHost,
  ctx,
  onHostChanged,
}: {
  product: ShopProduct
  host?: CragHostStatus
  geminiHost?: GeminiHostStatus
  ctx: OverviewContext
  onHostChanged: () => void
}) {
  const isGemini = product === 'craggemini'
  return (
    <CragCloudOrdersPanel
      product={product}
      host={isGemini ? undefined : host}
      hostIdOverride={isGemini ? geminiHost?.host_id : undefined}
      channels={ctx.channels}
      busy={ctx.busy}
      onRenewOrder={ctx.onRenewOrder}
      onHostChanged={onHostChanged}
    />
  )
}
