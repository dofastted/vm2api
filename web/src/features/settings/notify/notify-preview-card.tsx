import { useEffect, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import type {
  NotifyPreviewPayload,
  NotifyPreviewType,
} from '@/types/panel-routing'
import { RefreshCw, Send } from 'lucide-react'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'

const PREVIEW_TYPES: { key: NotifyPreviewType; label: string }[] = [
  { key: 'daily', label: '日报' },
  { key: 'weekly', label: '周报' },
  { key: 'monthly', label: '月报' },
  { key: 'incident', label: '实时事故' },
  { key: 'recovery', label: '恢复通知' },
]

type Props = {
  previewType?: NotifyPreviewType
  onPreviewTypeChange?: (next: NotifyPreviewType) => void
  previewCache?: Partial<Record<NotifyPreviewType, NotifyPreviewPayload>>
  onPreviewLoaded?: (
    type: NotifyPreviewType,
    payload: NotifyPreviewPayload
  ) => void
}

export function NotifyPreviewCard({
  previewType: controlledPreviewType,
  onPreviewTypeChange,
  previewCache: controlledCache,
  onPreviewLoaded,
}: Props = {}) {
  const [localPreviewType, setLocalPreviewType] =
    useState<NotifyPreviewType>('daily')
  const [localCache, setLocalCache] = useState<
    Partial<Record<NotifyPreviewType, NotifyPreviewPayload>>
  >({})

  const previewType = controlledPreviewType ?? localPreviewType
  const setPreviewType = onPreviewTypeChange ?? setLocalPreviewType
  const cache = controlledCache ?? localCache
  const data = cache[previewType] ?? null

  const previewMutation = useMutation({
    mutationFn: (type: NotifyPreviewType) =>
      api<NotifyPreviewPayload>('/api/panel/notify/preview', {
        method: 'POST',
        body: JSON.stringify({ type }),
      }),
    onSuccess: (res, type) => {
      if (onPreviewLoaded) {
        onPreviewLoaded(type, res)
      } else {
        setLocalCache((prev) => ({ ...prev, [type]: res }))
      }
    },
  })

  useEffect(() => {
    if (cache[previewType]) return
    previewMutation.mutate(previewType)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [previewType])

  const charCount = data?.char_count ?? 0
  const maxChars = data?.max_chars ?? 4096
  const nearLimit = charCount > maxChars * 0.85

  return (
    <Card className='flex h-full flex-col'>
      <CardHeader className='pb-3'>
        <div className='flex flex-wrap items-center justify-between gap-2'>
          <div>
            <CardTitle className='text-sm font-medium'>
              Telegram 实时预览
            </CardTitle>
            <p className='mt-0.5 text-xs text-muted-foreground'>
              由后端真实快照与 SSOT 模板渲染（不触发真实发送）
            </p>
          </div>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={previewMutation.isPending}
            onClick={() => previewMutation.mutate(previewType)}
          >
            <RefreshCw
              className={`mr-1.5 h-3.5 w-3.5 ${previewMutation.isPending ? 'animate-spin' : ''}`}
            />
            刷新预览
          </Button>
        </div>

        <div
          className='mt-2 flex flex-wrap gap-1 rounded-md border bg-muted/40 p-1'
          role='tablist'
          aria-label='Telegram 预览模板类型'
        >
          {PREVIEW_TYPES.map((item) => (
            <button
              key={item.key}
              type='button'
              role='tab'
              aria-selected={previewType === item.key}
              onClick={() => setPreviewType(item.key)}
              className={`rounded-xs px-2.5 py-1 text-xs font-medium transition-colors focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring ${
                previewType === item.key
                  ? 'bg-background text-foreground shadow-xs'
                  : 'text-muted-foreground hover:text-foreground'
              }`}
            >
              {item.label}
            </button>
          ))}
        </div>
      </CardHeader>

      <CardContent className='flex flex-1 flex-col gap-3'>
        {previewMutation.isError && (
          <div
            role='alert'
            className='rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
          >
            预览生成失败：
            {previewMutation.error instanceof Error
              ? previewMutation.error.message
              : '请稍后重试'}
          </div>
        )}

        {/* Telegram-style bubble */}
        <div className='flex-1 rounded-xl border bg-muted/30 p-3.5'>
          <div className='mb-2 flex items-center justify-between text-[11px] text-muted-foreground'>
            <span className='inline-flex items-center gap-1.5 font-medium text-foreground'>
              <Send className='h-3 w-3' aria-hidden='true' />
              vm2api-bot
            </span>
            <span className='tabular-nums'>
              {data?.parse_mode || 'HTML'}
              {data && data.chunks > 1 ? ` · 分 ${data.chunks} 片` : ''}
            </span>
          </div>

          {previewMutation.isPending && !data ? (
            <div className='space-y-2 py-4'>
              <div className='h-3.5 w-2/3 animate-pulse rounded bg-muted' />
              <div className='h-3 w-full animate-pulse rounded bg-muted' />
              <div className='h-3 w-5/6 animate-pulse rounded bg-muted' />
              <div className='h-3 w-4/5 animate-pulse rounded bg-muted' />
            </div>
          ) : (
            <pre className='max-h-[420px] overflow-auto font-mono text-xs leading-relaxed whitespace-pre-wrap text-foreground tabular-nums'>
              {data?.text || '点击「刷新预览」查看当前真实数据渲染结果。'}
            </pre>
          )}
        </div>

        <div className='flex items-center justify-between text-[11px] text-muted-foreground tabular-nums'>
          <span>单条上限 4096 字符（超长自动按换行安全分片）</span>
          <span
            style={nearLimit ? { color: 'var(--status-warn)' } : undefined}
            className='font-medium'
          >
            {charCount} / {maxChars}
          </span>
        </div>
      </CardContent>
    </Card>
  )
}
