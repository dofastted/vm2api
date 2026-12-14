import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Languages } from 'lucide-react'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { PaneSection } from './scheduler-controls'

const path = '/api/panel/claude-translation'
const directions = {
  'zh-en': ['中文 → 英文', '继续优化登录接口，不要修改数据库。'],
  'en-zh': [
    '英文 → 简体中文',
    'Improve the login API without changing the database.',
  ],
  s2t: ['简体中文 → 繁體中文（臺灣）', '检查软件的运行时错误和内存使用情况。'],
  t2s: ['繁體中文（臺灣） → 简体中文', '檢查軟體的執行階段錯誤與記憶體用量。'],
} as const
type Mode = keyof typeof directions
type Config = {
  mode: Mode
  translate_replies: boolean
  english_fallback: boolean
  enabled: boolean
  model: string
  adaptive_prompt: boolean
  split_prompt: boolean
  prompt_window_ms: number
  reply_reserve_ms: number
  timeout_ms: number
  max_retries: number
  input_price: number
  output_price: number
  can_store: boolean
  key_source: 'environment' | 'database' | 'none'
  stats: {
    translated: number
    replies: number
    reply_fallbacks: number
    unchanged: number
    no_input: number
    tool_result: number
    english: number
    retries: number
    failed: number
    average_ms: number
    p95_ms: number
    input_tokens: number
    output_tokens: number
    cost: number
    errors: Record<string, number>
  }
}
const fields = [
  ['timeout_ms', '固定模式单次超时（毫秒）', 500, 120000],
  ['prompt_window_ms', '网关可用总时间（毫秒，0 表示未知）', 0, 600000],
  ['reply_reserve_ms', 'Claude 首次响应预留（毫秒）', 1000, 120000],
  ['max_retries', '最多重试次数', 0, 2],
  ['input_price', '输入单价（元 / 百万 tokens）', 0, 1000000],
  ['output_price', '输出单价（元 / 百万 tokens）', 0, 1000000],
] as const

export function TranslationPane() {
  const { data, isError, refetch } = useQuery({
    queryKey: ['panel', 'claude-translation'],
    queryFn: () => api<Config>(path),
    refetchInterval: 30000,
  })
  const [draft, setDraft] = useState<Partial<Config>>({})
  const [key, setKey] = useState('')
  const [clear, setClear] = useState(false)
  const [text, setText] = useState<string>()
  const [result, setResult] = useState('')
  const [busy, setBusy] = useState(false)
  const [failed, setFailed] = useState(false)
  if (!data)
    return (
      <p className='text-sm'>
        {isError ? '无法读取翻译设置' : '正在加载翻译设置…'}
      </p>
    )
  const c = { ...data, ...draft }
  const stats = data.stats
  const pending = c.enabled !== data.enabled
  const mode = c.mode || 'zh-en'
  const local = mode === 's2t' || mode === 't2s'
  const cloud = !local || (c.translate_replies && c.english_fallback)
  const example = text ?? directions[mode]?.[1] ?? ''
  async function submit(action: 'connect' | 'preview' | 'save') {
    setBusy(true)
    setFailed(false)
    setResult('')
    try {
      const payload = c.enabled
        ? {
            ...draft,
            mode,
            translate_replies: !!c.translate_replies,
            english_fallback: !!(
              local &&
              c.translate_replies &&
              c.english_fallback
            ),
            api_key: cloud ? key || undefined : undefined,
            clear_key: cloud && clear,
          }
        : { enabled: false, clear_key: clear }
      if (action === 'save') {
        await api(path, { method: 'PUT', body: JSON.stringify(payload) })
        setKey('')
        setClear(false)
        setDraft({})
        await refetch()
        setResult('翻译设置已保存，后续请求立即生效。')
      } else {
        const reply = await api<{ text: string; skipped?: boolean }>(path, {
          method: 'POST',
          body: JSON.stringify({ ...payload, action, text: example }),
        })
        setResult(
          action === 'connect'
            ? 'DeepSeek 连接成功'
            : (reply.skipped ? '无需翻译 · ' : '') + reply.text
        )
      }
    } catch (error) {
      setFailed(true)
      setResult(error instanceof Error ? error.message : '请求失败')
    } finally {
      setBusy(false)
    }
  }
  return (
    <PaneSection
      icon={Languages}
      title='Claude 语言转换'
      desc='默认关闭。仅处理 Node 网关各用户的本轮 Claude 需求，保留历史和普通工具结果。默认在翻译超时或质量异常时保留本轮原文。Rust 原生直连不经过此功能。'
      aside={
        <Switch
          aria-label='启用 Claude 语言转换'
          disabled={busy}
          checked={c.enabled}
          onCheckedChange={(enabled) => {
            setDraft({ ...draft, enabled })
            setResult('')
          }}
        />
      }
    >
      <div
        className='flex items-center justify-between gap-3 text-sm'
        aria-live='polite'
      >
        <span>
          {data.enabled
            ? '已启用 · ' +
              (directions[data.mode || 'zh-en']?.[0] || '') +
              (data.translate_replies ? ' · 回复反向转换' : '')
            : '已关闭，Claude 请求按原流程处理'}
          {pending ? ' · 开关尚未保存' : ''}
        </span>
        {!c.enabled && pending && (
          <Button type='button' disabled={busy} onClick={() => submit('save')}>
            {clear ? '关闭语言转换并移除已存密钥' : '确认关闭语言转换'}
          </Button>
        )}
      </div>
      {c.enabled ? (
        <fieldset disabled={busy} className='space-y-4 text-sm'>
          <label className='block'>
            本轮输入方向
            <select
              className='mt-1 block w-full rounded-md border bg-background px-3 py-2'
              value={mode}
              onChange={(e) => {
                setDraft({
                  ...draft,
                  mode: e.target.value as Mode,
                  english_fallback: false,
                })
                setText(undefined)
                setResult('')
                setClear(false)
                setKey('')
              }}
            >
              {Object.entries(directions).map(([value, [label]]) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          <label className='flex items-center gap-2'>
            <input
              type='checkbox'
              checked={!!c.translate_replies}
              onChange={(e) =>
                setDraft({
                  ...draft,
                  translate_replies: e.target.checked,
                  english_fallback: false,
                })
              }
            />
            将 Claude 回复正文反向转换{mode === 'zh-en' ? '为简体中文' : ''}
          </label>
          {c.translate_replies && (
            <p className='text-xs text-muted-foreground'>
              客户端收到译文，可能将其保存为后续历史。流式回复按完整文本块转换，显示会延迟。每次最多转换
              8 个文本块，失败时保留原文。工具调用和思考块原样返回。
            </p>
          )}
          {local && c.translate_replies && (
            <label className='flex items-center gap-2'>
              <input
                type='checkbox'
                checked={!!c.english_fallback}
                onChange={(e) =>
                  setDraft({ ...draft, english_fallback: e.target.checked })
                }
              />
              Claude 意外用英文回复时，允许 DeepSeek 补译
            </label>
          )}
          {local && (
            <p>
              简繁转换使用本地 OpenCC 和软件术语表。
              {!cloud && '无需密钥，不调用 DeepSeek。'}
            </p>
          )}
          {cloud && (
            <>
              <p className='text-sm'>
                {local
                  ? '需要补译的英文回复'
                  : c.translate_replies
                    ? '本轮待译需求和待译回复正文'
                    : '本轮待译需求'}
                会发送至 DeepSeek 官方 API，可能产生费用。
              </p>
              <div className='grid gap-3 sm:grid-cols-2'>
                <label>
                  DeepSeek 模型
                  <Input
                    className='mt-1'
                    value={c.model}
                    onChange={(e) =>
                      setDraft({ ...draft, model: e.target.value.trim() })
                    }
                  />
                </label>
                <label>
                  API Key ·{' '}
                  {c.key_source === 'database'
                    ? '已加密保存'
                    : c.key_source === 'environment'
                      ? '环境变量'
                      : '未设置'}
                  <Input
                    type='password'
                    autoComplete='new-password'
                    className='mt-1'
                    placeholder={
                      c.key_source === 'none'
                        ? '输入密钥'
                        : '••••••••（留空保留）'
                    }
                    disabled={clear || !c.can_store}
                    value={key}
                    onChange={(e) => setKey(e.target.value.trim())}
                  />
                </label>
                {mode === 'zh-en' && (
                  <div className='col-span-full space-y-2'>
                    <label>
                      <Switch
                        checked={!!c.adaptive_prompt}
                        onCheckedChange={(adaptive_prompt) =>
                          setDraft({ ...draft, adaptive_prompt })
                        }
                      />
                      按本轮长度调整等待时间（单次 15/30/60 秒，累计 32/65/90
                      秒）
                    </label>
                    <p>
                      外层时限未知时翻译最多等待 25
                      秒。仅在确认入口时限后填写总时间。预览和回复沿用固定超时。
                    </p>
                    <label>
                      <Switch
                        disabled={!c.adaptive_prompt}
                        checked={!!c.split_prompt}
                        onCheckedChange={(split_prompt) =>
                          setDraft({ ...draft, split_prompt })
                        }
                      />
                      长提示按句分段，全部成功才采用译文
                    </label>
                  </div>
                )}
                {fields.map(([name, label, min, max]) => (
                  <label key={name}>
                    {label}
                    <Input
                      className='mt-1'
                      type='number'
                      min={min}
                      max={max}
                      step={name.endsWith('_price') ? 'any' : 1}
                      value={c[name]}
                      onChange={(e) =>
                        setDraft({ ...draft, [name]: Number(e.target.value) })
                      }
                    />
                  </label>
                ))}
              </div>
              {!c.can_store && (
                <p className='text-xs text-muted-foreground'>
                  请通过 DEEPSEEK_API_KEY 提供密钥，或配置 VM2API_DB_SECRET
                  后加密保存。
                </p>
              )}
              {c.key_source === 'database' && (
                <label className='flex items-center gap-2'>
                  <input
                    type='checkbox'
                    checked={clear}
                    onChange={(e) => {
                      setClear(e.target.checked)
                      setKey('')
                    }}
                  />
                  保存时移除已存密钥，优先使用环境变量
                </label>
              )}
            </>
          )}
          <label className='block'>
            测试文本
            <Input
              value={example}
              onChange={(e) => setText(e.target.value)}
              maxLength={4000}
              className='mt-1'
            />
          </label>
          <p className='text-xs text-muted-foreground'>
            {local
              ? '输入预览仅在本地运行。'
              : '预览待译文本会调用 DeepSeek，可能产生费用。'}
            {cloud && '连接测试也会实际调用 DeepSeek。'}此处配置单独保存。
          </p>
          <div className='flex flex-wrap gap-2'>
            {cloud && (
              <Button
                type='button'
                variant='outline'
                onClick={() => submit('connect')}
              >
                测试连接
              </Button>
            )}
            <Button
              type='button'
              variant='outline'
              onClick={() => submit('preview')}
            >
              测试翻译
            </Button>
            <Button type='button' onClick={() => submit('save')}>
              保存翻译设置
            </Button>
          </div>
          <p
            role='status'
            className={
              failed ? 'text-destructive' : 'break-words whitespace-pre-wrap'
            }
          >
            {busy ? '处理中…' : result}
          </p>
        </fieldset>
      ) : (
        result && (
          <p role='status' className={failed ? 'text-destructive' : 'text-sm'}>
            {result}
          </p>
        )
      )}
      {data.enabled && (
        <div className='space-y-1 border-t pt-3 text-xs leading-relaxed text-muted-foreground'>
          <p>
            本进程 · 输入转换 {stats.translated} · 回复转换 {stats.replies ?? 0}{' '}
            · 回复回退 {stats.reply_fallbacks ?? 0} · 英文跳过 {stats.english} ·
            工具续接 {stats.tool_result} · 无需翻译 {stats.unchanged} ·
            无新增文本 {stats.no_input} · 失败 {stats.failed} · 重试{' '}
            {stats.retries}
          </p>
          <p>
            最近 1000 次平均 {stats.average_ms} ms · P95 {stats.p95_ms} ms ·
            输入 / 输出 {stats.input_tokens} / {stats.output_tokens} tokens ·{' '}
            {data.input_price || data.output_price
              ? '累计估算 ¥' + stats.cost.toFixed(6)
              : '未设置估算单价'}
          </p>
          {Object.entries(stats.errors).map(([name, count]) => (
            <p key={name}>
              {name} × {count}
            </p>
          ))}
        </div>
      )}
    </PaneSection>
  )
}
