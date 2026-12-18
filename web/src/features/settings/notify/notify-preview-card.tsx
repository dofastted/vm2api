import { useCallback, useEffect, useId, useRef, useState } from 'react'
import { useMutation } from '@tanstack/react-query'
import type {
  NotifyPreviewPayload,
  NotifyPreviewType,
} from '@/types/panel-routing'
import { RefreshCw, Send } from 'lucide-react'
import { api } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { handleRovingKeyDown } from '@/features/settings/int-input'

const PREVIEW_TYPES: { key: NotifyPreviewType; label: string }[] = [
  { key: 'daily', label: '日报' },
  { key: 'weekly', label: '周报' },
  { key: 'monthly', label: '月报' },
  { key: 'incident', label: '实时事故' },
  { key: 'recovery', label: '恢复通知' },
]

export type NotifyPreviewEntry = {
  data?: NotifyPreviewPayload
  pending: boolean
  error: unknown
  requestId: number
}

export type NotifyPreviewMap = Partial<
  Record<NotifyPreviewType, NotifyPreviewEntry>
>

export function shouldAutoFetchPreview(entry?: NotifyPreviewEntry): boolean {
  return !entry?.data && !entry?.pending && entry?.error == null
}

export function startPreviewRequest(
  map: NotifyPreviewMap,
  type: NotifyPreviewType
): { map: NotifyPreviewMap; requestId: number } {
  const prev = map[type]
  const requestId = (prev?.requestId ?? 0) + 1
  return {
    requestId,
    map: {
      ...map,
      [type]: {
        data: prev?.data,
        pending: true,
        error: null,
        requestId,
      },
    },
  }
}

export function resolvePreviewRequest(
  map: NotifyPreviewMap,
  type: NotifyPreviewType,
  requestId: number,
  payload: NotifyPreviewPayload
): NotifyPreviewMap {
  const cur = map[type]
  if (!cur || cur.requestId !== requestId) return map
  return {
    ...map,
    [type]: {
      data: payload,
      pending: false,
      error: null,
      requestId,
    },
  }
}

export function rejectPreviewRequest(
  map: NotifyPreviewMap,
  type: NotifyPreviewType,
  requestId: number,
  error: unknown
): NotifyPreviewMap {
  const cur = map[type]
  if (!cur || cur.requestId !== requestId) return map
  return {
    ...map,
    [type]: {
      data: cur.data,
      pending: false,
      error,
      requestId,
    },
  }
}

export function useNotifyPreview() {
  const [previewType, setPreviewType] = useState<NotifyPreviewType>('daily')
  const [entries, setEntries] = useState<NotifyPreviewMap>({})
  const entriesRef = useRef<NotifyPreviewMap>({})

  const previewMutation = useMutation({
    mutationFn: ({ type }: { type: NotifyPreviewType; requestId: number }) =>
      api<NotifyPreviewPayload>('/api/panel/notify/preview', {
        method: 'POST',
        body: JSON.stringify({ type }),
      }),
    onSuccess: (res, { type, requestId }) => {
      const next = resolvePreviewRequest(
        entriesRef.current,
        type,
        requestId,
        res
      )
      if (next === entriesRef.current) return
      entriesRef.current = next
      setEntries(next)
    },
    onError: (err, { type, requestId }) => {
      const next = rejectPreviewRequest(
        entriesRef.current,
        type,
        requestId,
        err
      )
      if (next === entriesRef.current) return
      entriesRef.current = next
      setEntries(next)
    },
  })

  const mutateRef = useRef(previewMutation.mutate)
  mutateRef.current = previewMutation.mutate

  const requestPreview = useCallback(
    (type: NotifyPreviewType, force = false) => {
      const current = entriesRef.current[type]
      if (!force && !shouldAutoFetchPreview(current)) return
      const { map, requestId } = startPreviewRequest(entriesRef.current, type)
      entriesRef.current = map
      setEntries(map)
      mutateRef.current({ type, requestId })
    },
    []
  )

  const ensurePreview = useCallback(
    (type: NotifyPreviewType) => requestPreview(type, false),
    [requestPreview]
  )

  const refreshPreview = useCallback(
    (type: NotifyPreviewType) => requestPreview(type, true),
    [requestPreview]
  )

  return {
    previewType,
    setPreviewType,
    entries,
    ensurePreview,
    refreshPreview,
  }
}

type Props = {
  previewType: NotifyPreviewType
  onPreviewTypeChange: (next: NotifyPreviewType) => void
  previewEntries: NotifyPreviewMap
  onEnsurePreview: (type: NotifyPreviewType) => void
  onRefreshPreview: (type: NotifyPreviewType) => void
}

export function NotifyPreviewCard({
  previewType,
  onPreviewTypeChange: setPreviewType,
  previewEntries,
  onEnsurePreview,
  onRefreshPreview: refreshPreview,
}: Props) {
  const tabBaseId = useId()
  const panelId = `${tabBaseId}-panel`
  const entry = previewEntries[previewType]
  const data = entry?.data ?? null
  const isPending = Boolean(entry?.pending)
  const error = entry?.error ?? null

  useEffect(() => {
    onEnsurePreview(previewType)
  }, [previewType, onEnsurePreview])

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
            disabled={isPending}
            onClick={() => refreshPreview(previewType)}
          >
            <RefreshCw
              className={`mr-1.5 h-3.5 w-3.5 ${isPending ? 'motion-safe:animate-spin' : ''}`}
              aria-hidden='true'
            />
            刷新预览
          </Button>
        </div>

        <div
          className='mt-2 flex flex-wrap gap-1 rounded-md border bg-muted/40 p-1'
          role='tablist'
          aria-label='Telegram 预览模板类型'
        >
          {PREVIEW_TYPES.map((item, idx) => (
            <button
              key={item.key}
              id={`${tabBaseId}-tab-${item.key}`}
              type='button'
              role='tab'
              tabIndex={previewType === item.key ? 0 : -1}
              aria-controls={panelId}
              aria-selected={previewType === item.key}
              onClick={() => setPreviewType(item.key)}
              onKeyDown={(e) =>
                handleRovingKeyDown(
                  e,
                  PREVIEW_TYPES.map((t) => t.key),
                  idx,
                  setPreviewType,
                  { vertical: false }
                )
              }
              className={`min-h-7 rounded-xs px-2.5 py-1 text-xs font-medium transition-colors focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring pointer-coarse:min-h-11 ${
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

      <CardContent
        id={panelId}
        role='tabpanel'
        aria-labelledby={`${tabBaseId}-tab-${previewType}`}
        className='flex flex-1 flex-col gap-3'
      >
        {error != null && (
          <div
            role='alert'
            className='rounded-md border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
          >
            预览生成失败：
            {error instanceof Error ? error.message : '请稍后重试'}
          </div>
        )}

        {/* Telegram-style bubble */}
        <div
          className='flex-1 rounded-xl border bg-muted/30 p-3.5'
          aria-busy={isPending || undefined}
        >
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

          {isPending && !data ? (
            <div
              role='status'
              aria-label='正在生成预览'
              className='space-y-2 py-4'
            >
              <div
                data-slot='skeleton'
                className='h-3.5 w-2/3 rounded bg-muted'
              />
              <div
                data-slot='skeleton'
                className='h-3 w-full rounded bg-muted'
              />
              <div
                data-slot='skeleton'
                className='h-3 w-5/6 rounded bg-muted'
              />
              <div
                data-slot='skeleton'
                className='h-3 w-4/5 rounded bg-muted'
              />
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
