import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import type { RequestLogItem } from '@/types/panel-logs'
import { Check, Copy, RefreshCw, Search, WrapText, X } from 'lucide-react'
import { toast } from 'sonner'
import { maskPresentedKey } from '@/lib/log-mute'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { requestLogQueryOptions } from '../queries'

type Section = {
  id: string
  label: string
  value: unknown
  note?: string
}

function pretty(value: unknown): string {
  if (typeof value === 'string') return value
  try {
    return JSON.stringify(value, null, 2)
  } catch {
    return String(value)
  }
}

/** Empty objects count as absent: debug records store `{}` for unset header maps. */
function present(value: unknown): boolean {
  if (value == null || value === '') return false
  if (typeof value === 'object' && Object.keys(value as object).length === 0)
    return false
  return true
}

/**
 * 原始数据各块，顺序即请求的实际流向：入站 → 出站 → 返回客户端。
 * 后端写入时已脱敏（Authorization / Cookie / 凭证形态字符串）。
 */
function sections(item: RequestLogItem): Section[] {
  const res = item.response ?? null
  const all: Section[] = [
    { id: 'inbound_body', label: '入站请求体', value: item.inbound_body },
    { id: 'headers', label: '入站请求头', value: item.headers },
    {
      id: 'outbound_body',
      label:
        item.outbound_body_source === 'cli_final'
          ? '最终出站请求体'
          : '出站请求体',
      value: item.outbound_body,
      note:
        item.outbound_body_source === 'cli_final'
          ? `CLI fetch 前的请求体${item.outbound_body_truncated ? '，已截到前 10000 token' : ''}`
          : undefined,
    },
    {
      id: 'outbound_headers',
      label:
        item.outbound_headers_source === 'cli_final'
          ? '最终出站请求头'
          : '出站请求头',
      value:
        item.outbound_headers_source === 'unavailable'
          ? '未获取到最终出站请求头（运行中的 CLI 尚不支持回传，或请求尚未发送）。'
          : item.outbound_headers,
      note:
        item.outbound_headers_source === 'cli_final'
          ? 'CLI 完成请求头组装及 CCH 密封后、调用 fetch 前采集；凭证已脱敏。'
          : item.outbound_headers_source == null &&
              present(item.outbound_headers)
            ? '历史记录未标注采集位置，不能确认是最终出站值。'
            : undefined,
    },
    {
      id: 'worker_envelope_headers',
      label: '槽位入站请求头（中间值）',
      value: item.worker_envelope_headers,
    },
    {
      id: 'response_body',
      label: '响应体',
      value: res?.body,
      note: res
        ? `${res.bytes.toLocaleString()} 字节${res.truncated ? ' · 已截断' : ''}`
        : undefined,
    },
    { id: 'response_headers', label: '响应头', value: res?.headers },
    { id: 'hop_meta', label: '链路元数据', value: item.hop_meta },
  ]
  if (item._truncated && present(item.preview)) {
    const sizeParts = [
      typeof item._original_bytes === 'number'
        ? `原始 ${item._original_bytes.toLocaleString()} 字节`
        : null,
      typeof item._max_bytes === 'number'
        ? `上限 ${item._max_bytes.toLocaleString()} 字节`
        : null,
    ].filter(Boolean)
    all.push({
      id: 'truncated_preview',
      label: '原始记录预览（已截断）',
      value: item.preview,
      note:
        sizeParts.length > 0
          ? `${sizeParts.join(' / ')}，仅保留前段原始 JSON 预览`
          : '超出单条 debug 记录体积上限，仅保留前段原始 JSON 预览',
    })
  }
  return all.filter((s) => present(s.value))
}

function CopyButton({ text }: { text: string }) {
  const [copied, setCopied] = useState(false)

  async function handleCopy() {
    try {
      await navigator.clipboard.writeText(text)
      setCopied(true)
      setTimeout(() => setCopied(false), 1500)
    } catch {
      toast.error('复制失败，请检查剪贴板权限')
    }
  }

  return (
    <Button
      type='button'
      variant='ghost'
      size='sm'
      className='h-7 gap-1 px-2 text-xs'
      onClick={() => void handleCopy()}
    >
      {copied ? (
        <Check className='h-3 w-3' aria-hidden='true' />
      ) : (
        <Copy className='h-3 w-3' aria-hidden='true' />
      )}
      {copied ? '已复制' : '复制'}
    </Button>
  )
}

/**
 * 「原始数据」页签：debug 采样记录（`/api/panel/request-logs/:id`）。
 * 只有 debug 模式落库的请求才有头/体；普通请求给出开启方式。
 */
export function RawDataTab({
  requestId,
  logMode,
}: {
  requestId: string | null
  logMode: 'normal' | 'debug' | null
}) {
  const detail = useQuery(requestLogQueryOptions(requestId ?? '', !!requestId))
  const item = detail.data?.item as RequestLogItem | undefined
  const list = item ? sections(item) : []
  const [active, setActive] = useState<string | null>(null)
  const [needle, setNeedle] = useState('')
  const [wordWrap, setWordWrap] = useState(true)

  if (!requestId) {
    return (
      <p className='text-sm text-muted-foreground'>该请求没有 Request ID。</p>
    )
  }
  if (detail.isLoading) {
    return <p className='text-sm text-muted-foreground'>加载原始数据…</p>
  }
  if (detail.isError && !list.length) {
    return (
      <div className='space-y-3 rounded-lg border border-destructive/40 bg-destructive/5 p-6 text-sm text-destructive'>
        <p>
          原始数据加载失败
          {detail.error instanceof Error && detail.error.message
            ? `：${detail.error.message}`
            : ''}
        </p>
        {typeof detail.refetch === 'function' ? (
          <Button
            type='button'
            variant='outline'
            size='sm'
            onClick={() => void detail.refetch()}
          >
            <RefreshCw className='size-3.5' aria-hidden='true' />
            重试
          </Button>
        ) : null}
      </div>
    )
  }
  if (!list.length) {
    return (
      <div className='space-y-2 rounded-lg border border-dashed p-6 text-sm text-muted-foreground'>
        <p>
          {logMode === 'debug'
            ? '这条 debug 记录没有可展示的原始数据（可能已过 debug 保留期）。'
            : '该请求未开启 debug 采样，没有保存原始请求体与响应体。'}
        </p>
        <p className='text-xs'>
          在「设置 → 日志」把模式切到
          Debug，之后的请求会保存入站/出站请求体和返回给客户端的响应。 请求时带{' '}
          <code>x-kin-debug: 1</code>{' '}
          只保存入站请求体与响应，出站请求体（含网关改写）不保存。
        </p>
      </div>
    )
  }

  const current = list.find((s) => s.id === active) ?? list[0]
  const text = pretty(current.value)
  const trimmedNeedle = needle.trim().toLowerCase()
  const lines = trimmedNeedle ? text.split('\n') : null
  const matchedLines =
    lines && trimmedNeedle
      ? lines.filter((line) => line.toLowerCase().includes(trimmedNeedle))
      : null
  const displayedText =
    matchedLines != null
      ? matchedLines.length > 0
        ? matchedLines.join('\n')
        : '无匹配行'
      : text
  return (
    <div className='space-y-3'>
      {detail.isError ? (
        <div
          role='alert'
          className='rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
        >
          原始数据刷新失败
          {detail.error instanceof Error && detail.error.message
            ? `：${detail.error.message}`
            : ''}
          ，当前显示缓存内容
        </div>
      ) : null}
      <div className='flex flex-wrap items-center gap-2 text-xs'>
        {item?.upstream_status != null && item.upstream_status !== '' ? (
          <Badge variant='outline' className='font-mono'>
            上游 {String(item.upstream_status)}
          </Badge>
        ) : null}
        {item?.response?.status != null ? (
          <Badge variant='outline' className='font-mono'>
            返回 {item.response.status}
          </Badge>
        ) : null}
        {item?.api_key_presented ? (
          // 入站 Key 是攻击者可控的明文：只渲染掩码，不设 title、不提供复制。
          <Badge variant='outline' className='font-mono'>
            入站 Key {maskPresentedKey(item.api_key_presented)}
          </Badge>
        ) : null}
        {item?._truncated ? (
          <Badge variant='secondary' className='font-mono'>
            原始记录已截断
            {typeof item._original_bytes === 'number'
              ? ` (${(item._original_bytes / 1024 / 1024).toFixed(2)} MiB)`
              : ''}
          </Badge>
        ) : null}
      </div>
      <div
        role='group'
        aria-label='原始数据分段'
        className='flex flex-wrap gap-1'
      >
        {list.map((s) => (
          <button
            key={s.id}
            type='button'
            aria-pressed={s.id === current.id}
            data-active={s.id === current.id}
            onClick={() => setActive(s.id)}
            className={cn(
              'min-h-6 cursor-pointer rounded-md border px-2.5 py-1 text-xs transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
              'hover:bg-muted/60 data-[active=true]:border-primary/50 data-[active=true]:bg-primary/10 data-[active=true]:text-primary'
            )}
          >
            {s.label}
          </button>
        ))}
      </div>
      <div className='overflow-hidden rounded-lg border'>
        <div className='flex flex-wrap items-center justify-between gap-2 border-b bg-muted/40 px-3 py-1.5'>
          <span className='min-w-0 text-xs break-words text-muted-foreground'>
            {current.label}
            {current.note ? ` · ${current.note}` : ''}
            {matchedLines != null && lines
              ? ` · 匹配 ${matchedLines.length} / ${lines.length} 行`
              : ''}
          </span>
          <div className='flex w-full flex-wrap items-center gap-1.5 sm:w-auto sm:flex-nowrap'>
            <div className='relative w-full min-w-0 flex-1 sm:w-48 sm:flex-none'>
              <Search className='pointer-events-none absolute top-1/2 left-2 h-3 w-3 -translate-y-1/2 text-muted-foreground' />
              <Input
                type='search'
                value={needle}
                onChange={(event) => setNeedle(event.target.value)}
                placeholder='筛选关键字…'
                aria-label='筛选原始数据关键字'
                className='h-8 pr-8 pl-6 text-xs sm:h-7'
              />
              {needle ? (
                <button
                  type='button'
                  aria-label='清空筛选'
                  onClick={() => setNeedle('')}
                  className='absolute top-1/2 right-1 inline-flex size-6 -translate-y-1/2 cursor-pointer items-center justify-center rounded-sm text-muted-foreground hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none pointer-coarse:after:absolute pointer-coarse:after:-inset-2.5'
                >
                  <X className='h-3 w-3' aria-hidden='true' />
                </button>
              ) : null}
            </div>
            <Button
              type='button'
              variant={wordWrap ? 'secondary' : 'ghost'}
              size='sm'
              aria-pressed={wordWrap}
              onClick={() => setWordWrap((prev) => !prev)}
              className='h-7 gap-1 px-2 text-xs'
            >
              <WrapText className='h-3 w-3' />
              自动换行
            </Button>
            <CopyButton text={text} />
          </div>
        </div>
        <pre
          data-word-wrap={wordWrap ? 'true' : 'false'}
          className={cn(
            'max-h-[55dvh] overflow-auto overscroll-y-auto bg-muted/20 p-3 font-mono text-xs leading-relaxed',
            wordWrap ? 'break-all whitespace-pre-wrap' : 'whitespace-pre'
          )}
        >
          {displayedText}
        </pre>
      </div>
    </div>
  )
}
