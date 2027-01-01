import { useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import {
  type ClaudeTranslationConfig,
  type ClaudeTranslationMode,
  type ClaudeTranslationPlugin,
  type ClaudeTranslationRules,
} from '@/types/panel-plugins'
import { Languages, RefreshCw, RotateCcw, Save } from 'lucide-react'
import { toast } from 'sonner'
import { slotActionLabel } from '@/lib/vm-kind'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { maskApiKeyItem } from '@/features/keys/key-format'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'
import { translationModeLabels } from './claude-translation-modes'
import {
  type ClaudeTranslationPatch,
  type ClaudeTranslationPreview,
  pluginDetailQueryOptions,
  previewClaudeTranslation,
  updateClaudeTranslation,
} from './queries'

/** A direction, its name and the sample the test box starts from. */
const directions = {
  'zh-en': [
    translationModeLabels['zh-en'],
    '继续优化登录接口，不要修改数据库。',
  ],
  'en-zh': [
    translationModeLabels['en-zh'],
    'Improve the login API without changing the database.',
  ],
  s2t: [translationModeLabels.s2t, '检查软件的运行时错误和内存使用情况。'],
  t2s: [translationModeLabels.t2s, '檢查軟體的執行階段錯誤與記憶體用量。'],
} as const satisfies Record<ClaudeTranslationMode, readonly [string, string]>

const isLocal = (mode: ClaudeTranslationMode) =>
  mode === 's2t' || mode === 't2s'

type RuleSettings = Pick<
  ClaudeTranslationConfig,
  'mode' | 'rule_scope' | 'rule_fallback' | 'api_key_rules' | 'account_rules'
>

/** Every direction a request can take under these settings. */
function modesInUse(c: RuleSettings): ClaudeTranslationMode[] {
  if (c.rule_scope === 'global') return [c.mode]
  const rules = c.rule_scope === 'account' ? c.account_rules : c.api_key_rules
  const modes = Object.values(rules).filter((rule) => rule !== 'off')
  return c.rule_fallback === 'global' ? [c.mode, ...modes] : modes
}

const needsProvider = (
  c: RuleSettings & Pick<Draft, 'translate_replies' | 'english_fallback'>
) =>
  modesInUse(c).some(
    (mode) => !isLocal(mode) || (c.translate_replies && c.english_fallback)
  )

/** `[field, label, min, max]`; a price takes any value, the others whole numbers. */
const numberFields = [
  ['timeout_ms', '单次尝试超时（毫秒）', 500, 50000],
  ['max_retries', '失败后最多重试次数', 0, 2],
  ['input_price', '输入单价（元 / 百万 tokens）', 0, 1000000],
  ['output_price', '输出单价（元 / 百万 tokens）', 0, 1000000],
] as const
/** Read only while the adaptive budget is on. */
const budgetFields = [
  ['prompt_window_ms', '翻译时间窗上限（毫秒，0 = 沿用网关时限）', 0, 600000],
  ['reply_reserve_ms', '为 Claude 首次响应预留（毫秒）', 1000, 120000],
] as const
type NumberField = (typeof numberFields)[number][0]
type BudgetField = (typeof budgetFields)[number][0]

type Draft = {
  mode: ClaudeTranslationMode
  on_failure: ClaudeTranslationConfig['on_failure']
  model: string
  api_base: string
  protocol: ClaudeTranslationConfig['protocol']
  rule_scope: ClaudeTranslationConfig['rule_scope']
  rule_fallback: ClaudeTranslationConfig['rule_fallback']
  api_key_rules: ClaudeTranslationRules
  account_rules: ClaudeTranslationRules
  adaptive_prompt: boolean
  split_prompt: boolean
  translate_replies: boolean
  final_only: boolean
  english_fallback: boolean
} & Record<NumberField | BudgetField, string>

function toDraft(config: ClaudeTranslationConfig): Draft {
  return {
    mode: config.mode,
    on_failure: config.on_failure,
    model: config.model,
    api_base: config.api_base,
    protocol: config.protocol,
    rule_scope: config.rule_scope,
    rule_fallback: config.rule_fallback,
    api_key_rules: config.api_key_rules,
    account_rules: config.account_rules,
    adaptive_prompt: config.adaptive_prompt,
    split_prompt: config.split_prompt,
    translate_replies: config.translate_replies,
    final_only: config.final_only ?? false,
    english_fallback: config.english_fallback,
    timeout_ms: String(config.timeout_ms),
    max_retries: String(config.max_retries),
    input_price: String(config.input_price),
    output_price: String(config.output_price),
    prompt_window_ms: String(config.prompt_window_ms),
    reply_reserve_ms: String(config.reply_reserve_ms),
  }
}

/** The form as a patch; the server checks every field. */
function toPatch(draft: Draft): ClaudeTranslationPatch {
  return {
    mode: draft.mode,
    on_failure: draft.on_failure,
    model: draft.model.trim(),
    api_base: draft.api_base.trim(),
    protocol: draft.protocol,
    rule_scope: draft.rule_scope,
    rule_fallback: draft.rule_fallback,
    api_key_rules: draft.api_key_rules,
    account_rules: draft.account_rules,
    adaptive_prompt: draft.adaptive_prompt,
    split_prompt: draft.split_prompt,
    translate_replies: draft.translate_replies,
    final_only: draft.final_only,
    english_fallback: draft.english_fallback,
    timeout_ms: Number(draft.timeout_ms),
    max_retries: Number(draft.max_retries),
    input_price: Number(draft.input_price),
    output_price: Number(draft.output_price),
    prompt_window_ms: Number(draft.prompt_window_ms),
    reply_reserve_ms: Number(draft.reply_reserve_ms),
  }
}

function keySourceLabel(config: ClaudeTranslationConfig): string {
  switch (config.key_source) {
    case 'database':
      return config.key_locked ? '已保存，但无法解密' : '已加密保存'
    case 'environment':
      return '环境变量 DEEPSEEK_API_KEY'
    default:
      return '未设置'
  }
}

function Stat({
  label,
  value,
  hint,
}: {
  label: string
  value: ReactNode
  hint?: ReactNode
}) {
  return (
    <div className='rounded-lg border px-3 py-2'>
      <div className='text-xs text-muted-foreground'>{label}</div>
      <div className='mt-1 font-mono text-lg font-semibold tabular-nums'>
        {value}
      </div>
      {hint ? (
        <div className='text-xs text-muted-foreground'>{hint}</div>
      ) : null}
    </div>
  )
}

function NumberFieldInput({
  field,
  label,
  min,
  max,
  value,
  disabled,
  onChange,
}: {
  field: NumberField | BudgetField
  label: string
  min: number
  max: number
  value: string
  disabled?: boolean
  onChange: (field: NumberField | BudgetField, value: string) => void
}) {
  const id = `claude-translation-${field}`
  return (
    <div className='space-y-1.5'>
      <Label htmlFor={id}>{label}</Label>
      <Input
        id={id}
        type='number'
        min={min}
        max={max}
        step={field.endsWith('_price') ? 'any' : 1}
        disabled={disabled}
        value={value}
        onChange={(e) => onChange(field, e.target.value)}
      />
    </div>
  )
}

const selectClass = 'h-9 w-full rounded-md border bg-background px-3 text-sm'

/** One row per key or account; a row without a rule follows the fallback. */
function RuleList({
  scope,
  rules,
  onChange,
}: {
  scope: 'api_key' | 'account'
  rules: ClaudeTranslationRules
  onChange: (rules: ClaudeTranslationRules) => void
}) {
  const account = scope === 'account'
  const keys = useQuery({ ...apiKeysQueryOptions(), enabled: !account })
  const vms = useQuery({ ...vmsListQueryOptions(), enabled: account })
  const source = account ? vms : keys
  const known = account
    ? (vms.data?.items ?? [])
        .filter(
          (vm) => !vm.gemini && (vm.platform || 'anthropic') === 'anthropic'
        )
        .map((vm) => ({
          id: vm.id,
          name: slotActionLabel(vm),
          detail: vm.email || vm.id,
        }))
    : (keys.data?.keys ?? []).map((item) => ({
        id: item.id,
        name: item.name || '未命名 Key',
        detail: maskApiKeyItem({ ...item, key: undefined }),
      }))
  // A rule whose key or account is gone stays visible, so that it can be removed.
  const gone = source.data
    ? Object.keys(rules)
        .filter((id) => !known.some((row) => row.id === id))
        .map((id) => ({ id, name: id, detail: '已删除或不可见' }))
    : []
  const rows = [...known, ...gone]
  if (source.isError) {
    return <p className='text-destructive'>列表加载失败，刷新后重试。</p>
  }
  if (!source.data) return <p className='text-muted-foreground'>正在加载…</p>
  if (rows.length === 0) {
    return <p className='text-muted-foreground'>没有可设置的项目。</p>
  }
  return (
    <div className='max-h-72 space-y-2 overflow-y-auto'>
      {rows.map((row) => (
        <div key={row.id} className='grid items-center gap-2 sm:grid-cols-2'>
          <div className='min-w-0 truncate'>
            {row.name}
            <span className='ml-2 text-xs text-muted-foreground'>
              {row.detail}
            </span>
          </div>
          <select
            aria-label={`${row.name} 的翻译方向`}
            className={selectClass}
            value={rules[row.id] ?? ''}
            onChange={(e) => {
              const next = { ...rules }
              if (e.target.value) {
                next[row.id] = e.target.value as ClaudeTranslationMode | 'off'
              } else {
                delete next[row.id]
              }
              onChange(next)
            }}
          >
            <option value=''>未单独设置</option>
            <option value='off'>不翻译</option>
            {Object.entries(directions).map(([mode, [label]]) => (
              <option key={mode} value={mode}>
                {label}
              </option>
            ))}
          </select>
        </div>
      ))}
    </div>
  )
}

/** `claude-translation` on the plugins page. */
export function ClaudeTranslationPanel({
  plugin,
}: {
  plugin: ClaudeTranslationPlugin
}) {
  // The form starts over, typed key dropped, only when the saved settings change: switching the
  // plugin on or off, or a counter moving, must not drop what the administrator is typing.
  return (
    <TranslationSettings
      key={JSON.stringify(toDraft(plugin.config))}
      plugin={plugin}
    />
  )
}

function TranslationSettings({ plugin }: { plugin: ClaudeTranslationPlugin }) {
  const qc = useQueryClient()
  const [draft, setDraft] = useState<Draft>(() => toDraft(plugin.config))
  const [key, setKey] = useState('')
  const [clearKey, setClearKey] = useState(false)
  const [text, setText] = useState<string>()
  const [result, setResult] = useState('')
  const [failed, setFailed] = useState(false)

  const showSaved = (updated: ClaudeTranslationPlugin, message: string) => {
    qc.setQueryData(pluginDetailQueryOptions(plugin.id).queryKey, updated)
    void qc.invalidateQueries({ queryKey: ['panel', 'plugins'] })
    setKey('')
    setClearKey(false)
    toast.success(message)
  }

  const toggleMutation = useMutation({
    // Turning on also saves what the form shows, so the switch never ignores an unsaved edit.
    // Turning off touches nothing else: it has to work while the form is invalid.
    mutationFn: ({
      enabled,
      patch,
    }: {
      enabled: boolean
      patch: ClaudeTranslationPatch
    }) =>
      enabled
        ? updateClaudeTranslation(plugin.id, { enabled, ...patch })
        : updateClaudeTranslation(plugin.id, { enabled }),
    onSuccess: (updated) =>
      showSaved(
        updated,
        updated.enabled
          ? '翻译已启用，后续请求立即生效'
          : '翻译已停用，Claude 请求按原流程处理'
      ),
    onError: (err: Error) => toast.error(err.message || '切换翻译状态失败'),
  })

  const saveMutation = useMutation({
    mutationFn: (patch: ClaudeTranslationPatch) =>
      updateClaudeTranslation(plugin.id, patch),
    onSuccess: (updated) =>
      showSaved(updated, '翻译设置已保存，后续请求立即生效'),
    onError: (err: Error) => toast.error(err.message || '保存翻译设置失败'),
  })

  const previewMutation = useMutation({
    // A test stores nothing: it uses the typed key, else the key in force.
    mutationFn: (body: ClaudeTranslationPreview) =>
      previewClaudeTranslation(plugin.id, body),
    onSuccess: (reply, body) => {
      setFailed(false)
      const connect = body.action === 'connect'
      setResult(
        connect
          ? body.api_base
            ? `自定义端点连接成功`
            : 'DeepSeek 连接成功'
          : reply.skipped
            ? `无需翻译 · ${reply.text}`
            : reply.text
      )
    },
    onError: (err: Error) => {
      setFailed(true)
      setResult(err.message || '请求失败')
    },
  })

  const changeMode = (mode: ClaudeTranslationMode) => {
    setDraft((d) => ({ ...d, mode }))
    // The key and the sample text belong to the direction that needs them.
    setKey('')
    setClearKey(false)
    setText(undefined)
    setResult('')
  }

  const busy =
    toggleMutation.isPending ||
    saveMutation.isPending ||
    previewMutation.isPending
  const config = plugin.config
  const stats = plugin.stats
  const canStore = config.can_store ?? false
  const local = isLocal(draft.mode)
  const cloud = needsProvider(draft)
  const zhEn = modesInUse(draft).includes('zh-en')
  const adaptive = draft.adaptive_prompt
  const example = text ?? directions[draft.mode][1]
  const form: ClaudeTranslationPatch = {
    ...toPatch(draft),
    ...(key && (cloud || !local) ? { api_key: key } : {}),
  }
  const savePatch: ClaudeTranslationPatch = clearKey
    ? { ...form, clear_key: true }
    : form
  const priced = config.input_price > 0 || config.output_price > 0
  const skipped =
    stats.no_input + stats.tool_result + stats.english + stats.unchanged
  const setNumber = (field: NumberField | BudgetField, value: string) =>
    setDraft((d) => ({ ...d, [field]: value }))

  return (
    <div className='space-y-4'>
      <Card>
        <CardHeader className='flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between'>
          <div className='space-y-1'>
            <div className='flex flex-wrap items-center gap-2'>
              <Languages className='size-4 text-primary' />
              <CardTitle className='text-base'>{plugin.name}</CardTitle>
              <Badge variant='outline' className='font-mono text-[11px]'>
                {plugin.id}
              </Badge>
              <Badge variant='secondary' className='font-mono text-[11px]'>
                v{plugin.version}
              </Badge>
              {plugin.enabled ? (
                <Badge className='bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'>
                  {config.rule_scope === 'global'
                    ? directions[config.mode][0]
                    : config.rule_scope === 'account'
                      ? '按 Claude 账号'
                      : '按 Key'}
                </Badge>
              ) : null}
            </div>
            <CardDescription>{plugin.description}</CardDescription>
          </div>

          <div className='flex flex-wrap items-center gap-2'>
            <div className='flex items-center gap-2 rounded-md border px-3 py-1.5'>
              <Label
                htmlFor='claude-translation-enabled'
                className='cursor-pointer text-xs text-muted-foreground'
              >
                {plugin.enabled
                  ? '已启用，先翻译再发给 Claude'
                  : '已停用，Claude 请求按原流程处理'}
              </Label>
              <Switch
                id='claude-translation-enabled'
                checked={plugin.enabled}
                disabled={busy}
                onCheckedChange={(enabled) =>
                  toggleMutation.mutate({ enabled, patch: savePatch })
                }
              />
            </div>
            <Button
              size='sm'
              variant='outline'
              onClick={() =>
                void qc.invalidateQueries({ queryKey: ['panel', 'plugins'] })
              }
            >
              <RefreshCw className='size-3.5' />
              刷新
            </Button>
          </div>
        </CardHeader>

        <CardContent className='space-y-3'>
          <div className='grid grid-cols-2 gap-3 sm:grid-cols-3 lg:grid-cols-6'>
            <Stat label='已翻译' value={stats.translated} />
            {stats.replies !== undefined ? (
              <Stat
                label='回复已翻译'
                value={stats.replies}
                hint={
                  stats.reply_fallbacks
                    ? `${stats.reply_fallbacks} 块按原文放行`
                    : undefined
                }
              />
            ) : null}
            <Stat label='翻译失败' value={stats.degraded} hint='按原文放行' />
            <Stat label='翻译失败' value={stats.failed} hint='拒绝了请求' />
            <Stat label='本轮无需翻译' value={skipped} />
            <Stat
              label='平均耗时'
              value={`${stats.average_ms} ms`}
              hint={`P95 ${stats.p95_ms} ms`}
            />
            <Stat
              label='DeepSeek tokens'
              value={`${stats.input_tokens} / ${stats.output_tokens}`}
              hint={
                priced ? `累计估算 ¥${stats.cost.toFixed(6)}` : '未设置估算单价'
              }
            />
          </div>
          <p className='text-xs leading-relaxed text-muted-foreground'>
            网关进程启动以来 · 英文跳过 {stats.english} · 工具续接{' '}
            {stats.tool_result} · 沿用已发译文 {stats.recalled} · 无需翻译{' '}
            {stats.unchanged} · 无新增文本 {stats.no_input} · 重试{' '}
            {stats.retries}
            {Object.entries(stats.errors).map(
              ([code, count]) => ` · ${code} × ${count}`
            )}
          </p>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle className='text-sm'>翻译设置</CardTitle>
          <CardDescription>
            只处理发往 Claude
            槽位的请求，且只翻本轮新增的用户输入；历史消息、工具结果、代码和字面量原样保留。
          </CardDescription>
        </CardHeader>
        <CardContent>
          <fieldset disabled={busy} className='space-y-4 text-sm'>
            <div className='grid gap-4 sm:grid-cols-2'>
              <div className='space-y-1.5'>
                <Label htmlFor='claude-translation-mode'>本轮输入方向</Label>
                <select
                  id='claude-translation-mode'
                  className='h-9 w-full rounded-md border bg-background px-3 text-sm'
                  value={draft.mode}
                  onChange={(e) =>
                    changeMode(e.target.value as ClaudeTranslationMode)
                  }
                >
                  {Object.entries(directions).map(([value, [label]]) => (
                    <option key={value} value={value}>
                      {label}
                    </option>
                  ))}
                </select>
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor='claude-translation-on-failure'>
                  翻译失败时
                </Label>
                <select
                  id='claude-translation-on-failure'
                  className='h-9 w-full rounded-md border bg-background px-3 text-sm'
                  value={draft.on_failure}
                  onChange={(e) =>
                    setDraft((d) => ({
                      ...d,
                      on_failure: e.target.value as Draft['on_failure'],
                    }))
                  }
                >
                  <option value='forward'>保留原文，照常请求（默认）</option>
                  <option value='reject'>拒绝本次请求</option>
                </select>
              </div>
            </div>

            <section className='space-y-3 rounded-lg border p-3'>
              <div className='grid gap-4 sm:grid-cols-2'>
                <div className='space-y-1.5'>
                  <Label htmlFor='claude-translation-rule-scope'>
                    翻译方向按什么区分
                  </Label>
                  <select
                    id='claude-translation-rule-scope'
                    className={selectClass}
                    value={draft.rule_scope}
                    onChange={(e) =>
                      setDraft((d) => ({
                        ...d,
                        rule_scope: e.target.value as Draft['rule_scope'],
                      }))
                    }
                  >
                    <option value='global'>不区分，全部用上面的方向</option>
                    <option value='account'>按 Claude 账号</option>
                    <option value='api_key'>按 Key</option>
                  </select>
                </div>
                {draft.rule_scope !== 'global' ? (
                  <div className='space-y-1.5'>
                    <Label htmlFor='claude-translation-rule-fallback'>
                      未单独设置的
                    </Label>
                    <select
                      id='claude-translation-rule-fallback'
                      className={selectClass}
                      value={draft.rule_fallback}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          rule_fallback: e.target
                            .value as Draft['rule_fallback'],
                        }))
                      }
                    >
                      <option value='global'>用上面的方向</option>
                      <option value='off'>不翻译</option>
                    </select>
                  </div>
                ) : null}
              </div>
              {draft.rule_scope === 'account' ? (
                <RuleList
                  scope='account'
                  rules={draft.account_rules}
                  onChange={(account_rules) =>
                    setDraft((d) => ({ ...d, account_rules }))
                  }
                />
              ) : null}
              {draft.rule_scope === 'api_key' ? (
                <RuleList
                  scope='api_key'
                  rules={draft.api_key_rules}
                  onChange={(api_key_rules) =>
                    setDraft((d) => ({ ...d, api_key_rules }))
                  }
                />
              ) : null}
            </section>

            {config.key_locked ? (
              <p className='text-destructive'>
                已保存的密钥无法解密：数据库密钥 VM2API_DB_SECRET 已变更或丢失。
                {plugin.enabled && needsProvider(config)
                  ? '修复前，需要翻译的请求会被拒绝。'
                  : ''}
                {canStore ? '重新填写 API Key 并保存即可恢复。' : ''}
              </p>
            ) : null}

            {!cloud ? (
              <p className='text-muted-foreground'>
                简繁转换在网关本地完成，不调用 DeepSeek，无需密钥。
              </p>
            ) : (
              <>
                <p>
                  {draft.api_base
                    ? `本轮待译文本会发送至自定义端点（${draft.api_base}），可能产生费用。`
                    : '本轮待译文本会发送至 DeepSeek 官方 API，可能产生费用。'}
                </p>
                <div className='grid gap-4 sm:grid-cols-2'>
                  <div className='space-y-1.5'>
                    <Label htmlFor='claude-translation-model'>
                      DeepSeek 模型
                    </Label>
                    <Input
                      id='claude-translation-model'
                      value={draft.model}
                      onChange={(e) =>
                        setDraft((d) => ({ ...d, model: e.target.value }))
                      }
                    />
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='claude-translation-key'>
                      API Key · {keySourceLabel(config)}
                    </Label>
                    <Input
                      id='claude-translation-key'
                      type='password'
                      placeholder={
                        config.key_source === 'none'
                          ? '输入 DeepSeek API Key'
                          : '留空保留现有密钥'
                      }
                      disabled={clearKey || !canStore}
                      value={key}
                      onChange={(e) => setKey(e.target.value.trim())}
                    />
                  </div>
                </div>

                <div className='grid gap-4 sm:grid-cols-2'>
                  <div className='space-y-1.5'>
                    <Label htmlFor='claude-translation-protocol'>
                      自定义端点 · 协议
                    </Label>
                    <select
                      id='claude-translation-protocol'
                      className='h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm'
                      value={draft.protocol}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          protocol: e.target
                            .value as ClaudeTranslationConfig['protocol'],
                        }))
                      }
                    >
                      <option value='openai'>
                        openai（/v1/chat/completions）
                      </option>
                      <option value='anthropic'>
                        anthropic（/v1/messages）
                      </option>
                    </select>
                  </div>
                  <div className='space-y-1.5'>
                    <Label htmlFor='claude-translation-api-base'>
                      端点地址（留空 = DeepSeek 官方）
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      换端点时密钥留空，现有密钥（含环境变量
                      DEEPSEEK_API_KEY）会原样发给新端点。
                    </p>
                    <Input
                      id='claude-translation-api-base'
                      placeholder='https://your-relay.example.com'
                      value={draft.api_base}
                      onChange={(e) =>
                        setDraft((d) => ({
                          ...d,
                          api_base: e.target.value.trim(),
                        }))
                      }
                    />
                  </div>
                </div>

                {zhEn ? (
                  <div className='space-y-2'>
                    <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                      <div className='space-y-0.5'>
                        <Label htmlFor='claude-translation-adaptive'>
                          按本轮长度调整等待时间
                        </Label>
                        <p className='text-xs text-muted-foreground'>
                          单次最多 15/30/60 秒，累计最多 32/65/90
                          秒，按本轮长度分档
                        </p>
                      </div>
                      <Switch
                        id='claude-translation-adaptive'
                        checked={draft.adaptive_prompt}
                        onCheckedChange={(adaptive_prompt) =>
                          setDraft((d) => ({ ...d, adaptive_prompt }))
                        }
                      />
                    </div>
                    <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                      <div className='space-y-0.5'>
                        <Label htmlFor='claude-translation-split'>
                          长文本按句分段
                        </Label>
                        <p className='text-xs text-muted-foreground'>
                          每段都翻译成功才采用译文
                        </p>
                      </div>
                      <Switch
                        id='claude-translation-split'
                        disabled={!adaptive}
                        checked={draft.split_prompt}
                        onCheckedChange={(split_prompt) =>
                          setDraft((d) => ({ ...d, split_prompt }))
                        }
                      />
                    </div>
                    <p className='text-xs text-muted-foreground'>
                      总时限取两者中较小的：累计时限，或网关时限（不超过时间窗上限）减去预留时间。测试翻译始终按「单次尝试超时」。
                    </p>
                  </div>
                ) : null}

                <div className='grid gap-4 sm:grid-cols-2 lg:grid-cols-3'>
                  {numberFields.map(([field, label, min, max]) => (
                    <NumberFieldInput
                      key={field}
                      field={field}
                      label={label}
                      min={min}
                      max={max}
                      value={draft[field]}
                      onChange={setNumber}
                    />
                  ))}
                  {zhEn
                    ? budgetFields.map(([field, label, min, max]) => (
                        <NumberFieldInput
                          key={field}
                          field={field}
                          label={label}
                          min={min}
                          max={max}
                          disabled={!adaptive}
                          value={draft[field]}
                          onChange={setNumber}
                        />
                      ))
                    : null}
                </div>

                {!canStore ? (
                  <p className='text-xs text-muted-foreground'>
                    未配置数据库密钥（VM2API_DB_SECRET），密钥只能通过环境变量
                    DEEPSEEK_API_KEY 提供。
                  </p>
                ) : null}

                {config.key_source === 'database' ? (
                  <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                    <div className='space-y-0.5'>
                      <Label
                        htmlFor='claude-translation-clear-key'
                        className='text-sm'
                      >
                        保存时移除已存密钥
                      </Label>
                      <p className='text-xs text-muted-foreground'>
                        之后改用环境变量里的密钥
                      </p>
                    </div>
                    <Switch
                      id='claude-translation-clear-key'
                      checked={clearKey}
                      onCheckedChange={(checked) => {
                        setClearKey(checked)
                        setKey('')
                      }}
                    />
                  </div>
                ) : null}
              </>
            )}

            {zhEn || modesInUse(draft).some(isLocal) ? (
              <div className='space-y-2'>
                <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                  <div className='space-y-0.5'>
                    <Label htmlFor='claude-translation-replies'>
                      回复翻译（双语转录）
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      Claude
                      的英文回复附一段可校验的中文；英文原文不动，客户端存的还是英文，下一轮请求自动剥段还原纯英文
                    </p>
                  </div>
                  <Switch
                    id='claude-translation-replies'
                    checked={draft.translate_replies}
                    onCheckedChange={(translate_replies) =>
                      setDraft((d) => ({ ...d, translate_replies }))
                    }
                  />
                </div>
                <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                  <div className='space-y-0.5'>
                    <Label htmlFor='claude-translation-final-only'>
                      只翻译最终答复
                    </Label>
                    <p className='text-xs text-muted-foreground'>
                      跳过工具调用轮。英文照常输出，正常结束后一次翻译整轮正文。关闭时逐段翻译。
                    </p>
                  </div>
                  <Switch
                    id='claude-translation-final-only'
                    disabled={!draft.translate_replies}
                    checked={draft.final_only}
                    onCheckedChange={(final_only) =>
                      setDraft((d) => ({ ...d, final_only }))
                    }
                  />
                </div>
                {modesInUse(draft).some(isLocal) ? (
                  <div className='flex items-center justify-between gap-3 rounded-lg border px-3 py-2.5'>
                    <div className='space-y-0.5'>
                      <Label htmlFor='claude-translation-english-fallback'>
                        简繁模式先译英文
                      </Label>
                      <p className='text-xs text-muted-foreground'>
                        简繁转换前先把英文回复翻成简体中文
                      </p>
                    </div>
                    <Switch
                      id='claude-translation-english-fallback'
                      disabled={!draft.translate_replies}
                      checked={draft.english_fallback}
                      onCheckedChange={(english_fallback) =>
                        setDraft((d) => ({ ...d, english_fallback }))
                      }
                    />
                  </div>
                ) : null}
              </div>
            ) : null}

            <div className='space-y-1.5 border-t pt-4'>
              <Label htmlFor='claude-translation-text'>测试文本</Label>
              <Input
                id='claude-translation-text'
                maxLength={4000}
                value={example}
                onChange={(e) => setText(e.target.value)}
              />
              <p className='text-xs text-muted-foreground'>
                {local
                  ? '测试只在本地运行。'
                  : (draft.api_base
                      ? `测试会调用自定义端点（${draft.api_base}）`
                      : '测试会调用 DeepSeek') +
                    '，可能产生费用：用上面填写的密钥，留空则用当前生效的密钥。换端点后密钥留空，会把现有密钥（含环境变量 DEEPSEEK_API_KEY）发给新端点。'}
                测试不保存设置。
              </p>
            </div>

            <div className='flex flex-wrap gap-2'>
              {cloud ? (
                <Button
                  type='button'
                  variant='outline'
                  onClick={() =>
                    previewMutation.mutate({ ...form, action: 'connect' })
                  }
                >
                  测试连接
                </Button>
              ) : null}
              <Button
                type='button'
                variant='outline'
                onClick={() =>
                  previewMutation.mutate({
                    ...form,
                    action: 'preview',
                    text: example,
                  })
                }
              >
                测试翻译
              </Button>
              <Button
                type='button'
                onClick={() => saveMutation.mutate(savePatch)}
              >
                <Save className='size-3.5' />
                {saveMutation.isPending ? '保存中...' : '保存翻译设置'}
              </Button>
              <Button
                type='button'
                variant='outline'
                onClick={() => {
                  setDraft(toDraft(plugin.default_config))
                  setText(undefined)
                }}
              >
                <RotateCcw className='size-3.5' />
                恢复默认值
              </Button>
            </div>

            <p
              role='status'
              className={
                failed ? 'text-destructive' : 'break-words whitespace-pre-wrap'
              }
            >
              {previewMutation.isPending ? '处理中…' : result}
            </p>
          </fieldset>
        </CardContent>
      </Card>
    </div>
  )
}
