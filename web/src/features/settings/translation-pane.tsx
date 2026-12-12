import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Languages } from 'lucide-react'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { PaneSection } from './scheduler-controls'

const path = '/api/panel/claude-translation'
type Config = {
  enabled: boolean
  model: string
  timeout_ms: number
  max_retries: number
  input_price: number
  output_price: number
  can_store: boolean
  key_source: 'environment' | 'database' | 'none'
  stats: {
    translated: number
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
  ['timeout_ms', '总超时（毫秒）', 500, 120000],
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
  const [text, setText] = useState('继续优化登录接口，不要修改数据库。')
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
  async function submit(action: 'connect' | 'preview' | 'save') {
    setBusy(true)
    setFailed(false)
    setResult('')
    try {
      const payload = c.enabled
        ? { ...draft, api_key: key || undefined, clear_key: clear }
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
          body: JSON.stringify({ ...payload, action, text }),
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
      title='Claude 请求英译'
      desc='默认关闭。开启后，Node 网关会将各用户本轮待翻译的需求发至 DeepSeek 官方 API，可能产生费用。跳过英文、历史与普通工具结果。翻译失败会阻止本次请求。Rust 原生直连请求不经过此功能。'
      aside={
        <Switch
          aria-label='启用 Claude 请求英译'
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
          {data.enabled ? '已启用' : '已关闭，Claude 请求按原流程处理'}
          {pending ? ' · 开关尚未保存' : ''}
        </span>
        {!c.enabled && pending && (
          <Button type='button' disabled={busy} onClick={() => submit('save')}>
            {clear ? '关闭英译并移除已存密钥' : '确认关闭英译'}
          </Button>
        )}
      </div>
      {c.enabled ? (
        <fieldset disabled={busy} className='space-y-4 text-sm'>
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
                  c.key_source === 'none' ? '输入密钥' : '••••••••（留空保留）'
                }
                disabled={clear || !c.can_store}
                value={key}
                onChange={(e) => setKey(e.target.value.trim())}
              />
            </label>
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
          <label className='block'>
            测试文本
            <Input
              value={text}
              onChange={(e) => setText(e.target.value)}
              maxLength={4000}
              className='mt-1'
            />
          </label>
          <p className='text-xs text-muted-foreground'>
            连接测试和翻译预览会实际调用
            DeepSeek，可能产生费用。此处配置单独保存。
          </p>
          <div className='flex flex-wrap gap-2'>
            <Button
              type='button'
              variant='outline'
              onClick={() => submit('connect')}
            >
              测试连接
            </Button>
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
            本进程 · 成功 {stats.translated} · 英文跳过 {stats.english} ·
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
