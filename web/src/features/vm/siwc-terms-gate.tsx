/* eslint-disable react-refresh/only-export-components */
import { useEffect, useId, useState, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, ExternalLink, FileText, RefreshCw } from 'lucide-react'
import { toast } from 'sonner'
import { isApiError } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Label } from '@/components/ui/label'
import {
  acceptSiwcTerms,
  siwcTermsQueryOptions,
  type SiwcTermsDocument,
  type SiwcTermsState,
} from './siwc'

export function useSiwcTerms() {
  const qc = useQueryClient()
  const query = useQuery(siwcTermsQueryOptions())

  const accept = useMutation({
    mutationFn: ({
      version,
      confirmation,
    }: {
      version: string
      confirmation: string
    }) => acceptSiwcTerms(version, confirmation),
    onSuccess: (next) => {
      qc.setQueryData(siwcTermsQueryOptions().queryKey, next)
      toast.success('已确认 SIWC 风险提示')
    },
    onError: (error: Error) => {
      if (isApiError(error) && error.code === 'siwc_terms_version_mismatch') {
        void qc.invalidateQueries({
          queryKey: siwcTermsQueryOptions().queryKey,
        })
        toast.error('风险提示版本已更新，请重新确认')
        return
      }
      toast.error(error.message)
    },
  })

  return { query, accept }
}

function SiwcTermsBody({ terms }: { terms: SiwcTermsDocument }) {
  return (
    <div className='space-y-3 text-sm'>
      <div className='flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground'>
        <span>版本：{terms.version}</span>
        {terms.official_terms_url ? (
          <a
            href={terms.official_terms_url}
            target='_blank'
            rel='noopener noreferrer'
            className='inline-flex items-center gap-1 underline hover:text-foreground'
          >
            查看 OpenAI 官方 SIWC 条款原文
            <ExternalLink className='size-3' aria-hidden='true' />
          </a>
        ) : null}
      </div>

      <div className='space-y-2.5'>
        {terms.sections.map((section, idx) => (
          <section
            key={`${section.title}-${idx}`}
            className='space-y-1 rounded-md border border-border/70 bg-muted/25 px-3 py-2.5'
          >
            <h3 className='text-xs font-semibold text-foreground'>
              {section.title}
            </h3>
            <p className='text-xs leading-relaxed break-words text-muted-foreground'>
              {section.text}
            </p>
          </section>
        ))}
      </div>

      {terms.lawyer_reviewed === false ? (
        <p className='text-xs text-muted-foreground'>
          提示：以上内容为产品风险提示，未经律师审阅，不构成法律意见。
        </p>
      ) : null}
    </div>
  )
}

function SiwcTermsConsentCard({
  state,
  pending,
  onAccept,
}: {
  state: SiwcTermsState
  pending: boolean
  onAccept: () => void
}) {
  const checkboxId = useId()
  const [checked, setChecked] = useState(false)
  const { terms } = state

  useEffect(() => {
    setChecked(false)
  }, [terms.version])

  return (
    <div
      role='region'
      aria-label={terms.title}
      className='max-w-3xl space-y-4 rounded-lg border border-amber-500/40 bg-card p-4 sm:p-5'
    >
      <div className='flex items-start gap-2.5'>
        <AlertTriangle
          className='mt-0.5 size-4 shrink-0 text-amber-600 dark:text-amber-400'
          aria-hidden='true'
        />
        <div className='min-w-0 space-y-1'>
          <h2 className='text-base font-semibold text-foreground'>
            {terms.title}
          </h2>
          <p className='text-xs text-muted-foreground'>
            首次使用 SIWC
            导入前请完整阅读以下风险提示并主动勾选确认，确认一次后单台与批量导入通用、不再重复弹窗。
          </p>
        </div>
      </div>

      <SiwcTermsBody terms={terms} />

      <div className='space-y-3 border-t pt-3'>
        <div className='flex items-start gap-2.5'>
          <Checkbox
            id={checkboxId}
            checked={checked}
            disabled={pending}
            onCheckedChange={(value) => setChecked(value === true)}
            className='mt-0.5'
          />
          <Label
            htmlFor={checkboxId}
            className='cursor-pointer text-xs leading-relaxed font-medium text-foreground'
          >
            {terms.confirmation}
          </Label>
        </div>
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            type='button'
            size='sm'
            disabled={!checked || pending}
            loading={pending}
            onClick={onAccept}
          >
            同意并继续
          </Button>
        </div>
      </div>
    </div>
  )
}

/** 只读重看风险提示弹窗（不包含撤回或重新同意操作）。 */
export function SiwcTermsDialog({
  open,
  onOpenChange,
  state,
}: {
  open: boolean
  onOpenChange: (next: boolean) => void
  state: SiwcTermsState
}) {
  const { terms, consent } = state
  const shownVersion = consent.accepted_version || terms.version
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className='sm:max-w-2xl'>
        <DialogHeader>
          <DialogTitle>{terms.title}</DialogTitle>
          <DialogDescription>
            已确认版本 {shownVersion}
            {consent.accepted_by ? `（${consent.accepted_by}）` : ''}
            {consent.accepted_at
              ? ` · ${fmtExpiresAt(consent.accepted_at)}`
              : ''}
          </DialogDescription>
        </DialogHeader>

        <SiwcTermsBody terms={terms} />

        <DialogFooter>
          <Button
            type='button'
            size='sm'
            variant='outline'
            onClick={() => onOpenChange(false)}
          >
            关闭
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function SiwcTermsStatusBar({ state }: { state: SiwcTermsState }) {
  const [open, setOpen] = useState(false)
  const shownVersion = state.consent.accepted_version || state.terms.version
  return (
    <>
      <div className='flex flex-wrap items-center justify-between gap-2 rounded-md border border-border/70 bg-muted/30 px-3 py-2 text-xs'>
        <span className='inline-flex items-center gap-1.5 text-muted-foreground'>
          <FileText className='size-3.5 shrink-0' aria-hidden='true' />
          已确认 SIWC 风险提示（版本 {shownVersion}）
        </span>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          className='h-7 px-2 text-xs'
          onClick={() => setOpen(true)}
        >
          查看风险提示
        </Button>
      </div>
      <SiwcTermsDialog open={open} onOpenChange={setOpen} state={state} />
    </>
  )
}

/**
 * SIWC 一次性风险提示门禁：
 * - 未加载/出错/已关闭/首次未确认时 fail-closed，不展示上号表单；
 * - 确认一次后对单台与批量持续有效，不再重复弹窗，顶部仅保留只读重看入口。
 */
export function SiwcTermsGate({
  children,
  compact,
}: {
  children: ReactNode
  compact?: boolean
}) {
  const { query, accept } = useSiwcTerms()

  if (query.isPending) {
    return (
      <div className='rounded-lg border border-dashed px-4 py-6 text-center text-xs text-muted-foreground'>
        正在读取 SIWC 风险提示…
      </div>
    )
  }

  if (query.isError || !query.data) {
    return (
      <div
        role='alert'
        className='max-w-2xl space-y-2 rounded-lg border border-destructive/40 bg-destructive/5 px-4 py-3 text-xs'
      >
        <p className='font-medium text-destructive'>
          读取 SIWC 风险提示失败：{query.error?.message || '请稍后重试'}
        </p>
        <p className='text-muted-foreground'>
          未能确认当前账号的风险提示状态，已暂停 SIWC 导入入口。
        </p>
        <Button
          type='button'
          size='sm'
          variant='outline'
          onClick={() => void query.refetch()}
        >
          <RefreshCw className='size-3.5' aria-hidden='true' />
          重新加载
        </Button>
      </div>
    )
  }

  const state = query.data
  if (!state.enabled) {
    return (
      <div
        role='status'
        className='max-w-2xl rounded-lg border border-border/80 bg-muted/30 px-4 py-3 text-xs text-muted-foreground'
      >
        SIWC 功能当前已关闭，无法进行 SIWC 导入。
      </div>
    )
  }

  if (!state.usable) {
    return (
      <SiwcTermsConsentCard
        state={state}
        pending={accept.isPending}
        onAccept={() =>
          accept.mutate({
            version: state.terms.version,
            confirmation: state.terms.confirmation,
          })
        }
      />
    )
  }

  return (
    <div className={compact ? 'space-y-3' : 'space-y-4'}>
      <SiwcTermsStatusBar state={state} />
      {children}
    </div>
  )
}
