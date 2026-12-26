import type { Price, PriceSource } from '@/types/panel-pricing'
import { fmtAgo } from '@/lib/format'
import { Fact, Metric, PriceFactsPanel } from './model-parts'
import type { CatalogFacts } from './policy'

/** Card metrics for a GPT model aligned to the shared 4-slot 2x2 grid. */
export function OpenaiCardMetrics({ facts }: { facts: CatalogFacts }) {
  return (
    <div className='grid grid-cols-2 gap-2 text-xs'>
      <Metric label='上下文' value={facts.context} strong />
      <Metric label='输出上限' value='不适用' />
      <Metric label='缺省 effort' value={facts.defaultEffort} />
      <Metric label='服务档位' value={facts.tierNames} />
    </div>
  )
}

export function OpenaiPriceFacts({
  price,
  source,
  oauthMultiplier,
}: {
  price: Price | null
  source: PriceSource | null
  oauthMultiplier?: number | null
}) {
  return (
    <PriceFactsPanel
      price={price}
      source={source}
      platform='openai'
      oauthMultiplier={oauthMultiplier}
    />
  )
}

export function OpenaiCapabilityFacts({
  facts,
  live,
}: {
  facts: CatalogFacts
  live: boolean
}) {
  const status = live ? '对外可见' : '未进入目录'
  if (!facts.synced) {
    return (
      <>
        <Fact label='上游目录' value='未同步，点「同步 GPT」获取' />
        <Fact label='输出上限' value='不适用' />
        <Fact label='目录状态' value={status} />
      </>
    )
  }
  return (
    <>
      <Fact label='上下文' value={facts.context} />
      <Fact label='最大上下文' value={facts.maxContext} />
      <Fact label='输出上限' value='不适用' />
      <Fact label='缺省 effort' value={facts.defaultEffort} />
      <Fact label='支持思考等级' value={facts.efforts} />
      <Fact label='服务档位' value={facts.tiers} />
      <Fact label='输入模态' value={facts.input} />
      <Fact label='网页搜索' value={facts.search} />
      <Fact label='并行工具调用' value={facts.parallel} />
      <Fact label='上游可见性' value={facts.visibility} />
      <Fact
        label='同步时间'
        value={fmtAgo(facts.syncedAt) || facts.syncedAt || '—'}
      />
      <Fact label='目录状态' value={status} />
    </>
  )
}
