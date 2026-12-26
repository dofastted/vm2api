import { useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { StatusMark } from '@/components/status-mark'
import {
  geminiProxyOptionLabel,
  type GeminiProxy,
  type GeminiSeats,
  geminiSeatsFullText,
  importGeminiProxyText,
} from './gemini-operations'

/**
 * Step 1 of Gemini import: configure a new SOCKS5 / HTTP proxy inline or pick
 * an open proxy from the existing pool, with a compact summary of the selection.
 */
export function GeminiImportProxy({
  exits,
  openExits,
  seats,
  proxyId,
  onSelectProxy,
  pasteText,
  onPasteTextChange,
  disabled,
  proxiesError,
  createdId,
}: {
  exits: GeminiProxy[]
  openExits: GeminiProxy[]
  seats: GeminiSeats | null | undefined
  proxyId: string
  onSelectProxy: (proxyId: string) => void
  pasteText: string
  onPasteTextChange: (text: string) => void
  disabled: boolean
  proxiesError: boolean
  createdId?: string | null
}) {
  const client = useQueryClient()
  const [importing, setImporting] = useState(false)
  const [importError, setImportError] = useState<string | null>(null)

  const selectedProxy = openExits.find((proxy) => proxy.id === proxyId) ?? null

  async function handleImportPaste() {
    if (!pasteText.trim()) return
    setImporting(true)
    setImportError(null)
    try {
      const { proxy, reused } = await importGeminiProxyText({
        client,
        text: pasteText,
        seats,
        createdId,
      })
      onSelectProxy(proxy.id)
      onPasteTextChange('')
      toast.success(reused ? '该代理已在池中，已自动选中' : '已导入代理并选中')
    } catch (error) {
      const msg =
        error instanceof Error ? error.message : '代理导入失败，请检查格式。'
      setImportError(msg)
      toast.error(msg)
    } finally {
      setImporting(false)
    }
  }

  const busy = disabled || importing

  return (
    <section
      aria-label='步骤 1：配置或选择出口代理'
      className='space-y-3 rounded-lg border border-border/80 bg-card/50 p-4'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex items-center gap-2'>
          <span className='inline-flex size-5 items-center justify-center rounded-full bg-primary/12 text-xs font-semibold text-primary tabular-nums max-md:text-foreground'>
            1
          </span>
          <h3 className='text-sm font-semibold'>配置或选择出口代理</h3>
        </div>
        {selectedProxy ? (
          <StatusMark
            variant='pill'
            tone={{
              key: 'proxy',
              text: geminiProxyOptionLabel(selectedProxy),
              cls:
                selectedProxy.status === 'ok'
                  ? 'ok'
                  : selectedProxy.status === 'fail' ||
                      selectedProxy.status === 'dead'
                    ? 'bad'
                    : 'none',
            }}
          />
        ) : (
          <span className='text-xs text-muted-foreground'>未选择代理</span>
        )}
      </div>

      <div className='space-y-1.5'>
        <Label htmlFor='gemini-proxy' className='text-xs text-muted-foreground'>
          从现有代理池选择（SOCKS5 / HTTP）
        </Label>
        <select
          id='gemini-proxy'
          className='block h-9 w-full rounded-md border border-input bg-background px-2.5 text-sm shadow-xs outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-50'
          disabled={busy}
          value={proxyId}
          onChange={(event) => {
            setImportError(null)
            onSelectProxy(event.target.value)
          }}
        >
          <option value=''>选择 SOCKS5 / HTTP 代理</option>
          {openExits.map((proxy) => (
            <option key={proxy.id} value={proxy.id}>
              {geminiProxyOptionLabel(proxy)}
            </option>
          ))}
        </select>
        {seats && exits.length && !openExits.length ? (
          <p role='status' className='text-xs text-muted-foreground'>
            {geminiSeatsFullText(seats.limit)}
          </p>
        ) : null}
      </div>

      <div className='space-y-1.5'>
        <Label
          htmlFor='gemini-proxy-paste'
          className='text-xs text-muted-foreground'
        >
          或直接粘贴一条新代理（SOCKS5 / HTTP）
        </Label>
        <div className='flex flex-col gap-2 sm:flex-row sm:items-start'>
          <Textarea
            id='gemini-proxy-paste'
            rows={2}
            spellCheck={false}
            aria-label='粘贴代理配置'
            placeholder={
              'host:port:user:pass\nsocks5://user:pass@host:1080\nhttp://user:pass@host:8080'
            }
            className='min-h-0 flex-1 font-mono text-xs'
            disabled={busy}
            value={pasteText}
            onChange={(event) => {
              setImportError(null)
              onPasteTextChange(event.target.value)
            }}
          />
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='shrink-0 sm:mt-0.5'
            loading={importing}
            disabled={busy || !pasteText.trim()}
            onClick={() => void handleImportPaste()}
          >
            导入并选用
          </Button>
        </div>
        <p className='text-xs text-muted-foreground'>
          支持 IPv4 或域名 SOCKS5 / HTTP
          代理；账密仅入库不回显，若代理已在池中会自动选中。
        </p>
      </div>

      {proxiesError ? (
        <p role='alert' className='text-xs text-destructive'>
          读取代理列表失败。
        </p>
      ) : null}
      {importError ? (
        <p role='alert' className='text-xs text-destructive'>
          {importError}
        </p>
      ) : null}
    </section>
  )
}
