import { useMemo, useRef, useState } from 'react'
import { Download, Plus, Trash2, Upload } from 'lucide-react'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import { Button } from '@/components/ui/button'
import { useSettings } from './settings-context'
import {
  MAX_THINKING_SIGNATURES,
  formatSignaturePreview,
  mergeThinkingSignatures,
  parseThinkingSignatureJson,
  parseThinkingSignatureTextBlock,
} from './thinking-signature-parser'

type Feedback = { tone: 'ok' | 'error'; text: string }

const MAX_IMPORT_FILE_BYTES = 64 * 1024 * 1024
const VISIBLE_PAGE_SIZE = 100
const MAX_TITLE_PREVIEW_CHARS = 256

function readSignatures(raw: unknown): string[] {
  return Array.isArray(raw)
    ? raw.filter((item): item is string => typeof item === 'string')
    : []
}

function formatSignatureTitle(sig: string): string {
  if (sig.length <= MAX_TITLE_PREVIEW_CHARS) return sig
  return `${sig.slice(0, 128)}…${sig.slice(-64)} (${sig.length} 字符)`
}

function formatMergeMessage(
  prefix: string,
  added: number,
  duplicates: number,
  truncated: number,
  ignored = 0
): string {
  const parts: string[] = []
  if (added > 0) parts.push(`${prefix} ${added} 条指纹`)
  if (duplicates > 0) parts.push(`跳过 ${duplicates} 条重复`)
  if (ignored > 0) parts.push(`忽略 ${ignored} 条无效项`)
  if (truncated > 0) {
    parts.push(`超出上限 ${MAX_THINKING_SIGNATURES} 条，截断 ${truncated} 条`)
  }
  return parts.length ? `${parts.join('，')}。` : '指纹已在库中，未新增。'
}

export function ThinkingSignaturePool({
  path,
  disabled,
}: {
  path: string
  disabled: boolean
}) {
  const store = useSettings()
  const raw = store.value(path)
  const signatures = useMemo(() => readSignatures(raw), [raw])
  const enabled =
    store.value('anthropic.thinking_signature_pool.enabled') === true
  const full = signatures.length >= MAX_THINKING_SIGNATURES

  const [textInput, setTextInput] = useState('')
  const [filter, setFilter] = useState('')
  const [visibleLimit, setVisibleLimit] = useState(VISIBLE_PAGE_SIZE)
  const [feedback, setFeedback] = useState<Feedback | null>(null)
  const fileInputRef = useRef<HTMLInputElement>(null)

  const commit = (next: string[]) => {
    store.change(path, next)
  }

  const handleAddTextBlock = () => {
    const parsed = parseThinkingSignatureTextBlock(textInput)
    if (!parsed.ok) {
      setFeedback({ tone: 'error', text: parsed.error })
      return
    }
    const merged = mergeThinkingSignatures(signatures, parsed.signatures)
    if (merged.added > 0) {
      commit(merged.next)
      setTextInput('')
    }
    setFeedback({
      tone: merged.added > 0 || merged.duplicates > 0 ? 'ok' : 'error',
      text: formatMergeMessage(
        '已识别并添加',
        merged.added,
        merged.duplicates,
        merged.truncated
      ),
    })
  }

  const handleImportFile = async (file: File | undefined) => {
    if (!file) return
    if (file.size > MAX_IMPORT_FILE_BYTES) {
      setFeedback({
        tone: 'error',
        text: 'JSON 文件超过 64 MiB 上限，请拆分后导入。',
      })
      return
    }
    try {
      const content = await file.text()
      const parsed = parseThinkingSignatureJson(content)
      if (!parsed.ok) {
        setFeedback({ tone: 'error', text: parsed.error })
        return
      }
      const latestSignatures = readSignatures(store.value(path))
      const merged = mergeThinkingSignatures(
        latestSignatures,
        parsed.signatures
      )
      if (merged.added > 0) {
        commit(merged.next)
      }
      setFeedback({
        tone: merged.added > 0 || merged.duplicates > 0 ? 'ok' : 'error',
        text: formatMergeMessage(
          '已从 JSON 导入',
          merged.added,
          merged.duplicates,
          merged.truncated,
          parsed.ignored
        ),
      })
    } catch {
      setFeedback({ tone: 'error', text: '读取 JSON 文件失败。' })
    }
  }

  const handleExportJson = () => {
    const payload = JSON.stringify({ signatures }, null, 2)
    const blob = new Blob([payload], { type: 'application/json' })
    const url = URL.createObjectURL(blob)
    const anchor = document.createElement('a')
    anchor.href = url
    anchor.download = 'anthropic-thinking-signatures.json'
    anchor.click()
    setTimeout(() => URL.revokeObjectURL(url), 1000)
  }

  const visible = useMemo(() => {
    const query = filter.trim().toLowerCase()
    const out: { sig: string; index: number }[] = []
    for (let index = 0; index < signatures.length; index += 1) {
      const sig = signatures[index]
      if (!query || sig.toLowerCase().includes(query)) {
        out.push({ sig, index })
      }
    }
    return out
  }, [signatures, filter])
  const shown = visible.slice(0, visibleLimit)
  const remaining = visible.length - shown.length

  return (
    <div className='space-y-3'>
      <div className='flex flex-wrap items-center gap-2'>
        <input
          ref={fileInputRef}
          type='file'
          accept='.json,application/json'
          className='hidden'
          disabled={disabled || full}
          aria-label='选择思考指纹 JSON 文件'
          onChange={(event) => {
            const file = event.target.files?.[0]
            event.target.value = ''
            void handleImportFile(file)
          }}
        />
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={disabled || full}
          onClick={() => fileInputRef.current?.click()}
        >
          <Upload aria-hidden />
          导入 JSON 文件
        </Button>
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={signatures.length === 0}
          onClick={handleExportJson}
        >
          <Download aria-hidden />
          导出 JSON
        </Button>
        <Button
          type='button'
          size='sm'
          variant='destructive-outline'
          disabled={disabled || signatures.length === 0}
          onClick={() => {
            commit([])
            setFeedback({ tone: 'ok', text: '已清空思考指纹库。' })
          }}
        >
          <Trash2 aria-hidden />
          清空
        </Button>
        <span className='set-hint'>
          当前 {signatures.length} / {MAX_THINKING_SIGNATURES} 条
        </span>
      </div>

      {enabled && signatures.length === 0 ? (
        <p className='set-hint' data-tone='warn'>
          指纹库为空时不会执行替换，请先导入 JSON 文件或粘贴指纹块添加。
        </p>
      ) : null}

      <div className='space-y-2'>
        <label className='grid gap-1.5'>
          <span className='set-hint'>
            通过文本识别单个指纹块添加（支持原始签名、thinking JSON 块、SSE
            signature_delta 或 &quot;signature&quot;: &quot;...&quot;）
          </span>
          <textarea
            {...NO_AUTOFILL_INPUT_PROPS}
            className='set-in set-area font-mono text-xs'
            rows={3}
            disabled={disabled || full}
            placeholder='粘贴思考指纹或 {"type":"thinking","thinking":"...","signature":"..."}'
            value={textInput}
            onChange={(event) => {
              setTextInput(event.target.value)
              if (feedback?.tone === 'error') setFeedback(null)
            }}
          />
        </label>
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            type='button'
            size='sm'
            variant='outline'
            disabled={disabled || full || !textInput.trim()}
            onClick={handleAddTextBlock}
          >
            <Plus aria-hidden />
            识别并添加
          </Button>
          {feedback ? (
            <p
              role='status'
              className={feedback.tone === 'error' ? 'set-error' : 'set-hint'}
            >
              {feedback.text}
            </p>
          ) : null}
        </div>
      </div>

      {signatures.length > 8 ? (
        <input
          {...NO_AUTOFILL_INPUT_PROPS}
          className='set-in w-full max-w-xs'
          aria-label='筛选指纹'
          placeholder='按片段筛选已添加的指纹…'
          value={filter}
          onChange={(event) => {
            setFilter(event.target.value)
            setVisibleLimit(VISIBLE_PAGE_SIZE)
          }}
        />
      ) : null}

      {shown.length ? (
        <div className='space-y-2'>
          <ul className='max-h-72 space-y-2 overflow-y-auto pr-1'>
            {shown.map(({ sig, index }) => (
              <li key={sig} className='set-rule'>
                <div className='set-rule-fields items-center justify-between gap-2'>
                  <div className='flex min-w-0 flex-1 items-center gap-2'>
                    <span className='set-hint shrink-0'>#{index + 1}</span>
                    <code
                      className='truncate font-mono text-xs'
                      title={formatSignatureTitle(sig)}
                    >
                      {formatSignaturePreview(sig)}
                    </code>
                    <span className='set-hint shrink-0'>{sig.length} 字符</span>
                  </div>
                  <Button
                    type='button'
                    size='sm'
                    variant='destructive-outline'
                    disabled={disabled}
                    aria-label={`删除第 ${index + 1} 条指纹`}
                    onClick={() => {
                      commit(signatures.filter((_, i) => i !== index))
                      setFeedback(null)
                    }}
                  >
                    <Trash2 aria-hidden />
                    删除
                  </Button>
                </div>
              </li>
            ))}
          </ul>
          {remaining > 0 ? (
            <div className='flex items-center gap-2'>
              <Button
                type='button'
                size='sm'
                variant='outline'
                onClick={() =>
                  setVisibleLimit((prev) => prev + VISIBLE_PAGE_SIZE)
                }
              >
                显示更多（还有 {remaining} 条）
              </Button>
            </div>
          ) : null}
        </div>
      ) : signatures.length > 0 ? (
        <p className='set-hint'>没有匹配的指纹。</p>
      ) : null}
    </div>
  )
}
