import { useRef, useState } from 'react'
import { Link } from '@tanstack/react-router'
import { ArrowRight, Check, Copy, Terminal } from 'lucide-react'
import { toast } from 'sonner'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import {
  buildClientSnippets,
  type ClientSnippetId,
} from '@/lib/client-snippets'
import { copyText } from '@/lib/clipboard'
import { apiBase } from '@/lib/session'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'

export type RevealedKey = {
  title: string
  name?: string
  id?: string
  key: string
}

function gatewayOrigin() {
  if (typeof location !== 'undefined' && typeof localStorage !== 'undefined') {
    const configured = apiBase().replace(/\/$/, '')
    if (configured) return configured
  }
  if (typeof location !== 'undefined' && location.origin) {
    return location.origin.replace(/\/$/, '')
  }
  return 'http://127.0.0.1:8787'
}

export function KeyRevealDialog({
  value,
  onClose,
}: {
  value: RevealedKey | null
  onClose: () => void
}) {
  const plain = value?.key || ''
  const fieldRef = useRef<HTMLTextAreaElement>(null)
  const [snippetTab, setSnippetTab] = useState<ClientSnippetId>('claude')
  const [copiedKey, setCopiedKey] = useState<string | null>(null)
  const base = gatewayOrigin()

  const snippets = buildClientSnippets({ baseUrl: base, apiKey: plain })
  const activeSnippet =
    snippets.find((item) => item.id === snippetTab) ?? snippets[0]

  function selectKey() {
    fieldRef.current?.focus()
    fieldRef.current?.select()
  }

  async function copy() {
    if (!plain) {
      toast.error('没有可复制的密钥')
      return
    }
    if (await copyText(plain)) {
      toast.success('已复制明文密钥，请妥善保存')
      return
    }
    selectKey()
    toast.error(
      '浏览器拒绝写入剪贴板，已选中密钥，请按 Ctrl+C（Mac 为 ⌘+C）复制'
    )
  }

  async function copyCode(text: string, marker: string, successText: string) {
    const ok = await copyText(text)
    if (ok) {
      setCopiedKey(marker)
      toast.success(successText)
      window.setTimeout(() => setCopiedKey(null), 1800)
    } else {
      toast.error('复制失败，请手动选中命令复制')
    }
  }

  return (
    <Dialog open={!!value} onOpenChange={(open) => !open && onClose()}>
      <DialogContent className='sm:max-w-xl'>
        <DialogHeader>
          <DialogTitle>
            {value?.title || '密钥'}
            {value?.name ? ` · ${value.name}` : ''}
          </DialogTitle>
        </DialogHeader>
        <p className='text-xs text-muted-foreground'>
          {value?.id ? (
            <span className='font-mono'>{value.id}</span>
          ) : (
            '明文仅在此弹层展示'
          )}
        </p>
        <textarea
          ref={fieldRef}
          readOnly
          rows={2}
          aria-label='明文密钥'
          spellCheck={false}
          {...NO_AUTOFILL_INPUT_PROPS}
          value={plain}
          onFocus={(e) => e.currentTarget.select()}
          className='w-full resize-none rounded-md border bg-muted/40 p-3 font-mono text-sm break-all outline-none focus-visible:ring-2 focus-visible:ring-ring'
        />
        <p className='text-xs text-destructive'>
          关闭后列表仍只显示脱敏片段。可还原的密钥之后还能再点「查看」或「复制」。
        </p>
        {plain ? (
          <div className='space-y-2 rounded-lg border bg-muted/20 p-3'>
            <div className='flex flex-wrap items-center justify-between gap-2'>
              <span className='inline-flex items-center gap-1.5 text-xs font-medium'>
                <Terminal className='size-3.5 text-primary' aria-hidden />
                立即接入
              </span>
              <span className='font-mono text-[11px] text-muted-foreground'>
                {base}/v1
              </span>
            </div>
            <Tabs
              value={snippetTab}
              onValueChange={(v) => setSnippetTab(v as ClientSnippetId)}
            >
              <div className='flex flex-wrap items-center justify-between gap-2'>
                <TabsList className='h-8'>
                  {snippets.map((item) => (
                    <TabsTrigger
                      key={item.id}
                      value={item.id}
                      className='text-xs'
                    >
                      {item.label}
                    </TabsTrigger>
                  ))}
                </TabsList>
                <Button
                  type='button'
                  size='sm'
                  variant='outline'
                  className='h-7 text-xs'
                  onClick={() =>
                    void copyCode(
                      activeSnippet.code,
                      `main:${activeSnippet.id}`,
                      activeSnippet.id === 'codex'
                        ? '已复制 config.toml'
                        : '已复制接入命令'
                    )
                  }
                >
                  {copiedKey === `main:${activeSnippet.id}` ? (
                    <Check aria-hidden className='size-3.5' />
                  ) : (
                    <Copy aria-hidden className='size-3.5' />
                  )}
                  {copiedKey === `main:${activeSnippet.id}`
                    ? '已复制'
                    : activeSnippet.id === 'codex'
                      ? '复制配置'
                      : '复制接入命令'}
                </Button>
              </div>
              {snippets.map((item) => (
                <TabsContent
                  key={item.id}
                  value={item.id}
                  className='mt-2 space-y-2'
                >
                  <div className='flex items-center justify-between gap-2 text-[11px] text-muted-foreground'>
                    <code className='font-mono'>{item.file}</code>
                    <span className='truncate'>{item.hint}</span>
                  </div>
                  <pre className='max-h-44 overflow-x-auto rounded-md border bg-background p-2.5 font-mono text-[11.5px] leading-relaxed'>
                    {item.code}
                  </pre>
                  {item.envCommand ? (
                    <div className='space-y-1'>
                      <div className='flex items-center justify-between gap-2'>
                        <span className='text-[11px] text-muted-foreground'>
                          终端环境变量（配合上方配置使用）
                        </span>
                        <Button
                          type='button'
                          size='sm'
                          variant='outline'
                          className='h-6 px-2 text-[11px]'
                          onClick={() =>
                            void copyCode(
                              item.envCommand!,
                              `env:${item.id}`,
                              '已复制环境变量命令'
                            )
                          }
                        >
                          {copiedKey === `env:${item.id}` ? (
                            <Check aria-hidden className='size-3' />
                          ) : (
                            <Copy aria-hidden className='size-3' />
                          )}
                          {copiedKey === `env:${item.id}`
                            ? '已复制'
                            : '复制环境变量'}
                        </Button>
                      </div>
                      <pre className='overflow-x-auto rounded-md border bg-background p-2 font-mono text-[11.5px] leading-relaxed'>
                        {item.envCommand}
                      </pre>
                    </div>
                  ) : null}
                </TabsContent>
              ))}
            </Tabs>
          </div>
        ) : null}
        <DialogFooter className='flex-wrap gap-2 sm:justify-between'>
          <Button asChild type='button' variant='ghost' size='sm'>
            <Link to='/logs' onClick={onClose}>
              去日志看请求
              <ArrowRight aria-hidden className='size-3.5' />
            </Link>
          </Button>
          <div className='flex items-center gap-2'>
            <Button type='button' variant='outline' onClick={onClose}>
              关闭
            </Button>
            <Button type='button' onClick={() => void copy()}>
              <Copy aria-hidden className='size-4' />
              复制密钥
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
