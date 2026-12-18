import type { ReactNode } from 'react'
import { Check } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import {
  sanitizeAnthropicUiText,
  type AnthropicBrandCatalog,
  type AnthropicBrandCatalogRuleGroup,
  type AnthropicBrandChannel,
  type AnthropicBrandSanitizerConfig,
} from './anthropic-brand'
import {
  sanitizeGoogleUiText,
  type GeminiWafCatalog,
  type GeminiWafCatalogRuleGroup,
  type GeminiWafChannel,
  type GeminiWafSanitizerConfig,
} from './google-prompt'

export type CatalogTabItem = {
  id: string
  tabId: string
  label: string
}

export function CatalogTrackTabs({
  ariaLabel,
  panelIdPrefix,
  value,
  onValueChange,
  tabs,
  renderContent,
}: {
  ariaLabel: string
  panelIdPrefix: string
  value: string
  onValueChange: (value: string) => void
  tabs: CatalogTabItem[]
  renderContent: () => ReactNode
}) {
  return (
    <Tabs value={value} onValueChange={onValueChange} className='gap-4'>
      <TabsList
        aria-label={ariaLabel}
        className='h-auto flex-wrap justify-start rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]'
      >
        {tabs.map((tab) => (
          <TabsTrigger
            key={tab.id}
            id={tab.tabId}
            value={tab.id}
            aria-controls={`${panelIdPrefix}-${tab.id}`}
            className='h-auto flex-none rounded-md px-2.5 py-1 text-[11px] font-medium'
          >
            {tab.label}
          </TabsTrigger>
        ))}
      </TabsList>

      {tabs.map((tab) => (
        <TabsContent
          key={tab.id}
          id={`${panelIdPrefix}-${tab.id}`}
          value={tab.id}
          aria-labelledby={tab.tabId}
          forceMount
          className='mt-0 divide-y divide-border/60 overflow-hidden rounded-xl border border-border/70 bg-card data-[state=inactive]:hidden'
        >
          {tab.id === value ? renderContent() : null}
        </TabsContent>
      ))}
    </Tabs>
  )
}

function anthropicTrackLabel(
  track: AnthropicBrandCatalogRuleGroup['track']
): string {
  switch (track) {
    case 'system':
      return 'System'
    case 'leading_messages':
      return '首轮前导消息'
    case 'tools_description':
      return '工具描述'
    case 'invariant':
      return '豁免与不变量'
  }
}

function anthropicTrackTone(
  track: AnthropicBrandCatalogRuleGroup['track']
): string {
  switch (track) {
    case 'system':
      return 'border-ok-2/60 bg-ok-1 text-ok-5 dark:bg-ok-1/70'
    case 'leading_messages':
      return 'border-caution-2/60 bg-caution-1 text-caution-5 dark:bg-caution-1/75'
    case 'tools_description':
      return 'border-select-border/40 bg-select-surface text-select-fg'
    case 'invariant':
      return 'border-border/75 bg-muted/60 text-foreground'
  }
}

function anthropicChannelLabel(channel: AnthropicBrandChannel): string {
  if (channel === 'official_cc_passthrough') return '官方 Claude Code 透传'
  if (channel === 'anthropic_direct') return 'Anthropic API Key 直连'
  return '托管第三方请求'
}

function anthropicGroupStatus(
  group: AnthropicBrandCatalogRuleGroup,
  config: AnthropicBrandSanitizerConfig
): { label: string; active: boolean } | null {
  if (
    group.id === 'official_cc_exempt' ||
    group.id === 'anthropic_direct_exempt'
  ) {
    return { label: '已豁免（原样透传）', active: true }
  }
  if (!config.enabled) return { label: '总开关已停用', active: false }
  const key = group.config_key
  if (!key) return null
  const val = config[key]
  if (typeof val === 'boolean') {
    return { label: val ? '已开启' : '已关闭', active: val }
  }
  return null
}

export function AnthropicBrandCatalogBody({
  catalog,
  config,
  trackFilter,
  onTrackFilterChange,
}: {
  catalog: AnthropicBrandCatalog
  config: AnthropicBrandSanitizerConfig
  trackFilter: string
  onTrackFilterChange: (next: string) => void
}) {
  const tracks = catalog.tracks ?? []
  const ruleGroups = catalog.rule_groups ?? []
  const hasInvariantGroups = ruleGroups.some((g) => g.track === 'invariant')
  const filteredGroups =
    trackFilter === 'all'
      ? ruleGroups
      : ruleGroups.filter((group) => group.track === trackFilter)

  return (
    <>
      <div className='grid gap-2.5 md:grid-cols-3'>
        {tracks.map((track) => (
          <div
            key={track.id}
            data-testid={`anthropic-brand-track-${track.id}`}
            className='space-y-1.5 rounded-xl border border-border/70 bg-card px-3.5 py-3'
          >
            <div className='flex flex-wrap items-center justify-between gap-1.5'>
              <span
                className={cn(
                  'inline-flex items-center rounded-md border px-2 py-0.5 text-[11px] font-medium',
                  anthropicTrackTone(track.id)
                )}
              >
                {sanitizeAnthropicUiText(track.name)}
              </span>
              <span className='rounded bg-muted/70 px-1.5 py-0.5 text-[10px] text-muted-foreground'>
                保护围栏与行内代码
              </span>
            </div>
            <p className='font-mono text-[11px] text-muted-foreground'>
              {sanitizeAnthropicUiText(track.scope)}
            </p>
            <p className='text-xs leading-5 text-foreground/85'>
              {sanitizeAnthropicUiText(track.description)}
            </p>
          </div>
        ))}
      </div>

      <CatalogTrackTabs
        ariaLabel='按轨道筛选内置厂牌清洗规则'
        panelIdPrefix='anthropic-brand-tabpanel'
        value={trackFilter}
        onValueChange={onTrackFilterChange}
        tabs={[
          {
            id: 'all',
            tabId: 'anthropic-brand-tab-all',
            label: `全部（${ruleGroups.length}）`,
          },
          ...tracks.map((track) => ({
            id: track.id,
            tabId: `anthropic-brand-tab-${track.id}`,
            label: `${sanitizeAnthropicUiText(track.name)}（${ruleGroups.filter((group) => group.track === track.id).length}）`,
          })),
          ...(hasInvariantGroups
            ? [
                {
                  id: 'invariant',
                  tabId: 'anthropic-brand-tab-invariant',
                  label: '豁免与不变量',
                },
              ]
            : []),
        ]}
        renderContent={() =>
          filteredGroups.map((group) => {
            const status = anthropicGroupStatus(group, config)
            return (
              <div
                key={group.id}
                data-testid={`anthropic-brand-group-${group.id}`}
                className='space-y-1.5 px-3.5 py-3'
              >
                <div className='flex flex-wrap items-center gap-2'>
                  <span className='text-xs font-medium text-foreground'>
                    {sanitizeAnthropicUiText(group.title)}
                  </span>
                  <span
                    className={cn(
                      'inline-flex items-center rounded-md border px-1.5 py-0.5 text-[10px] font-medium',
                      anthropicTrackTone(group.track)
                    )}
                  >
                    {anthropicTrackLabel(group.track)}
                  </span>
                  {group.channels.map((ch) => (
                    <span
                      key={ch}
                      className='rounded-md bg-muted/70 px-1.5 py-0.5 text-[10px] text-muted-foreground'
                    >
                      {anthropicChannelLabel(ch)}
                    </span>
                  ))}
                  {status ? (
                    <span
                      className={cn(
                        'ml-auto inline-flex items-center rounded-full px-2 py-0.5 text-[10px] font-medium',
                        status.active
                          ? 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
                          : 'bg-muted text-muted-foreground'
                      )}
                    >
                      {status.label}
                    </span>
                  ) : null}
                </div>
                <p className='text-xs leading-5 text-muted-foreground'>
                  {sanitizeAnthropicUiText(group.summary)}
                </p>
                {group.examples && group.examples.length > 0 ? (
                  <div className='flex flex-wrap items-center gap-1 pt-0.5'>
                    {group.examples.map((ex) => (
                      <span
                        key={ex}
                        className='rounded border border-border/60 bg-muted/35 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground'
                      >
                        {sanitizeAnthropicUiText(ex)}
                      </span>
                    ))}
                  </div>
                ) : null}
                {group.rule_ids.length > 0 ? (
                  <div className='flex flex-wrap items-center gap-1 pt-0.5'>
                    {group.rule_ids.map((ruleId) => (
                      <code
                        key={ruleId}
                        className='rounded bg-muted/60 px-1.5 py-0.5 font-mono text-[10px] text-foreground/80'
                      >
                        {sanitizeAnthropicUiText(ruleId)}
                      </code>
                    ))}
                  </div>
                ) : null}
              </div>
            )
          })
        }
      />

      <div className='space-y-2 rounded-xl border border-ok-2/60 bg-ok-1/35 px-3.5 py-3 text-xs dark:bg-ok-1/25'>
        <div className='flex flex-wrap items-center gap-x-4 gap-y-1.5 text-ok-5'>
          {catalog.invariants.official_cc_passthrough_exempt ? (
            <span className='inline-flex items-center gap-1 font-medium'>
              <Check className='size-3.5' aria-hidden />
              官方 Claude Code 透传豁免
            </span>
          ) : null}
          {catalog.invariants.anthropic_direct_exempt ? (
            <span className='inline-flex items-center gap-1 font-medium'>
              <Check className='size-3.5' aria-hidden />
              Anthropic 直连 API Key 豁免
            </span>
          ) : null}
          {catalog.invariants.anthropic_claude_and_billing_untouched ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              Anthropic / Claude 与计费头零改动
            </span>
          ) : null}
          {catalog.invariants.kv_cache_prefix_stable ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              KV 缓存前缀稳定
            </span>
          ) : null}
          {catalog.invariants.fenced_and_inline_code_protected ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              围栏与行内代码保护
            </span>
          ) : null}
          {catalog.invariants.thinking_and_media_blocks_immutable ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              thinking / 工具与媒体块不可变
            </span>
          ) : null}
          {catalog.invariants.tool_name_and_schema_immutable ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              工具名与 Schema 不可变
            </span>
          ) : null}
        </div>
        {catalog.relationship_note ? (
          <p className='text-[11px] leading-4 text-foreground/80'>
            {sanitizeAnthropicUiText(catalog.relationship_note)}
          </p>
        ) : null}
      </div>
    </>
  )
}

function googleTrackLabel(track: GeminiWafCatalogRuleGroup['track']): string {
  switch (track) {
    case 'header':
      return '全量文本'
    case 'system':
      return '系统前缀'
    case 'anchored':
      return '标签区间'
    case 'payload':
      return '内容处理'
    case 'invariant':
      return '保护规则'
  }
}

function googleTrackTone(track: GeminiWafCatalogRuleGroup['track']): string {
  switch (track) {
    case 'header':
      return 'border-select-border/40 bg-select-surface text-select-fg'
    case 'system':
      return 'border-ok-2/60 bg-ok-1 text-ok-5 dark:bg-ok-1/70'
    case 'anchored':
      return 'border-caution-2/60 bg-caution-1 text-caution-5 dark:bg-caution-1/75'
    case 'payload':
      return 'border-warn-2/60 bg-warn-1 text-warn-5 dark:bg-warn-1/75'
    case 'invariant':
      return 'border-border/75 bg-muted/60 text-foreground'
  }
}

function googleChannelLabel(channel: GeminiWafChannel): string {
  return channel === 'google_direct' ? 'Google API Key 直连' : 'Google 账号通道'
}

const GOOGLE_CTF_LABELS: Record<string, string> = {
  auto: '自动',
  strict: '严格',
  off: '关闭',
}

const GOOGLE_DATA_URL_LABELS: Record<string, string> = {
  attach: '转为附件',
  omit: '占位省略',
  keep: '保留正文',
}

function googleGroupStatus(
  group: GeminiWafCatalogRuleGroup,
  config: GeminiWafSanitizerConfig
): { label: string; active: boolean } | null {
  const key = group.config_key
  if (key === 'apply_to_google_direct') {
    return { label: '已豁免（原样透传）', active: true }
  }
  if (!config.enabled) return { label: '总开关已停用', active: false }
  if (!key) return null
  if (key === 'strip_ctf_policy') {
    return {
      label: `策略：${GOOGLE_CTF_LABELS[config.strip_ctf_policy] ?? config.strip_ctf_policy}`,
      active: config.strip_ctf_policy !== 'off',
    }
  }
  if (key === 'text_data_url_mode') {
    return {
      label: `模式：${GOOGLE_DATA_URL_LABELS[config.text_data_url_mode] ?? config.text_data_url_mode}`,
      active: config.text_data_url_mode !== 'keep',
    }
  }
  if (key in config) {
    const val = config[key as keyof GeminiWafSanitizerConfig]
    if (typeof val === 'boolean') {
      return { label: val ? '已开启' : '已关闭', active: val }
    }
  }
  return null
}

export function GoogleWafCatalogBody({
  catalog,
  config,
  trackFilter,
  onTrackFilterChange,
}: {
  catalog: GeminiWafCatalog
  config: GeminiWafSanitizerConfig
  trackFilter: string
  onTrackFilterChange: (next: string) => void
}) {
  const tracks = catalog.tracks ?? []
  const ruleGroups = catalog.rule_groups ?? []
  const hasOtherGroups = ruleGroups.some(
    (g) => g.track === 'payload' || g.track === 'invariant'
  )
  const filteredGroups =
    trackFilter === 'all'
      ? ruleGroups
      : trackFilter === 'other'
        ? ruleGroups.filter(
            (g) => g.track === 'payload' || g.track === 'invariant'
          )
        : ruleGroups.filter((g) => g.track === trackFilter)

  return (
    <>
      <div className='grid gap-2.5 md:grid-cols-3'>
        {tracks.map((track) => (
          <div
            key={track.id}
            data-testid={`google-waf-track-${track.id}`}
            className='space-y-1.5 rounded-xl border border-border/70 bg-card px-3.5 py-3'
          >
            <div className='flex flex-wrap items-center justify-between gap-1.5'>
              <span
                className={cn(
                  'inline-flex items-center rounded-md border px-2 py-0.5 text-[11px] font-medium',
                  googleTrackTone(track.id)
                )}
              >
                {sanitizeGoogleUiText(track.name)}
              </span>
              <span className='rounded bg-muted/70 px-1.5 py-0.5 text-[10px] text-muted-foreground'>
                {track.code_protection === 'fenced_and_inline'
                  ? '保护围栏与行内代码'
                  : '保护围栏代码块'}
              </span>
            </div>
            <p className='text-[11px] text-muted-foreground'>
              {sanitizeGoogleUiText(track.scope)}
            </p>
            <p className='text-xs leading-5 text-foreground/85'>
              {sanitizeGoogleUiText(track.description)}
            </p>
          </div>
        ))}
      </div>

      <CatalogTrackTabs
        ariaLabel='按轨道筛选内置规则'
        panelIdPrefix='google-waf-tabpanel'
        value={trackFilter}
        onValueChange={onTrackFilterChange}
        tabs={[
          {
            id: 'all',
            tabId: 'google-waf-tab-all',
            label: `全部（${ruleGroups.length}）`,
          },
          ...tracks.map((track) => ({
            id: track.id,
            tabId: `google-waf-tab-${track.id}`,
            label: `${sanitizeGoogleUiText(track.name)}（${ruleGroups.filter((g) => g.track === track.id).length}）`,
          })),
          ...(hasOtherGroups
            ? [
                {
                  id: 'other',
                  tabId: 'google-waf-tab-other',
                  label: '载荷与不变量',
                },
              ]
            : []),
        ]}
        renderContent={() =>
          filteredGroups.map((group) => {
            const status = googleGroupStatus(group, config)
            const safeGroupId = group.id
              .replace(/antigravity/gi, 'official')
              .replace(/craggemini|crag/gi, 'google')
            return (
              <div
                key={group.id}
                data-testid={`google-waf-group-${safeGroupId}`}
                className='space-y-1.5 px-3.5 py-3'
              >
                <div className='flex flex-wrap items-center gap-2'>
                  <span className='text-xs font-medium text-foreground'>
                    {sanitizeGoogleUiText(group.title)}
                  </span>
                  <span
                    className={cn(
                      'inline-flex items-center rounded-md border px-1.5 py-0.5 text-[10px] font-medium',
                      googleTrackTone(group.track)
                    )}
                  >
                    {googleTrackLabel(group.track)}
                  </span>
                  {group.channels.map((ch) => (
                    <span
                      key={ch}
                      className='rounded-md bg-muted/70 px-1.5 py-0.5 text-[10px] text-muted-foreground'
                    >
                      {googleChannelLabel(ch)}
                    </span>
                  ))}
                  {status ? (
                    <span
                      className={cn(
                        'ml-auto inline-flex items-center rounded-full px-2 py-0.5 text-[10px] font-medium',
                        status.active
                          ? 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
                          : 'bg-muted text-muted-foreground'
                      )}
                    >
                      {status.label}
                    </span>
                  ) : null}
                </div>
                <p className='text-xs leading-5 text-muted-foreground'>
                  {sanitizeGoogleUiText(group.summary)}
                </p>
                {group.rule_ids.length > 0 ? (
                  <div className='flex flex-wrap items-center gap-1 pt-0.5'>
                    {group.rule_ids.map((ruleId) => (
                      <code
                        key={ruleId}
                        className='rounded bg-muted/60 px-1.5 py-0.5 font-mono text-[10px] text-foreground/80'
                      >
                        {sanitizeGoogleUiText(ruleId)}
                      </code>
                    ))}
                  </div>
                ) : null}
              </div>
            )
          })
        }
      />

      <div className='space-y-2 rounded-xl border border-ok-2/60 bg-ok-1/35 px-3.5 py-3 text-xs dark:bg-ok-1/25'>
        <div className='flex flex-wrap items-center gap-x-4 gap-y-1.5 text-ok-5'>
          {(catalog.invariants.google_direct_exempt ??
          catalog.invariants.google_direct_zero_antigravity_identity) ? (
            <span className='inline-flex items-center gap-1 font-medium'>
              <Check className='size-3.5' aria-hidden />
              Google API Key 直连已豁免 WAF（原样透传）
            </span>
          ) : null}
          {catalog.invariants.signed_thought_immutable ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              签名思考块不可变
            </span>
          ) : null}
          {catalog.invariants.kv_cache_prefix_stable ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              首轮缓存前缀稳定
            </span>
          ) : null}
          {catalog.invariants.fenced_code_protected ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              代码块保护
            </span>
          ) : null}
          {catalog.invariants.tool_name_and_schema_immutable ? (
            <span className='inline-flex items-center gap-1'>
              <Check className='size-3.5' aria-hidden />
              工具名与参数结构不可变
            </span>
          ) : null}
        </div>
        {catalog.relationship_note ? (
          <p className='text-[11px] leading-4 text-foreground/80'>
            {sanitizeGoogleUiText(catalog.relationship_note)}
          </p>
        ) : null}
      </div>
    </>
  )
}
