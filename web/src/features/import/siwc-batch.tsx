import { useMemo, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { Vm } from '@/types/panel-vm'
import type { StatusTone } from '@/types/status'
import { Check, Copy } from 'lucide-react'
import { toast } from 'sonner'
import { copyText } from '@/lib/clipboard'
import { isCodexVm, vmHasAccount } from '@/lib/vm-kind'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { StatusMark } from '@/components/status-mark'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { NodeChip } from '@/features/vm/node-chip'
import {
  matchSiwcCallbacks,
  SIWC_AGENT_NAME,
  type SiwcRow,
} from '@/features/vm/siwc'
import { SiwcLinkActions } from '@/features/vm/siwc-panel'
import { SiwcTermsGate } from '@/features/vm/siwc-terms-gate'
import {
  currentBatchProxy,
  PROXY_RANDOM,
  type BatchProxyChoice,
} from './batch-proxy'
import {
  BatchApplyAllProxyBar,
  BatchProxyPoolBanner,
  BatchProxySelect,
  useBatchProxyOptions,
  type BatchProxyOptionsState,
} from './batch-proxy-select'
import {
  allSiwcLinks,
  generateForExistingSlot,
  removeSiwcLeftovers,
  retrySiwcNewRow,
  setSiwcRowProxyChoice,
  SIWC_BATCH_MAX,
  siwcLeftoverRows,
  startSiwcCreateBatch,
  submitAllSiwcCallbacks,
  useSiwcBatch,
  type SiwcNewSlotRow,
} from './siwc-batch-store'

function canSignIn(vm: Vm): boolean {
  if (vm.can_import_credential != null) return vm.can_import_credential
  return Boolean(vm.proxy?.host || vm.proxy_id)
}

const tone = (cls: StatusTone['cls'], text: string): StatusTone => ({
  key: cls,
  cls,
  text,
})

const NEW_ROW_TONE: Record<SiwcNewSlotRow['status'], StatusTone> = {
  running: tone('caution', '进行中'),
  waiting: tone('none', '待登录'),
  done: tone('ok', '已上号'),
  failed: tone('bad', '失败'),
}

export function SiwcBatch() {
  const qc = useQueryClient()
  const dash = useQuery(dashboardQueryOptions())
  const proxyState = useBatchProxyOptions()
  const now = useNow(1000)

  const newRows = useSiwcBatch((state) => state.newRows)
  const existingRows = useSiwcBatch((state) => state.existingRows)

  const [agentName, setAgentName] = useState(SIWC_AGENT_NAME)
  const [createCount, setCreateCount] = useState('3')
  const [overrides, setOverrides] = useState<Record<number, BatchProxyChoice>>(
    {}
  )
  const [text, setText] = useState('')
  const [submitting, setSubmitting] = useState(false)
  const [confirming, setConfirming] = useState(false)

  const n = Number(createCount)
  const validCount = Number.isInteger(n) && n >= 1 && n <= SIWC_BATCH_MAX
  const draftChoices = useMemo(
    () =>
      validCount
        ? Array.from({ length: n }, (_, i) => overrides[i] ?? PROXY_RANDOM)
        : [],
    [validCount, n, overrides]
  )

  const createBatch = useMutation({
    mutationFn: () => startSiwcCreateBatch(qc, agentName, draftChoices),
  })
  const cleanup = useMutation({
    mutationFn: () => removeSiwcLeftovers(qc),
    onSettled: () => setConfirming(false),
  })

  const createdVmIds = new Set(newRows.flatMap((r) => (r.vmId ? [r.vmId] : [])))
  const existingVms = (dash.data?.vms || []).filter(
    (vm) =>
      !createdVmIds.has(vm.id) &&
      (existingRows[vm.id] ||
        (isCodexVm(vm) && !vm.gemini && !vmHasAccount(vm)))
  )

  const links = allSiwcLinks({ newRows, existingRows })
  const urls = links.map((l) => l.authUrl).filter(Boolean)
  const lines = matchSiwcCallbacks(text, links, now)
  const ready = lines.flatMap((line) => (line.link ? [line] : []))
  const issues = lines.filter((line) => line.issue)
  const leftovers = siwcLeftoverRows(newRows).length

  const applyAllDraft = (choice: BatchProxyChoice) => {
    const next: Record<number, BatchProxyChoice> = {}
    for (let i = 0; i < draftChoices.length; i += 1) next[i] = choice
    setOverrides(next)
  }

  async function copyAllLinks() {
    if (!urls.length) return
    if (await copyText(urls.join('\n'))) {
      toast.success(
        urls.length > 1 ? `已复制 ${urls.length} 条授权链接` : '已复制授权链接'
      )
    } else {
      toast.error('复制失败')
    }
  }

  async function submit() {
    setSubmitting(true)
    try {
      const { done, failed, remainingText } = await submitAllSiwcCallbacks(
        qc,
        text,
        now
      )
      setText(remainingText)
      if (done) toast.success(`${done} 台已完成 SIWC 上号`)
      if (failed) toast.error(`${failed} 台没有完成，原因见列表`)
    } finally {
      setSubmitting(false)
    }
  }

  return (
    <SiwcTermsGate>
      <div className='max-w-4xl space-y-6'>
        <div className='space-y-2'>
          <p className='text-sm text-muted-foreground'>
            用 ChatGPT 登录给多台 GPT
            槽上号。可填数量从零新建槽并逐个选代理，也可直接给已有空槽生成链接。
            打开链接前请将浏览器切到对应出口，浏览器不会自动使用槽位代理。
          </p>
          <div className='max-w-xs space-y-1'>
            <Label htmlFor='siwc-batch-agent'>应用名</Label>
            <Input
              id='siwc-batch-agent'
              value={agentName}
              maxLength={128}
              onChange={(event) => setAgentName(event.target.value)}
              placeholder={SIWC_AGENT_NAME}
            />
          </div>
          <BatchProxyPoolBanner state={proxyState} />
        </div>

        <section
          aria-labelledby='siwc-batch-create'
          className='space-y-3 rounded-lg border border-border/80 bg-card/50 p-3 sm:p-4'
        >
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <h2 id='siwc-batch-create' className='text-sm font-semibold'>
              1. 从零新建槽并生成链接
            </h2>
            {urls.length ? (
              <Button
                type='button'
                size='sm'
                variant='outline'
                onClick={() => void copyAllLinks()}
              >
                <Copy className='size-3.5' aria-hidden='true' />
                复制全部 {urls.length} 条链接
              </Button>
            ) : null}
          </div>
          <form
            autoComplete='off'
            className='space-y-3'
            onSubmit={(event) => {
              event.preventDefault()
              if (validCount) createBatch.mutate()
            }}
          >
            <div className='space-y-1.5'>
              <Label htmlFor='siwc-batch-count'>
                新建槽位数（最多 {SIWC_BATCH_MAX}）
              </Label>
              <div className='flex flex-wrap items-center gap-2'>
                <Input
                  id='siwc-batch-count'
                  type='number'
                  min={1}
                  max={SIWC_BATCH_MAX}
                  className='w-28'
                  value={createCount}
                  onChange={(event) => setCreateCount(event.target.value)}
                />
                <Button
                  type='submit'
                  size='sm'
                  disabled={!validCount || createBatch.isPending || submitting}
                  loading={createBatch.isPending}
                >
                  建槽并生成链接
                </Button>
              </div>
            </div>

            {draftChoices.length ? (
              <div className='space-y-2'>
                <BatchApplyAllProxyBar
                  state={proxyState}
                  count={draftChoices.length}
                  disabled={createBatch.isPending || submitting}
                  onApplyAll={applyAllDraft}
                />
                <ul className='max-h-64 divide-y overflow-y-auto rounded-md border'>
                  {draftChoices.map((choice, idx) => (
                    <li
                      key={idx}
                      className='flex flex-col gap-2 px-3 py-2 sm:flex-row sm:items-center sm:justify-between'
                    >
                      <span className='text-sm font-medium tabular-nums'>
                        新建槽位 {idx + 1}
                      </span>
                      <BatchProxySelect
                        value={choice}
                        onChange={(next) =>
                          setOverrides((prev) => ({ ...prev, [idx]: next }))
                        }
                        state={proxyState}
                        disabled={createBatch.isPending || submitting}
                        ariaLabel={`新建槽位 ${idx + 1} 的代理`}
                        className='w-full min-w-0 sm:w-64'
                      />
                    </li>
                  ))}
                </ul>
              </div>
            ) : null}
            {createBatch.error ? (
              <p role='alert' className='text-sm text-destructive'>
                {createBatch.error.message}
              </p>
            ) : null}
          </form>

          {newRows.length ? (
            <div className='space-y-2 pt-2'>
              <div className='flex flex-wrap items-center justify-between gap-2'>
                <p className='text-xs text-muted-foreground tabular-nums'>
                  本批新建：{newRows.length} 台 · 已上号{' '}
                  {newRows.filter((r) => r.status === 'done').length} · 待登录{' '}
                  {newRows.filter((r) => r.status === 'waiting').length} · 失败{' '}
                  {newRows.filter((r) => r.status === 'failed').length}
                </p>
                <div className='flex flex-wrap gap-2'>
                  {leftovers ? (
                    <Button
                      type='button'
                      size='sm'
                      variant='outline'
                      onClick={() => setConfirming(true)}
                    >
                      清理空槽 {leftovers}
                    </Button>
                  ) : null}
                  <Button
                    type='button'
                    size='sm'
                    variant='outline'
                    disabled={
                      leftovers > 0 ||
                      newRows.some((r) => r.status === 'running')
                    }
                    onClick={() => useSiwcBatch.setState({ newRows: [] })}
                  >
                    清空新建列表
                  </Button>
                </div>
              </div>
              <ul className='max-h-[28rem] divide-y overflow-y-auto rounded-lg border'>
                {newRows.map((row) => (
                  <NewSlotRow
                    key={row.key}
                    row={row}
                    proxyState={proxyState}
                    disabled={submitting}
                    onRetry={() => void retrySiwcNewRow(qc, row, agentName)}
                  />
                ))}
              </ul>
            </div>
          ) : null}
        </section>

        <section
          aria-labelledby='siwc-batch-slots'
          className='space-y-2 rounded-lg border border-border/80 bg-card/50 p-3 sm:p-4'
        >
          <h2 id='siwc-batch-slots' className='text-sm font-semibold'>
            2. 已有空 GPT 槽（可选）
          </h2>
          <p className='text-xs text-muted-foreground'>
            链接 10 分钟内有效，用到哪台再生成哪台。每台登录不同的 ChatGPT
            账号。
          </p>
          {existingVms.length ? (
            <ul className='max-h-[24rem] divide-y overflow-y-auto rounded-lg border'>
              {existingVms.map((vm) => (
                <ExistingSlotRow
                  key={vm.id}
                  vm={vm}
                  row={existingRows[vm.id] ?? {}}
                  disabled={submitting}
                  onGenerate={() =>
                    void generateForExistingSlot(
                      qc,
                      vm.id,
                      agentName,
                      vm.proxy_id || vm.proxy?.id
                    )
                  }
                />
              ))}
            </ul>
          ) : (
            <p className='rounded-lg border border-dashed px-4 py-5 text-center text-sm text-muted-foreground'>
              {dash.isPending
                ? '正在读取槽位…'
                : dash.error
                  ? `读取槽位失败：${dash.error.message}`
                  : '当前没有已有空 GPT 槽，可直接在上方“从零新建槽”。'}
            </p>
          )}
        </section>

        <section
          aria-labelledby='siwc-batch-callbacks'
          className='space-y-2 rounded-lg border border-border/80 bg-card/50 p-3 sm:p-4'
        >
          <h2 id='siwc-batch-callbacks' className='text-sm font-semibold'>
            3. 粘贴回调地址
          </h2>
          <Label
            htmlFor='siwc-batch-text'
            className='text-xs font-normal text-muted-foreground'
          >
            授权后浏览器会打不开页面，把地址栏里的完整地址粘贴到这里。每行一个，顺序不限。
          </Label>
          <Textarea
            id='siwc-batch-text'
            rows={5}
            value={text}
            disabled={submitting}
            className='font-mono text-xs'
            onChange={(event) => setText(event.target.value)}
            placeholder='http://127.0.0.1:1455/auth/callback?code=...&state=...&client_id=...'
          />
          {lines.length ? (
            <ul className='space-y-0.5 text-xs' aria-live='polite'>
              {ready.length ? (
                <li>
                  已对应：{ready.map((line) => line.link.vmId).join('、')}
                </li>
              ) : null}
              {issues.map((line, index) => (
                <li key={index} className='text-[color:var(--status-bad)]'>
                  第 {lines.indexOf(line) + 1} 个：{line.issue}
                </li>
              ))}
            </ul>
          ) : null}
          <Button
            size='sm'
            disabled={!ready.length || submitting}
            loading={submitting}
            onClick={() => void submit()}
          >
            {ready.length ? `完成 ${ready.length} 台授权` : '完成授权'}
          </Button>
        </section>

        <ConfirmDialog
          open={confirming}
          onOpenChange={setConfirming}
          destructive
          title={`删除 ${leftovers} 个空槽`}
          desc='只删本批新建、尚未完成 SIWC 上号的槽；未完成的授权链接会失效。'
          confirmText='删除'
          isLoading={cleanup.isPending}
          handleConfirm={() => cleanup.mutate()}
        />
      </div>
    </SiwcTermsGate>
  )
}

export function NewSlotRow({
  row,
  proxyState,
  disabled,
  onRetry,
}: {
  row: SiwcNewSlotRow
  proxyState: BatchProxyOptionsState
  disabled: boolean
  onRetry: () => void
}) {
  return (
    <li className='space-y-2 px-3 py-2.5'>
      <div className='flex flex-wrap items-center gap-2'>
        <span className='text-sm font-medium'>
          {row.vmId ? `${row.label} (${row.vmId})` : row.label}
        </span>
        <StatusMark tone={NEW_ROW_TONE[row.status]} />
        <span className='text-xs text-muted-foreground'>
          代理：{currentBatchProxy(row, proxyState.pool) || '—'}
          {row.proxyId && row.proxySource === 'random' ? ' · 随机' : ''}
        </span>
        <div className='ms-auto flex flex-wrap items-center gap-1'>
          {row.status === 'done' ? (
            <span className='inline-flex items-center gap-1 text-xs text-[color:var(--status-ok)]'>
              <Check className='size-3.5' aria-hidden='true' />
              已上号{row.email ? ` · ${row.email}` : ''}
            </span>
          ) : row.status === 'waiting' || row.status === 'failed' ? (
            <Button
              type='button'
              size='sm'
              variant={row.link ? 'ghost' : 'outline'}
              disabled={disabled}
              onClick={onRetry}
            >
              {row.vmId ? '重新生成' : '重试'}
            </Button>
          ) : null}
        </div>
      </div>

      {row.status === 'failed' && !row.vmId ? (
        <div className='flex flex-col gap-1 sm:flex-row sm:items-center sm:gap-2'>
          <BatchProxySelect
            value={
              row.proxyChanged
                ? row.proxyChoice
                : (row.proxyId ?? row.proxyChoice)
            }
            onChange={(next) => setSiwcRowProxyChoice(row.key, next)}
            state={proxyState}
            disabled={disabled}
            ariaLabel={`更改 ${row.label} 的代理`}
            className='w-full min-w-0 sm:w-60'
          />
          {!row.proxyChanged && row.proxyId ? (
            <span className='text-[11px] text-muted-foreground'>
              未改选时重试沿用：{row.proxyLabel}
            </span>
          ) : null}
        </div>
      ) : row.status === 'failed' && row.vmId ? (
        <p className='text-[11px] text-amber-700 dark:text-amber-300'>
          如需换代理，请先清理空槽再重试
        </p>
      ) : null}

      {row.link?.authUrl ? <SiwcLinkActions link={row.link} /> : null}
      {row.message && row.status !== 'done' ? (
        <p
          className={
            row.status === 'failed'
              ? 'text-xs break-words text-[color:var(--status-bad)]'
              : 'text-xs text-muted-foreground'
          }
        >
          {row.message}
        </p>
      ) : null}
    </li>
  )
}

function ExistingSlotRow({
  vm,
  row,
  disabled,
  onGenerate,
}: {
  vm: Vm
  row: SiwcRow
  disabled: boolean
  onGenerate: () => void
}) {
  const allowed = canSignIn(vm)
  const proxyHint = vm.proxy?.label
    ? `${vm.proxy.label} · ${vm.proxy.host}:${vm.proxy.port ?? ''}`
    : vm.proxy?.host
      ? `${vm.proxy.host}${vm.proxy.port ? `:${vm.proxy.port}` : ''}`
      : vm.proxy_id || null
  return (
    <li className='space-y-2 px-3 py-2.5'>
      <div className='flex flex-wrap items-center gap-2'>
        <span className='text-sm font-medium'>{vm.name || vm.id}</span>
        <NodeChip nodeId={vm.node_id} />
        {proxyHint ? (
          <span className='text-xs text-muted-foreground'>
            代理：{proxyHint}
          </span>
        ) : null}
        <div className='ms-auto'>
          {row.done ? (
            <span className='inline-flex items-center gap-1 text-xs text-[color:var(--status-ok)]'>
              <Check className='size-3.5' aria-hidden='true' />
              已上号{vm.siwc?.email ? ` · ${vm.siwc.email}` : ''}
            </span>
          ) : allowed ? (
            <Button
              size='sm'
              variant={row.link ? 'ghost' : 'outline'}
              disabled={disabled || row.busy}
              loading={row.busy}
              onClick={onGenerate}
            >
              {row.link || row.error ? '重新生成' : '生成链接'}
            </Button>
          ) : (
            <span className='text-xs text-muted-foreground'>未绑出口</span>
          )}
        </div>
      </div>
      {row.link?.authUrl ? (
        <SiwcLinkActions link={row.link} />
      ) : row.link ? (
        '可直接粘贴回调'
      ) : null}
      {row.error ? (
        <p className='text-xs break-words text-[color:var(--status-bad)]'>
          {row.error}
        </p>
      ) : null}
    </li>
  )
}
