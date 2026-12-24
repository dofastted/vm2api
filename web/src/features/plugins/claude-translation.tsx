import { useState, type ReactNode } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import {
  type ClaudeTranslationConfig,
  type ClaudeTranslationMode,
  type ClaudeTranslationPlugin,
} from '@/types/panel-plugins'
import { Languages, RefreshCw, RotateCcw, Save } from 'lucide-react'
import { toast } from 'sonner'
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
import {
  type ClaudeTranslationPatch,
  type ClaudeTranslationPreview,
  pluginDetailQueryOptions,
  previewClaudeTranslation,
  updateClaudeTranslation,
} from './queries'

/** A direction, its name and the sample the test box starts from. */
const directions = {
  'zh-en': ['中文 → 英文', '继续优化登录接口，不要修改数据库。'],
  'en-zh': [
    '英文 → 简体中文',
    'Improve the login API without changing the database.',
  ],
  s2t: ['简体中文 → 繁體中文（臺灣）', '检查软件的运行时错误和内存使用情况。'],
  t2s: ['繁體中文（臺灣） → 简体中文', '檢查軟體的執行階段錯誤與記憶體用量。'],
} as const satisfies Record<ClaudeTranslationMode, readonly [string, string]>

const isLocal = (mode: ClaudeTranslationMode) =>
  mode === 's2t' || mode === 't2s'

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
  adaptive_prompt: boolean
  split_prompt: boolean
} & Record<NumberField | BudgetField, string>

function toDraft(config: ClaudeTranslationConfig): Draft {
  return {
    mode: config.mode,
    on_failure: config.on_failure,
    model: config.model,
    api_base: config.api_base,
    protocol: config.protocol,
    adaptive_prompt: config.adaptive_prompt,
    split_prompt: config.split_prompt,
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
    adaptive_prompt: draft.adaptive_prompt,
    split_prompt: draft.split_prompt,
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
  const adaptive = draft.adaptive_prompt
  const example = text ?? directions[draft.mode][1]
  const form: ClaudeTranslationPatch = {
    ...toPatch(draft),
    ...(key && !local ? { api_key: key } : {}),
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
                  {directions[config.mode][0]}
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
            {stats.tool_result} · 无需翻译 {stats.unchanged} · 无新增文本{' '}
            {stats.no_input} · 重试 {stats.retries}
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

            {config.key_locked ? (
              <p className='text-destructive'>
                已保存的密钥无法解密：数据库密钥 VM2API_DB_SECRET 已变更或丢失。
                {plugin.enabled && !isLocal(config.mode)
                  ? '修复前，需要翻译的请求会被拒绝。'
                  : ''}
                {canStore ? '重新填写 API Key 并保存即可恢复。' : ''}
              </p>
            ) : null}

            {local ? (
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

                {draft.mode === 'zh-en' ? (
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
                  {draft.mode === 'zh-en'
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
              {!local ? (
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
