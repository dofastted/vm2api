import { useState } from 'react'
import type { PoolStrategy } from '@/types/panel-routing'
import type { OpenAIQuotaPolicy } from '@/types/panel-vm'
import {
  AlertTriangle,
  Fingerprint,
  Info,
  Layers,
  ShieldCheck,
  Waypoints,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { SettingRow } from '@/components/setting-row'
import { OpenaiQuotaSection } from './openai-quota-section'
import {
  BUILTIN_CODEX_CLIENT_VERSION,
  DEFAULT_CODEX_USER_AGENT as DEFAULT_USER_AGENT,
  codexCatalogVersionError,
  inspectCodexUserAgent,
  normalizeOptionalPoolStrategy,
} from './routing-draft'
import {
  ChipGroup,
  PaneSection,
  handleRovingKeyDown,
} from './scheduler-controls'

type Block = Record<string, unknown>
type Transport = 'prefer_websocket' | 'http'
type OpenaiStrategyChoice = 'inherit' | PoolStrategy

const OPENAI_STRATEGY_OPTIONS: readonly {
  id: OpenaiStrategyChoice
  title: string
  desc: string
}[] = [
  {
    id: 'inherit',
    title: '跟随全局',
    desc: '未单独覆盖时沿用「账号池」配置的默认策略。',
  },
  {
    id: 'balanced',
    title: '平衡',
    desc: '同优先级内按权重加权平滑分摊负载，避免单槽过快触线。',
  },
  {
    id: 'fill',
    title: '填充',
    desc: '同优先级内优先按高权重填满热账号，减少空闲账号唤醒。',
  },
  {
    id: 'cache_first',
    title: '缓存优先',
    desc: '同优先级内优先复用本机/会话热缓存账号，未命中再按权重分配。',
  },
]

const TRANSPORT_OPTIONS: [Transport, string][] = [
  ['prefer_websocket', '优先 WebSocket'],
  ['http', '仅 HTTP'],
]

function asBlock(value: unknown): Block {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Block)
    : {}
}

function codexClient(codex: Block, key: string) {
  const clients = asBlock(codex.clients)
  return clients[key] === 'allow'
}

function CodexCatalogVersionRow({
  value,
  saving,
  onChange,
}: {
  value: unknown
  saving?: boolean
  onChange: (next: string) => void
}) {
  const [focused, setFocused] = useState(false)
  const err = codexCatalogVersionError(value)
  const showErr = !focused && Boolean(err)
  return (
    <div className='space-y-1.5 py-3'>
      <SettingRow
        label='Codex 目录客户端版本'
        desc='auto 取官方 @openai/codex 版本并缓存；网络不可用且没有缓存时回退到 0.180.0。也可填写语义版本号（如 0.170.0），失焦或保存时若为空自动恢复 auto。'
      >
        <Input
          className='w-32'
          maxLength={20}
          value={value == null ? 'auto' : String(value)}
          placeholder='auto'
          disabled={saving}
          aria-label='Codex 目录客户端版本'
          aria-invalid={showErr}
          aria-describedby={showErr ? 'codex-catalog-version-error' : undefined}
          onFocus={() => setFocused(true)}
          onChange={(e) => onChange(e.target.value)}
          onBlur={(e) => {
            setFocused(false)
            onChange(e.target.value.trim() || 'auto')
          }}
        />
      </SettingRow>
      {showErr ? (
        <p
          id='codex-catalog-version-error'
          aria-live='polite'
          className='text-xs text-destructive'
        >
          {err}
        </p>
      ) : null}
    </div>
  )
}

export function OpenaiPane({
  websocket,
  codex,
  onWebsocketChange,
  onCodexChange,
  saving = false,
  pending = false,
  pendingQuotaCards,
}: {
  websocket: Block
  codex: Block
  onWebsocketChange: (next: Block) => void
  onCodexChange: (next: Block) => void
  saving?: boolean
  pending?: boolean
  pendingQuotaCards?: Partial<
    Record<'strategy' | 'gates' | 'concurrency' | 'rpm' | 'sessions', boolean>
  >
}) {
  const routeOn = codex.enabled !== false
  const globalWs = asBlock(websocket).enabled !== false
  const gptWs = asBlock(codex.websocket).enabled !== false
  const wsLive = globalWs && gptWs
  const features = asBlock(codex.client_features)
  const analytics = asBlock(codex.analytics)
  const convert = asBlock(codex.convert)
  const transport: Transport =
    codex.upstream_transport === 'http' ? 'http' : 'prefer_websocket'
  const quota = asBlock(codex.quota) as Partial<OpenAIQuotaPolicy>
  const codexPool = asBlock(codex.pool)
  const strategyChoice: OpenaiStrategyChoice =
    normalizeOptionalPoolStrategy(codexPool.strategy) ?? 'inherit'
  const responsesOn =
    asBlock(asBlock(codex.protocols)['openai.responses']).enabled !== false
  const uaNotice = inspectCodexUserAgent(codex.user_agent)

  const update = (patch: Block) => onCodexChange({ ...codex, ...patch })
  const setOpenaiStrategy = (next: OpenaiStrategyChoice) => {
    if (next === 'inherit') {
      update({ pool: { ...codexPool, strategy: null } })
      return
    }
    update({ pool: { ...codexPool, strategy: next } })
  }
  const setClient = (key: string, allow: boolean) =>
    update({
      clients: {
        ...asBlock(codex.clients),
        [key]: allow ? 'allow' : 'reject',
      },
    })

  return (
    <div className='space-y-4'>
      <PaneSection
        icon={Waypoints}
        title='传输'
        desc='推理 WebSocket 与上游传输。总闸或 GPT 子闸任一关闭时强制 HTTP，并拒绝入站 WS。'
        aside={
          <Badge variant={wsLive ? 'default' : 'secondary'}>
            {wsLive ? '推理 WS 开' : '强制 HTTP'}
          </Badge>
        }
      >
        <div className='divide-y'>
          <SettingRow
            label='全局推理 WebSocket'
            desc='推理入站与上游 WS 总闸。关闭后全部推理走 HTTP，并拒绝入站 WS。不影响终端或集群 WebSocket。'
          >
            <Switch
              checked={globalWs}
              disabled={saving}
              onCheckedChange={(enabled) =>
                onWebsocketChange({ ...websocket, enabled })
              }
              aria-label='全局推理 WebSocket'
            />
          </SettingRow>
          <SettingRow
            label='GPT WebSocket'
            desc={
              globalWs
                ? 'GPT 推理 WS 子闸。关闭后 GPT 走 HTTP，并拒绝入站 WS。'
                : '当前值保留。总闸已关，GPT 即使打开也强制 HTTP。'
            }
          >
            <Switch
              checked={gptWs}
              disabled={saving}
              onCheckedChange={(enabled) =>
                update({
                  websocket: { ...asBlock(codex.websocket), enabled },
                })
              }
              aria-label='GPT WebSocket'
            />
          </SettingRow>
          <SettingRow
            label='上游传输'
            desc={
              wsLive
                ? '默认优先 WebSocket；选仅 HTTP 时固定走 HTTP/SSE。'
                : `已保存「${transport === 'http' ? '仅 HTTP' : '优先 WebSocket'}」，总闸或 GPT 子闸关闭期间实际强制 HTTP，不改草稿。`
            }
          >
            <ChipGroup
              label='上游传输'
              value={transport}
              options={TRANSPORT_OPTIONS}
              disabled={saving || !wsLive}
              onChange={(upstream_transport) => update({ upstream_transport })}
            />
          </SettingRow>
        </div>
      </PaneSection>

      <PaneSection
        icon={ShieldCheck}
        title='协议准入'
        desc={
          routeOn
            ? '谁能调用 GPT，以及 gpt-* 进 codex-kernel 的入口。'
            : '已关：gpt-* 请求 4xx，不回落 Claude。'
        }
        aside={
          <Switch
            checked={routeOn}
            disabled={saving}
            onCheckedChange={(enabled) => update({ enabled })}
            aria-label='启用 GPT 路由'
          />
        }
      >
        <div
          className={cn(
            'space-y-6 transition-opacity duration-200',
            !routeOn && 'opacity-55'
          )}
        >
          <section className='min-w-0 space-y-2'>
            <h4 className='text-xs font-medium text-muted-foreground'>
              客户端
            </h4>
            <div className='divide-y'>
              <SettingRow label='官方 Codex 客户端'>
                <Switch
                  checked={codexClient(codex, 'official_codex')}
                  disabled={saving}
                  onCheckedChange={(allow) =>
                    setClient('official_codex', allow)
                  }
                  aria-label='允许官方 Codex 客户端'
                />
              </SettingRow>
              <SettingRow label='OpenAI 兼容客户端'>
                <Switch
                  checked={codexClient(codex, 'openai_compatible')}
                  disabled={saving}
                  onCheckedChange={(allow) =>
                    setClient('openai_compatible', allow)
                  }
                  aria-label='允许 OpenAI 兼容客户端'
                />
              </SettingRow>
              <SettingRow
                label='拒绝 Claude Code 客户端'
                desc='GPT 槽不走 Claude Code。'
              >
                <Switch
                  checked={!codexClient(codex, 'claude_code')}
                  disabled={saving}
                  onCheckedChange={(reject) =>
                    setClient('claude_code', !reject)
                  }
                  aria-label='GPT 模型拒绝 Claude Code 客户端'
                />
              </SettingRow>
            </div>
          </section>
          <section className='min-w-0 space-y-2'>
            <h4 className='text-xs font-medium text-muted-foreground'>入口</h4>
            <div className='divide-y'>
              <SettingRow
                label='官方 Codex 请求体透传'
                desc={
                  codex.official_passthrough !== false
                    ? '开：仅经校验的官方 Codex CLI /v1/responses 请求体走透传快路径（仍剥离身份字段并重建会话）；第三方与跨协议一律走 IR 归一化。'
                    : '关：官方 Codex 客户端也强制走统一 IR 归一与字段裁剪，不透传原始请求体。'
                }
              >
                <Switch
                  checked={codex.official_passthrough !== false}
                  disabled={saving}
                  onCheckedChange={(official_passthrough) =>
                    update({ official_passthrough })
                  }
                  aria-label='官方 Codex 请求体透传'
                />
              </SettingRow>
              <SettingRow label='/v1/responses' desc='ChatGPT native。'>
                <Switch
                  checked={responsesOn}
                  disabled={saving}
                  onCheckedChange={(on) =>
                    update({
                      protocols: {
                        ...asBlock(codex.protocols),
                        'openai.responses': { mode: 'native', enabled: on },
                      },
                    })
                  }
                  aria-label='/v1/responses'
                />
              </SettingRow>
              <SettingRow label='Chat 转 Codex Responses'>
                <Switch
                  checked={convert.chat_to_codex !== false}
                  disabled={saving}
                  onCheckedChange={(chat_to_codex) =>
                    update({ convert: { ...convert, chat_to_codex } })
                  }
                  aria-label='Chat 转 Codex Responses'
                />
              </SettingRow>
              <SettingRow label='Completions 转 Codex'>
                <Switch
                  checked={convert.completions_to_codex !== false}
                  disabled={saving}
                  onCheckedChange={(completions_to_codex) =>
                    update({
                      convert: { ...convert, completions_to_codex },
                    })
                  }
                  aria-label='Completions 转 Codex'
                />
              </SettingRow>
            </div>
          </section>
        </div>
      </PaneSection>

      <PaneSection
        icon={Layers}
        title='OpenAI 主池调度策略'
        desc='控制 OpenAI（Codex）主池同优先级内的账号选择方式（routing.codex.pool.strategy）；受限账号保留在可用池内自动沉底。'
        aside={
          pendingQuotaCards?.strategy ? (
            <Badge variant='secondary'>待保存</Badge>
          ) : null
        }
      >
        <div
          role='radiogroup'
          aria-label='OpenAI 调度策略'
          className='grid gap-3 sm:grid-cols-2 xl:grid-cols-4'
        >
          {OPENAI_STRATEGY_OPTIONS.map((item, index) => {
            const selected = item.id === strategyChoice
            return (
              <button
                key={item.id}
                type='button'
                role='radio'
                aria-checked={selected}
                tabIndex={saving ? undefined : selected ? 0 : -1}
                disabled={saving}
                onClick={() => setOpenaiStrategy(item.id)}
                onKeyDown={(event) =>
                  handleRovingKeyDown(
                    event,
                    OPENAI_STRATEGY_OPTIONS,
                    index,
                    (next) => setOpenaiStrategy(next.id),
                    { isDisabled: () => saving }
                  )
                }
                className={cn(
                  'flex cursor-pointer flex-col gap-1.5 rounded-lg border p-3 text-left transition-colors duration-150 outline-none focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50',
                  selected
                    ? 'border-primary bg-primary/5 ring-1 ring-primary/30'
                    : 'hover:border-primary/40 hover:bg-accent/40'
                )}
              >
                <div className='flex items-center justify-between gap-2'>
                  <span className='text-sm font-semibold'>{item.title}</span>
                  <span
                    aria-hidden
                    className={cn(
                      'grid size-4 place-items-center rounded-full border',
                      selected ? 'border-primary' : 'border-muted-foreground/40'
                    )}
                  >
                    {selected ? (
                      <span className='size-2 rounded-full bg-primary' />
                    ) : null}
                  </span>
                </div>
                <p className='text-xs leading-5 text-muted-foreground'>
                  {item.desc}
                </p>
              </button>
            )
          })}
        </div>
      </PaneSection>

      <OpenaiQuotaSection
        quota={quota}
        saving={saving}
        pending={pending}
        pendingCards={pendingQuotaCards}
        onChange={(patch) =>
          update({
            quota: {
              ...asBlock(codex.quota),
              ...patch,
            },
          })
        }
      />

      <PaneSection
        icon={Fingerprint}
        title='客户端画像'
        desc='上游 User-Agent、安装标识与运行环境 Analytics 各自独立；后两项默认关闭。'
      >
        <div className='divide-y'>
          <SettingRow
            label='安装标识元数据'
            desc='默认关闭。显式打开后才在推理请求上送槽位持久安装 UUID 和会话 client_metadata，不发送 vm.device_id 原始指纹，也不是独立指纹上传。'
          >
            <Switch
              checked={features.enabled === true}
              disabled={saving}
              onCheckedChange={(enabled) =>
                update({
                  client_features: { ...features, enabled },
                })
              }
              aria-label='安装标识元数据'
            />
          </SettingRow>
          <SettingRow
            label='运行环境 Analytics 上报'
            desc='默认关闭。打开后对 kernel 观察到的每个会话独立 POST 一次官方 codex_thread_initialized（/backend-api/codex/analytics-events/events）：真实 kernel 版本、所选 VM 内采集的系统、系统版本、架构、会话标识、模型与秒级时间。先对槽位采集身份；缺少 VM 特征时不发送，不回退控制面宿主或下游电脑。此事件没有 turn_id，也不含 prompt、文件、主机名或 MAC。与安装标识无关。'
          >
            <Switch
              checked={analytics.enabled === true}
              disabled={saving}
              onCheckedChange={(enabled) =>
                update({
                  analytics: { ...analytics, enabled },
                })
              }
              aria-label='运行环境 Analytics 上报'
            />
          </SettingRow>
          <CodexCatalogVersionRow
            value={codex.catalog_client_version}
            saving={saving}
            onChange={(catalog_client_version) =>
              update({ catalog_client_version })
            }
          />
          <div className='space-y-2 py-3'>
            <div className='space-y-0.5'>
              <Label htmlFor='codex-user-agent'>上游 User-Agent</Label>
              <p className='text-xs text-muted-foreground'>
                手动填写优先覆盖；留空或填 {DEFAULT_USER_AGENT}{' '}
                使用内核内置版本。失焦或保存时若为空会自动恢复{' '}
                {DEFAULT_USER_AGENT}。
              </p>
            </div>
            <Input
              id='codex-user-agent'
              className='w-full min-w-0 font-mono text-xs'
              value={
                codex.user_agent == null
                  ? DEFAULT_USER_AGENT
                  : String(codex.user_agent)
              }
              placeholder={DEFAULT_USER_AGENT}
              disabled={saving}
              spellCheck={false}
              autoComplete='off'
              aria-label='上游 User-Agent'
              onChange={(e) => update({ user_agent: e.target.value })}
              onBlur={(e) => {
                const trimmed = e.target.value.trim()
                update({
                  user_agent:
                    !trimmed || trimmed.toLowerCase() === 'auto'
                      ? DEFAULT_USER_AGENT
                      : trimmed,
                })
              }}
            />
            {uaNotice.kind !== 'auto' ? (
              <Alert
                role={uaNotice.kind === 'stale_override' ? 'alert' : 'status'}
                className={
                  uaNotice.kind === 'stale_override'
                    ? 'border-amber-500/50 bg-amber-500/10 text-amber-900 dark:text-amber-200'
                    : 'bg-muted/40'
                }
              >
                {uaNotice.kind === 'stale_override' ? (
                  <AlertTriangle className='size-4 text-amber-600 dark:text-amber-400' />
                ) : (
                  <Info className='size-4 text-muted-foreground' />
                )}
                <AlertTitle>
                  {uaNotice.kind === 'stale_override'
                    ? `检测到旧版本 User-Agent 手填覆盖（${uaNotice.version} < ${BUILTIN_CODEX_CLIENT_VERSION}）`
                    : '已启用自定义 User-Agent 手填覆盖'}
                </AlertTitle>
                <AlertDescription
                  className={cn(
                    'space-y-2',
                    uaNotice.kind === 'stale_override' &&
                      'text-amber-900/90 dark:text-amber-200/90'
                  )}
                >
                  <p>
                    {uaNotice.kind === 'stale_override' ? (
                      <>
                        当前手填值解析版本为 <code>{uaNotice.version}</code>
                        ，低于内置默认版本{' '}
                        <code>{BUILTIN_CODEX_CLIENT_VERSION}</code>
                        。该手填值会跨版本持久化并覆盖新默认值，可能导致{' '}
                        <code>gpt-6.3-astra</code> 等新模型不可用或被上游拒绝。
                      </>
                    ) : uaNotice.version ? (
                      <>
                        当前手填值解析版本为 <code>{uaNotice.version}</code>
                        （不低于当前内置默认版本{' '}
                        <code>{BUILTIN_CODEX_CLIENT_VERSION}</code>
                        ），但仍属于持久化手动覆盖，后续版本升级时不会自动跟随新默认值。
                      </>
                    ) : (
                      <>
                        当前已持久化手动 User-Agent
                        覆盖，后续版本升级时不会自动跟随内置默认版本（当前内置{' '}
                        <code>{BUILTIN_CODEX_CLIENT_VERSION}</code>）。
                      </>
                    )}
                  </p>
                  <div>
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      disabled={saving}
                      onClick={() => update({ user_agent: DEFAULT_USER_AGENT })}
                    >
                      恢复 {DEFAULT_USER_AGENT}
                    </Button>
                  </div>
                </AlertDescription>
              </Alert>
            ) : null}
          </div>
        </div>
      </PaneSection>
    </div>
  )
}
