import { useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { StatusMark } from '@/components/status-mark'
import {
  PROXY_RANDOM,
  type geminiProxySelection,
} from '@/features/proxies/account-proxy'
import { ProxySelect } from '@/features/proxies/proxy-select'
import {
  type GeminiSeats,
  geminiSeatsFullText,
  importGeminiProxyText,
} from './gemini-operations'

export function GeminiImportProxy({
  selection,
  seats,
  proxyId,
  onSelectProxy,
  pasteText,
  onPasteTextChange,
  disabled,
  status,
  onRetry,
  createdId,
}: {
  selection: ReturnType<typeof geminiProxySelection>
  seats: GeminiSeats | null | undefined
  proxyId: string
  onSelectProxy: (proxyId: string) => void
  pasteText: string
  onPasteTextChange: (text: string) => void
  disabled: boolean
  status: 'pending' | 'error' | 'success'
  onRetry?: () => void
  createdId?: string | null
}) {
  const client = useQueryClient()
  const [importing, setImporting] = useState(false)
  const [importError, setImportError] = useState<string | null>(null)

  const selectedProxy =
    selection.openExits.find((proxy) => proxy.id === proxyId) ?? null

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
      aria-label='步骤 2：配置或选择出口代理'
      className='space-y-3 rounded-lg border border-border/80 bg-card/50 p-4'
    >
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex items-center gap-2'>
          <span className='inline-flex size-5 items-center justify-center rounded-full bg-primary/12 text-xs font-semibold text-primary tabular-nums max-md:text-foreground'>
            2
          </span>
          <h3 className='text-sm font-semibold'>配置或选择出口代理</h3>
        </div>
        {selectedProxy ? (
          <StatusMark
            variant='pill'
            tone={{
              key: 'proxy',
              text: selectedProxy.status === 'ok' ? '探测正常' : '尚未测通',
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
          <span className='text-xs text-muted-foreground'>
            {proxyId === PROXY_RANDOM ? '随机代理' : '未选择代理'}
          </span>
        )}
      </div>

      <p className='text-xs text-muted-foreground'>
        规格为 Gemini 独立宿主环境，代理名额单独计算。
      </p>
      <div className='space-y-1.5'>
        <Label htmlFor='gemini-proxy' className='text-xs text-muted-foreground'>
          从现有代理池选择（SOCKS5 / HTTP）
        </Label>
        <ProxySelect
          id='gemini-proxy'
          label='选择 Gemini 出口'
          choices={selection.choices}
          actions={selection.actions}
          currentId={proxyId}
          status={status}
          onRetry={onRetry}
          value={proxyId}
          disabled={busy}
          onChange={(value) => {
            setImportError(null)
            onSelectProxy(value)
          }}
        />
        {selection.fullLimit ? (
          <p role='status' className='text-xs text-muted-foreground'>
            {geminiSeatsFullText(selection.fullLimit)}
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

      {status === 'error' ? (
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
