import { useState, useSyncExternalStore } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ClipboardList, ChevronRight } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { fmtExpiresAt } from '@/lib/format'
import { onPanelSessionChanged, sessionEpoch } from '@/lib/session'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { ConfirmDialog } from '@/components/confirm-dialog'

const path = '/api/panel/quota-reconciliation'
const queryKey = ['panel', 'quota-reconciliation'] as const

type Hold = {
  op_id: string
  api_key_id: string
  key_name: string | null
  request_id: string
  dispatched_at: string
  state: 'pending' | 'uncertain'
  uncertain_resolvable?: boolean
  wait_seconds?: number
  model: string | null
  slot: string | null
}

type Page = {
  pending: number
  uncertain: number
  page_size: number
  items: Hold[]
  budget: { used: number; limit: number; held: number } | null
}

type Choice = { item: Hold; decision: 'release' | 'used' }

export function QuotaEntry({
  item,
  onChoose,
}: {
  item: Hold
  onChoose: (choice: Choice) => void
}) {
  const pending = item.state === 'pending'
  const canResolve = pending || item.uncertain_resolvable === true
  return (
    <li className='space-y-3 rounded-lg border p-4 text-sm wrap-anywhere'>
      <div className='flex flex-wrap items-center justify-between gap-1'>
        <strong>{item.key_name || item.api_key_id}</strong>
        <span
          className={
            pending ? 'font-medium text-warn-3' : 'text-muted-foreground'
          }
        >
          {pending ? '待核对' : '还不能确定'} · 占用 1 次
        </span>
      </div>
      <dl className='grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm [&>dt]:text-muted-foreground'>
        <dt>密钥 ID</dt>
        <dd>{item.api_key_id}</dd>
        <dt>派发时间</dt>
        <dd>{fmtExpiresAt(item.dispatched_at)}</dd>
        <dt>请求号</dt>
        <dd className='font-mono'>{item.request_id || '查不到'}</dd>
        <dt>模型</dt>
        <dd>{item.model || '查不到'}</dd>
        <dt>槽位</dt>
        <dd>{item.slot || '查不到'}</dd>
      </dl>
      {pending || item.uncertain_resolvable != null ? (
        <>
          <p className='text-muted-foreground'>
            {pending
              ? '网关记录派发后已退出，未记录最终结果。'
              : '无法确认原网关是否退出，请先核实请求已结束及上游执行结果。'}
            {canResolve
              ? '退回会释放 1 次，记为已用会消耗 1 次。金额未知，不补扣。'
              : item.wait_seconds && item.wait_seconds > 0
                ? `还需等待约 ${Math.ceil(item.wait_seconds / 60)} 分钟。`
                : '暂不能处理，请刷新后核对。'}
          </p>
          <div className='flex flex-wrap gap-2'>
            <Button
              variant='outline'
              disabled={!canResolve}
              onClick={() => onChoose({ item, decision: 'release' })}
            >
              上游没执行，退回 1 次
            </Button>
            <Button
              variant='outline'
              disabled={!canResolve}
              onClick={() => onChoose({ item, decision: 'used' })}
            >
              上游已执行，记为已用
            </Button>
          </div>
        </>
      ) : (
        <p className='text-muted-foreground'>
          已记录派发，缺少最终结果。无法确认原网关是否退出，保留预占，暂不能处理。
        </p>
      )}
    </li>
  )
}

type ReviewProps = { keyId?: string; onDemand?: boolean }

export function QuotaReminder(props: ReviewProps) {
  const epoch = useSyncExternalStore(
    onPanelSessionChanged,
    sessionEpoch,
    sessionEpoch
  )
  return <Review key={epoch} epoch={epoch} {...props} />
}

function Review({ keyId, epoch, onDemand }: ReviewProps & { epoch: number }) {
  const [open, setOpen] = useState(false)
  const [offset, setOffset] = useState(0)
  const [choice, setChoice] = useState<Choice | null>(null)
  const qc = useQueryClient()
  const query = useQuery({
    queryKey: [...queryKey, epoch, keyId, offset, open],
    enabled: !onDemand || open,
    queryFn: ({ signal }) => {
      const params = new URLSearchParams({ offset: String(offset) })
      if (keyId) params.set('key_id', keyId)
      if (!open) params.set('summary', 'true')
      return api<Page>(`${path}?${params}`, { signal })
    },
    refetchInterval: 60000,
    retry: false,
    gcTime: 0,
    meta: { silent: true },
  })
  const action = useMutation({
    mutationFn: ({ item, decision }: Choice) => {
      if (epoch !== sessionEpoch())
        throw new Error('登录会话已变更，请重新核对')
      return api<{ replayed: boolean }>(path, {
        method: 'POST',
        body: JSON.stringify({
          op_id: item.op_id,
          decision,
          ...(item.state === 'uncertain' && { allow_uncertain: true }),
        }),
      })
    },
    onSuccess: ({ replayed }, { decision }) => {
      if (epoch === sessionEpoch())
        toast.success(
          replayed
            ? '已按相同结果处理，无需重复操作'
            : decision === 'release'
              ? '已退回 1 次'
              : '已记为使用 1 次，未补扣金额'
        )
    },
    onError: (error) => {
      if (epoch === sessionEpoch()) toast.error(error.message)
    },
    onSettled: async () => {
      setChoice(null)
      await Promise.all([
        qc.invalidateQueries({ queryKey }),
        qc.invalidateQueries({ queryKey: ['panel', 'api-keys'] }),
      ])
    },
    retry: false,
    meta: { silent: true },
  })
  const data = query.data
  const pendingOnly = !onDemand && !keyId
  const uncertain = pendingOnly ? 0 : (data?.uncertain ?? 0)
  const total = (data?.pending ?? 0) + uncertain
  const items = pendingOnly
    ? data?.items.filter((item) => item.state === 'pending')
    : data?.items
  const budget = data?.budget
  const release = choice?.decision === 'release'
  if (pendingOnly && !open && !total && !query.isError) return null
  return (
    <>
      {budget && (
        <div className='mb-3 flex flex-wrap gap-x-5 gap-y-1 rounded-lg bg-muted px-3 py-2 text-sm tabular-nums'>
          <span>已用 {budget.used} 次</span>
          <span>待核对 {data.pending} 次</span>
          {data.uncertain > 0 && <span>还不能确定 {data.uncertain} 次</span>}
          <span>
            {budget.limit > 0
              ? `可用 ${Math.max(0, budget.limit - budget.used - budget.held)} 次`
              : '不限次数'}
          </span>
        </div>
      )}
      {onDemand ? (
        <Button variant='outline' onClick={() => setOpen(true)}>
          <ClipboardList aria-hidden />
          核对请求次数
        </Button>
      ) : query.isError ? (
        <Button variant='outline' onClick={() => void query.refetch()}>
          待核对清单加载失败，重试
        </Button>
      ) : data && total > 0 ? (
        <Button
          className='mb-3 h-auto w-full justify-start py-3 text-left whitespace-normal'
          variant='outline'
          onClick={() => setOpen(true)}
        >
          <ClipboardList aria-hidden className='text-warn-3' />
          <span>
            请求次数待核对 {data.pending} 条
            {uncertain > 0 ? ` · 还不能确定 ${uncertain} 条` : ''}
          </span>
          <ChevronRight aria-hidden className='ms-auto' />
        </Button>
      ) : null}
      <Dialog
        open={open}
        onOpenChange={(v) => {
          setOpen(v)
          if (!v) setOffset(0)
        }}
      >
        <DialogContent className='sm:max-w-xl'>
          <DialogHeader>
            <DialogTitle>核对请求次数</DialogTitle>
            <DialogDescription>
              请先查证上游执行记录。无法确定时请保留预占，系统不会自动退回。
            </DialogDescription>
          </DialogHeader>
          {query.isError ? (
            <Button variant='outline' onClick={() => void query.refetch()}>
              加载失败，重试
            </Button>
          ) : !data ? (
            <p>正在加载…</p>
          ) : (
            <>
              <div className='flex flex-wrap gap-4 text-sm'>
                <strong>待核对 {data.pending} 条</strong>
                {!pendingOnly && (
                  <span className='text-muted-foreground'>
                    还不能确定 {uncertain} 条
                  </span>
                )}
              </div>
              {items?.length ? (
                <ul className='min-h-0 space-y-3 overflow-y-auto'>
                  {items.map((item) => (
                    <QuotaEntry
                      key={item.op_id}
                      item={item}
                      onChoose={setChoice}
                    />
                  ))}
                </ul>
              ) : (
                <p className='text-sm text-muted-foreground'>
                  本页已无待核对记录
                </p>
              )}
              {(offset > 0 || total > data.page_size) && (
                <div className='flex justify-between'>
                  <Button
                    variant='outline'
                    disabled={!offset}
                    onClick={() =>
                      setOffset(Math.max(0, offset - data.page_size))
                    }
                  >
                    上一页
                  </Button>
                  <Button
                    variant='outline'
                    disabled={offset + data.page_size >= total}
                    onClick={() => setOffset(offset + data.page_size)}
                  >
                    下一页
                  </Button>
                </div>
              )}
            </>
          )}
        </DialogContent>
      </Dialog>
      {choice && (
        <ConfirmDialog
          open
          onOpenChange={(v) => {
            if (!v) setChoice(null)
          }}
          title={release ? '确认上游没执行？' : '确认上游已执行？'}
          desc={
            <span className='block wrap-anywhere'>
              {choice.item.key_name || choice.item.api_key_id} · 请求号{' '}
              {choice.item.request_id}
              <br />
              {choice.item.state === 'uncertain' && (
                <strong className='block text-warn-3'>
                  无法确认原网关是否退出。请求可能仍在执行，误判会导致次数记错。请核实该请求已结束，无法确认请取消。
                </strong>
              )}
              {release
                ? '释放这 1 次预占，已用次数和金额不变。'
                : '把这 1 次预占记为已用。金额未知，不补扣。'}
              确认后不能撤销。
            </span>
          }
          confirmText={release ? '确认退回 1 次' : '确认记为已用'}
          isLoading={action.isPending}
          handleConfirm={() => action.mutate(choice)}
        />
      )}
    </>
  )
}
