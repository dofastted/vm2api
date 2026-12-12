import { useQuery } from '@tanstack/react-query'
import {
  SESSION_IDLE_TTL_SECONDS_DEFAULT,
  SESSION_IDLE_TTL_SECONDS_MAX,
  SESSION_IDLE_TTL_SECONDS_MIN,
  TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS,
} from '@/types/panel-routing'
import {
  Brain,
  Check,
  Clock3,
  Database,
  History,
  KeyRound,
  Scaling,
  ShieldCheck,
} from 'lucide-react'
import {
  cacheTtlFromCompat,
  detectProxiedOfficialCcFromCompat,
} from '@/lib/cache-breakpoints'
import { Badge } from '@/components/ui/badge'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { SettingRow } from '@/components/setting-row'
import { OutboundReference } from './outbound-reference'
import {
  cchEnabledFromCompat,
  ccEntrypointFromCompat,
  countTokensEnabledFromCompat,
  countTokensModeFromCompat,
  cragDropForeignThinkingFromCompat,
  cragDropForeignThinkingToCompat,
  preservePrunedToolResultsFromCompat,
  sessionIdleTtlFromInference,
  thinkingDisplayFromCompat,
  toolResultPruneCacheMibFromCompat,
} from './protocol-authority'
import { outboundProfileQueryOptions } from './queries'
import { ChipGroup, PaneSection, StepperSetting } from './scheduler-controls'
import { TranslationPane } from './translation-pane'

type Block = Record<string, unknown>

/** Mirrors BLOCKABLE_CLIENTS in src/lib/identity/blocked-clients.mjs. */
const BLOCKABLE_CLIENTS: [string, string, string][] = [
  ['openclaw', 'OpenClaw', 'system 自述 OpenClaw 或带 mcp__openclaw__ 工具'],
  ['t3_code', 'T3 Code', 'system 带 T3 Code 运行标记或带 mcp__t3-code__ 工具'],
]

/** Mirrors `verifyOfficialClaudeCode` in src/lib/identity/official-cc-verifier.mjs. */
const CLAUDE_CODE_FINGERPRINT: [string, string][] = [
  ['UA 语法', 'claude-cli/x.y.z (external, <ep>)'],
  ['请求头', 'x-app + 8 项 Stainless JS + browser-access'],
  ['会话与身份', '非零 64-hex device_id + UUIDv4 session_id'],
  ['anthropic-beta', 'claude-code-20250219（辅助子类型除外）'],
  ['计费块', '首块锚定 fp3 摘要一致、拒绝 cch=00000'],
  ['工具白名单', '区分大小写官方 PascalCase / mcp__'],
  ['system 与克隆', '官方身份前缀，排除第三方仿冒/克隆'],
]

function autoCompactWindowValue(value: unknown) {
  const tokens = Number(value)
  if (tokens === 200_000 || tokens === 500_000 || tokens === 1_000_000)
    return String(tokens)
  return 'model'
}

export function ProtocolPane({
  compat,
  inference,
  oauth,
  onCompatChange,
  onInferenceChange,
  onOauthChange,
}: {
  compat: Block
  inference: Block
  oauth: Block
  onCompatChange: (next: Block) => void
  onInferenceChange: (patch: Block) => void
  onOauthChange: (next: Block) => void
}) {
  const strict = compat.claude_code_only === true
  const captchaSolver =
    oauth.captcha_solver &&
    typeof oauth.captcha_solver === 'object' &&
    !Array.isArray(oauth.captcha_solver)
      ? (oauth.captcha_solver as Block)
      : {}
  const clearCaptchaSolver = captchaSolver.clear_client_key === true
  const captchaKeySet =
    captchaSolver.client_key_set === true && !clearCaptchaSolver
  const countTokens = countTokensEnabledFromCompat(compat)
  const countTokensMode = countTokensModeFromCompat(compat)
  const relay = detectProxiedOfficialCcFromCompat(compat)
  const cch = cchEnabledFromCompat(compat)
  const preservePrunedTools = preservePrunedToolResultsFromCompat(compat)
  const toolPruneCacheMib = toolResultPruneCacheMibFromCompat(compat)
  const blockedClients =
    compat.blocked_clients &&
    typeof compat.blocked_clients === 'object' &&
    !Array.isArray(compat.blocked_clients)
      ? (compat.blocked_clients as Record<string, unknown>)
      : {}
  const outboundQuery = useQuery(outboundProfileQueryOptions())
  const lockedCliVersion =
    outboundQuery.data?.profile?.cli_version?.trim() || ''
  const lockedVersionLabel = lockedCliVersion
    ? `当前锁定版本（${lockedCliVersion}）`
    : '当前锁定版本'
  return (
    <div className='space-y-4'>
      <PaneSection
        icon={ShieldCheck}
        title='入站准入'
        desc='谁能调用 Claude。GPT 准入在 OpenAI 页。'
        aside={
          <Badge variant={strict ? 'default' : 'secondary'}>
            {strict ? 'Claude 仅限 Claude Code' : 'Claude 不限客户端'}
          </Badge>
        }
      >
        <div className='divide-y'>
          <SettingRow
            label='仅允许 Claude Code 家族请求'
            desc={
              strict
                ? '第三方客户端一律 403，返回“请使用 Claude 官方客户端”，不选号、不上游。'
                : '已关：第三方客户端放行，其 system 自动搬进首条 user，避开上游「Third-party apps」计费拒绝。'
            }
          >
            <Switch
              checked={strict}
              onCheckedChange={(on) =>
                onCompatChange({ ...compat, claude_code_only: on })
              }
              aria-label='仅允许 Claude Code 家族请求'
            />
          </SettingRow>
          <SettingRow
            label='识别中转来的官方 Claude Code'
            desc={
              relay
                ? 'UA 被改写时须通过锚定计费块 fp3 校验（拒绝 cch=00000）、官方 system、官方工具白名单与克隆排除；非桌面/SDK 入口或计费块缺失时还需非零 user_id。'
                : '已关：只认直连 Claude Code，中转流量按第三方处理。'
            }
          >
            <Switch
              checked={relay}
              onCheckedChange={(on) =>
                onCompatChange({ ...compat, detect_proxied_official_cc: on })
              }
              aria-label='识别中转来的官方 Claude Code'
            />
          </SettingRow>
          <SettingRow
            label='官方 Claude Code 家族透传'
            desc={
              compat.official_cc_passthrough === true
                ? `开：仅在非固定官方档（如 zero / custom / 池 passthrough）或豁免分类器下保留入站 system；在 official / official_full 档下始终剥离入站计费头与官方前缀并固定替换为${lockedVersionLabel}官方提示词。`
                : `关：官方家族也套用协议里的 system 档；在 official / official_full 档下始终固定替换为${lockedVersionLabel}官方提示词。`
            }
          >
            <Switch
              checked={compat.official_cc_passthrough === true}
              onCheckedChange={(on) =>
                onCompatChange({ ...compat, official_cc_passthrough: on })
              }
              aria-label='官方 Claude Code 家族透传'
            />
          </SettingRow>
          {BLOCKABLE_CLIENTS.map(([id, label, signature]) => {
            const on = blockedClients[id] === true
            return (
              <SettingRow
                key={id}
                label={`拦截 ${label}`}
                desc={
                  on
                    ? `开：识别为 ${label}（${signature}）的 Claude 请求在选号之前一律 403。注意这发生在第三方 system 搬移之前，等于主动放弃一条本来能成功的请求。`
                    : `已关（推荐）：${label} 按普通请求放行。它追加的 system 块会被搬到首个 user 轮次后正常服务，不会因第三方应用判定被上游拒绝。`
                }
              >
                <Switch
                  checked={on}
                  onCheckedChange={(next) =>
                    onCompatChange({
                      ...compat,
                      blocked_clients: { ...blockedClients, [id]: next },
                    })
                  }
                  aria-label={`拦截 ${label}`}
                />
              </SettingRow>
            )
          })}
          <SettingRow
            label='开放 count_tokens 入口'
            desc={
              countTokens
                ? '开（默认）：POST /v1/messages/count_tokens 与面板按实例的计数探测可用。只算 token，不绑定 sticky、不计费。'
                : '已关：上述两个入口返回 404。实现一直在，这个开关只决定是否放行。'
            }
          >
            <Switch
              checked={countTokens}
              onCheckedChange={(on) =>
                onCompatChange({ ...compat, count_tokens: on })
              }
              aria-label='开放 count_tokens 入口'
            />
          </SettingRow>
          <SettingRow
            label='count_tokens 校算模式'
            desc={
              countTokensMode === 'calibrated'
                ? '算法校算（默认）：转发上游计数并自动扣减网关注入的系统提示词与工具改写开销，返回调用方真实可用值；无该端点的协议或上游不支持时自动回退本地估算。'
                : countTokensMode === 'local'
                  ? '纯本地估算：不发起上游请求，直接使用 CJK 感知与结构化开销算法在本地计算 input_tokens，零上游延迟与配额消耗。'
                  : '上游原值透传：直接透传上游返回的原始 input_tokens（仅遵循预设遮罩配置），不支持时回退本地估算。'
            }
          >
            <ChipGroup
              label='count_tokens 校算模式'
              value={countTokensMode}
              options={[
                ['calibrated', '算法校算（推荐）'],
                ['local', '纯本地估算'],
                ['passthrough', '上游原值透传'],
              ]}
              onChange={(count_tokens_mode) =>
                onCompatChange({ ...compat, count_tokens_mode })
              }
            />
          </SettingRow>
        </div>
        <div className='space-y-3 pt-3'>
          <p className='text-xs text-muted-foreground'>
            {strict
              ? '官方流量判定、官方透传与「仅允许 Claude Code」共用同一套严格校验，直连须同时满足'
              : '官方流量判定与官方透传始终执行严格校验（开启「仅允许 Claude Code」后同样适用），直连须同时满足'}
          </p>
          <ul className='grid gap-x-4 gap-y-1.5 sm:grid-cols-2'>
            {CLAUDE_CODE_FINGERPRINT.map(([name, value]) => (
              <li key={name} className='flex min-w-0 items-start gap-2 text-xs'>
                <Check
                  className='mt-0.5 size-3.5 shrink-0 text-primary'
                  aria-hidden
                />
                <span className='min-w-0'>
                  <span className='font-medium'>{name}</span>{' '}
                  <span className='font-mono break-all text-muted-foreground'>
                    {value}
                  </span>
                </span>
              </li>
            ))}
          </ul>
          <p className='text-xs leading-5 text-muted-foreground'>
            未通过校验的伪装请求按第三方处理（system 搬移、工具名加 mcp__
            前缀，开启「仅允许 Claude Code」时直接 403）。OpenAI
            格式入口与健康探测不判官方；count_tokens 与 CLI quota
            探测须符合固定官方形态。面板测试与内部探测不受影响。
          </p>
        </div>
      </PaneSection>
      <PaneSection
        icon={Database}
        title='提示词缓存'
        desc='设置默认缓存写入时长，保持现有断点布局。'
      >
        <SettingRow
          label='默认缓存写入 TTL'
          desc='请求头、请求显式 TTL 与会话锁定值优先；system 模板中的显式 TTL 不变。'
        >
          <ChipGroup
            label='默认缓存写入 TTL'
            value={cacheTtlFromCompat(compat)}
            options={[
              ['5m', '5 分钟（5m）'],
              ['1h', '1 小时（1h）'],
            ]}
            onChange={(cache_ttl) => onCompatChange({ ...compat, cache_ttl })}
          />
        </SettingRow>
        <p className='text-xs leading-5 text-muted-foreground'>
          保存后作为新会话和自有缺省标记的
          TTL。已有会话锁定值不变，官方透传仍保留调用方断点及缺失 TTL。
        </p>
      </PaneSection>
      <PaneSection
        icon={History}
        title='工具调用历史'
        desc='在控制面内存中缓存历史工具输出原文，避免客户端自动裁剪旧工具结果导致上游 Prompt Cache 失效。仅托管账号池生效，API 直连不启用，服务重启后将随新请求重新建立缓存。'
        aside={
          <Badge variant={preservePrunedTools ? 'default' : 'secondary'}>
            {preservePrunedTools ? `已开 · ${toolPruneCacheMib} MiB` : '已关'}
          </Badge>
        }
      >
        <div className='divide-y'>
          <SettingRow
            label='保护被裁剪的工具调用历史'
            desc={
              preservePrunedTools
                ? '开：在同一 API Key、同一会话与完整历史前缀内，精确还原被客户端自动裁剪的旧工具结果原文以保持缓存命中。'
                : '已关：原样转发客户端裁剪后的工具结果历史，不写入进程内原文缓存。'
            }
          >
            <Switch
              checked={preservePrunedTools}
              onCheckedChange={(on) =>
                onCompatChange({ ...compat, preserve_pruned_tool_results: on })
              }
              aria-label='保护被裁剪的工具调用历史'
            />
          </SettingRow>
          <SettingRow
            label='历史缓存上限'
            desc='控制面进程内保存工具调用历史原文的总内存预算（默认 32 MiB；单会话上限 2 MiB，单工具文本 256 KiB，TTL 1 小时）。保存后热生效，无需重启控制面。'
          >
            <ChipGroup
              label='历史缓存上限'
              value={String(toolPruneCacheMib)}
              options={TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS.map((mib) => [
                String(mib),
                `${mib} MiB`,
              ])}
              onChange={(value) =>
                onCompatChange({
                  ...compat,
                  tool_result_prune_cache_mib: Number(value),
                })
              }
            />
          </SettingRow>
        </div>
      </PaneSection>
      <PaneSection
        icon={Database}
        title='出站入口'
        desc='统一设置计费头中的 cc_entrypoint 与出站 User-Agent；调用方自带的计费标识保持原样。'
      >
        <SettingRow
          label='cc_entrypoint'
          desc='仅作用于 cli-node / cli-hop 模式的请求头改写（完整 CRAG v2 原生 CLI 实例不使用该覆盖）。保存后写入各 Claude 实例并在下次请求生效。'
        >
          <ChipGroup
            label='cc_entrypoint'
            value={ccEntrypointFromCompat(compat)}
            options={[
              ['sdk-cli', 'sdk-cli'],
              ['cli', 'cli'],
            ]}
            onChange={(cc_entrypoint) =>
              onCompatChange({ ...compat, cc_entrypoint })
            }
          />
        </SettingRow>
      </PaneSection>
      <PaneSection
        icon={Brain}
        title='thinking 显示'
        desc='调用方打开 thinking 却要求隐藏时，出站改成返回摘要。计费不变。'
      >
        <SettingRow
          label='隐藏的 thinking 改为返回摘要'
          desc={
            thinkingDisplayFromCompat(compat) === 'summarized'
              ? '开：omitted、updates，以及默认隐藏的模型上没写 display 的请求，出站改成 summarized。'
              : '关：保留调用方的 display。updates 仍只在出站 beta 声明时保留，否则降成 omitted。'
          }
        >
          <Switch
            checked={thinkingDisplayFromCompat(compat) === 'summarized'}
            onCheckedChange={(on) =>
              onCompatChange({
                ...compat,
                thinking_display: on ? 'summarized' : 'passthrough',
              })
            }
            aria-label='隐藏的 thinking 改为返回摘要'
          />
        </SettingRow>
        <SettingRow
          label='CRAG 丢弃外来 thinking'
          desc={
            cragDropForeignThinkingFromCompat(compat) === 'all'
              ? '全部：不是本账号签发的块都丢（含签名无记录的）。签名记录不完整时（清库、记录开始前的老会话）会误丢本账号 thinking 并让提示缓存失效。'
              : cragDropForeignThinkingFromCompat(compat) === 'foreign_only'
                ? '仅他账号：只丢明确记在别账号名下的块；签名无记录的保留，切换实例后不必先撞一次签名 400。'
                : '关：原样重放调用方历史，等上游回 thinking 签名 400 再修。'
          }
        >
          <ChipGroup
            label='CRAG 丢弃外来 thinking'
            value={cragDropForeignThinkingFromCompat(compat)}
            options={[
              ['off', '关'],
              ['foreign_only', '仅他账号'],
              ['all', '全部'],
            ]}
            onChange={(mode) =>
              onCompatChange({
                ...compat,
                crag_drop_foreign_thinking: cragDropForeignThinkingToCompat(
                  mode as 'off' | 'foreign_only' | 'all'
                ),
              })
            }
          />
        </SettingRow>
      </PaneSection>
      <PaneSection
        icon={Scaling}
        title='Auto compact 窗口'
        desc='默认跟随请求模型。显式值替换模型窗口，请求里的 CLAUDE_CODE_AUTO_COMPACT_WINDOW 仍优先。'
      >
        <SettingRow
          label='窗口'
          desc='跟随模型时，以模型目录（model catalog）中各模型的默认上下文窗口为准（含默认 1M 的 4.6 / 4.7 / 5.x / Fable / Mythos 等模型）。'
        >
          <ChipGroup
            label='Auto compact 窗口'
            value={autoCompactWindowValue(compat.auto_compact_window)}
            options={[
              ['model', '跟随模型'],
              ['200000', '200K'],
              ['500000', '500K'],
              ['1000000', '1M'],
            ]}
            onChange={(value) =>
              onCompatChange({
                ...compat,
                auto_compact_window: value === 'model' ? null : Number(value),
              })
            }
          />
        </SettingRow>
      </PaneSection>
      <PaneSection
        icon={Clock3}
        title='CCH 统一附加'
        desc='仅作用于 cli-node / cli-hop 模式出站计费头的 cch 校验字段（完整 CRAG v2 实例由原生 CLI 自行生成）。开启后缺失时自动补全，不区分试用或订阅账号。'
      >
        <SettingRow
          label='强制附加 CCH'
          desc={
            cch
              ? '开：在 cli-node / cli-hop 出站时补齐 cch 字段；保存后热写入各实例配置，无需重启客户端。'
              : '关：在 cli-node / cli-hop 出站时固定发送 cch=00000;（5 个 0），不计算摘要。'
          }
        >
          <Switch
            checked={cch}
            onCheckedChange={(on) =>
              onCompatChange({ ...compat, cch_enabled: on })
            }
            aria-label='强制附加 CCH'
          />
        </SettingRow>
      </PaneSection>
      <PaneSection
        icon={Clock3}
        title='原生 CLI 空闲回收'
        desc='仅控制 cli-node / cli-hop 原生 CLI 实例的空闲进程回收（完整 CRAG v2 实例不按此项回收空闲会话）。此项独立于「流空闲超时」及粘性绑定 TTL。'
      >
        <StepperSetting
          id='inference-session-idle-ttl'
          label='实例空闲超时'
          desc='从最后一次请求完成后开始计时，进行中的会话不会被回收；完整 CRAG v2 实例不按此项回收空闲会话。保存后热生效，无需重启内核。'
          value={sessionIdleTtlFromInference(inference)}
          min={SESSION_IDLE_TTL_SECONDS_MIN}
          max={SESSION_IDLE_TTL_SECONDS_MAX}
          unit='秒'
          fallback={SESSION_IDLE_TTL_SECONDS_DEFAULT}
          onChange={(value) =>
            onInferenceChange({ session_idle_ttl_seconds: value })
          }
        />
      </PaneSection>
      <PaneSection
        icon={KeyRound}
        title='Setup Token hCaptcha'
        desc='可选 YesCaptcha 兼容服务。仅授权登录遇到 missing_client_attestation 时解码，并用同一 PKCE/state 重试一次；普通 OAuth 和其他错误不调用。'
        aside={
          <Badge variant={captchaKeySet ? 'default' : 'secondary'}>
            {captchaKeySet ? '已配置' : '未配置'}
          </Badge>
        }
      >
        <div className='divide-y'>
          <SettingRow
            label='解码服务 URL'
            desc='服务根地址，helper 分别请求 /createTask 和 /getTaskResult；单次挑战最多等待 120 秒。'
          >
            <Input
              aria-label='hCaptcha 解码服务 URL'
              className='w-full min-w-56 sm:w-80'
              type='url'
              placeholder='https://solver.example'
              disabled={clearCaptchaSolver}
              value={String(captchaSolver.base_url || '')}
              onChange={(event) =>
                onOauthChange({
                  ...oauth,
                  captcha_solver: {
                    ...captchaSolver,
                    base_url: event.target.value,
                  },
                })
              }
            />
          </SettingRow>
          <SettingRow
            label='解码服务 client key'
            desc={
              captchaKeySet
                ? '已保存；留空保留现有 key，输入新值则替换。管理 API 不回显明文。'
                : '仅在缺少 client attestation 时使用；保存后不再回显。'
            }
          >
            <Input
              aria-label='hCaptcha 解码服务 client key'
              className='w-full min-w-56 sm:w-80'
              type='password'
              autoComplete='new-password'
              placeholder={
                captchaKeySet ? '已保存，留空不改' : 'YesCaptcha client key'
              }
              disabled={clearCaptchaSolver}
              value={String(captchaSolver.client_key || '')}
              onChange={(event) =>
                onOauthChange({
                  ...oauth,
                  captcha_solver: {
                    ...captchaSolver,
                    client_key: event.target.value,
                  },
                })
              }
            />
          </SettingRow>
          {captchaKeySet || captchaSolver.base_url || clearCaptchaSolver ? (
            <SettingRow
              label='停用并清除解码配置'
              desc='同时清空 URL 和已保存 key；未配置时缺少 attestation 仍返回原错误。'
            >
              <Switch
                checked={clearCaptchaSolver}
                aria-label='停用并清除 hCaptcha 解码配置'
                onCheckedChange={(clear) =>
                  onOauthChange({
                    ...oauth,
                    captcha_solver: {
                      ...captchaSolver,
                      base_url: clear ? '' : captchaSolver.base_url,
                      client_key: '',
                      client_key_set: clear ? false : captchaKeySet,
                      clear_client_key: clear,
                    },
                  })
                }
              />
            </SettingRow>
          ) : null}
        </div>
      </PaneSection>

      <TranslationPane />
      <OutboundReference />
    </div>
  )
}
