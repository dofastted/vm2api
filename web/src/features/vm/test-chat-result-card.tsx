import { useRef, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { EmptyState } from '@/components/empty-state'
import { StatusMark } from '@/components/status-mark'
import { useVmDiagnosis } from '@/features/vm/use-vm-recovery'
import {
  type TestChatLogLine,
  type TestChatResult,
  groupTestChatStages,
  lineElapsedMs,
} from './test-chat-types'
import type { TestResultBindings } from './vm-test-dialog'

const LEVEL_CLS: Record<string, string> = {
  error: 'text-[color:var(--status-bad)]',
  ok: 'text-[color:var(--status-ok)]',
  info: 'text-muted-foreground',
  content: 'text-foreground',
}

function fmtNum(n: unknown): string {
  if (n == null || n === '') return '未提供'
  const v = Number(n)
  return Number.isFinite(v) ? v.toLocaleString() : '—'
}

/**
 * 测试对话的结果面板：状态头 → 回复正文 → usage → 错误 → 阶段化执行日志。
 * 镜像 index.html `renderVmTestPanel()` 的结果区（3880-3891）。
 *
 * 端点不是流式的，拿到的是一次性的完整结果，所以这里展示的是「回放」而非实时进度。
 */
export function TestChatResultCard({
  bindings: { LifeBuoy, VmRecoveryDialog, firstFailingCheck },
  result,
  running,
  vm,
}: {
  bindings: TestResultBindings
  result: TestChatResult | null
  running: boolean
  vm?: Vm
}) {
  const [recoveryOpen, setRecoveryOpen] = useState(false)
  const recoveryTrigger = useRef<HTMLButtonElement>(null)
  const status = result?.status
  // 仅上游 5xx 才自动诊断；缺 status 的网络错不请求，避免误报槽位故障。
  const shouldDiagnose =
    !!vm &&
    !running &&
    !!result &&
    !result.ok &&
    typeof status === 'number' &&
    status >= 500
  const { diagnosis, checking, checkedAt, error } = useVmDiagnosis(
    vm?.id ?? '',
    shouldDiagnose
  )

  if (running) {
    return (
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>结果</CardTitle>
        </CardHeader>
        <CardContent className='pt-0'>
          <p className='text-sm text-muted-foreground'>
            测试中… 正在发送一条真实对话，耗时取决于上游响应。
          </p>
        </CardContent>
      </Card>
    )
  }

  if (!result) {
    return (
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>结果</CardTitle>
        </CardHeader>
        <CardContent className='pt-0'>
          <EmptyState reason='尚未运行。选好模型后点「开始测试」。' />
        </CardContent>
      </Card>
    )
  }

  const stages = groupTestChatStages(result.log || [])
  // level: 'content' 是模型回复正文而非日志。优先用顶层 text（完整 4000 字符），
  // 回落到 log 里那行（截断到 2000 字符）。
  const contentLine = (result.log || []).find((l) => l.level === 'content')
  const answer = result.text || contentLine?.message || ''
  const usage = result.usage
  const httpStatus =
    typeof result.status === 'number' && result.status > 0
      ? result.status
      : typeof result.error?.status === 'number' && result.error.status > 0
        ? result.error.status
        : undefined
  const upstream =
    typeof result.error?.upstream_message === 'string'
      ? result.error.upstream_message
      : ''
  const fail = diagnosis ? firstFailingCheck(diagnosis) : null

  return (
    <Card>
      <CardHeader className='pb-2'>
        <CardTitle className='flex flex-wrap items-center gap-2 text-sm'>
          结果
          <StatusMark
            tone={{
              key: result.ok ? 'ok' : 'bad',
              text: result.ok ? '成功' : '失败',
              cls: result.ok ? 'ok' : 'bad',
            }}
          />
          <span className='font-normal text-muted-foreground'>
            {result.duration_ms == null
              ? '耗时未提供'
              : `${result.duration_ms}ms`}
            {result.model ? ` · ${result.model}` : ''}
            {result.status ? ` · HTTP ${result.status}` : ''}
            {result.stop_reason ? ` · ${result.stop_reason}` : ''}
          </span>
        </CardTitle>
      </CardHeader>
      <CardContent className='space-y-3 pt-0'>
        {answer ? (
          <div className='rounded-md border border-border/60 bg-muted/30 p-3 text-sm whitespace-pre-wrap'>
            {answer}
          </div>
        ) : null}

        {usage ? (
          <div className='flex flex-wrap gap-3 text-xs text-muted-foreground'>
            <span>
              入 <b className='text-foreground'>{fmtNum(usage.input_tokens)}</b>
            </span>
            <span>
              出{' '}
              <b className='text-foreground'>{fmtNum(usage.output_tokens)}</b>
            </span>
            {usage.cache_read_input_tokens != null ? (
              <span>
                缓存读{' '}
                <b className='text-foreground'>
                  {fmtNum(usage.cache_read_input_tokens)}
                </b>
              </span>
            ) : null}
            {usage.cache_creation_input_tokens != null ? (
              <span>
                缓存写{' '}
                <b className='text-foreground'>
                  {fmtNum(usage.cache_creation_input_tokens)}
                </b>
              </span>
            ) : null}
          </div>
        ) : null}

        {!result.ok ? (
          <div className='space-y-2 rounded-md border border-[color:var(--status-bad)]/40 bg-destructive/10 p-3'>
            <div className='flex flex-wrap items-center gap-2'>
              {result.error?.code ? (
                <Badge variant='destructive' className='font-mono'>
                  {result.error.code}
                </Badge>
              ) : null}
              {httpStatus ? (
                <Badge variant='outline' className='font-mono'>
                  HTTP {httpStatus}
                </Badge>
              ) : null}
              <p className='text-sm text-[color:var(--status-bad)]'>
                {result.error?.message || '测试失败，未提供错误详情。'}
              </p>
            </div>
            <p className='flex flex-wrap gap-2 text-xs text-muted-foreground'>
              {result.error?.request_id ? (
                <span className='font-mono'>
                  request_id {result.error.request_id}
                </span>
              ) : null}
              {result.error?.retry_after != null ? (
                <span>{result.error.retry_after}s 后可重试</span>
              ) : null}
              {upstream ? <span className='break-all'>{upstream}</span> : null}
            </p>
            {checking && (
              <p role='status' className='text-xs'>
                正在检查槽位服务…
              </p>
            )}
            {error && (
              <p role='alert' className='text-xs text-destructive'>
                槽位服务检查失败：{error.message}
              </p>
            )}
            {diagnosis && (
              <p className='text-xs text-muted-foreground'>
                最近检查 · {checkedAt} ·{' '}
                {diagnosis.ok
                  ? '正常'
                  : fail
                    ? `可能原因：${fail.label} — ${fail.message}${fail.code ? ` (${fail.code})` : ''}`
                    : '异常'}
              </p>
            )}
            {vm ? (
              <Button
                ref={recoveryTrigger}
                size='sm'
                variant='outline'
                onClick={() => setRecoveryOpen(true)}
              >
                <LifeBuoy />
                恢复服务
              </Button>
            ) : null}
          </div>
        ) : null}

        <div className='space-y-2'>
          <p className='text-xs font-medium text-muted-foreground'>执行日志</p>
          {stages.length ? (
            <div className='space-y-2'>
              {stages.map((stage) => (
                <div key={stage.key} className='space-y-0.5'>
                  <div className='flex items-center gap-1.5'>
                    <Badge
                      variant={stage.failed ? 'destructive' : 'secondary'}
                      className='px-1.5 py-0 text-[10px]'
                    >
                      {stage.label}
                    </Badge>
                  </div>
                  {stage.lines.map((line, i) => (
                    <LogRow
                      key={`${stage.key}-${i}`}
                      line={line}
                      elapsed={lineElapsedMs(
                        result.log || [],
                        (result.log || []).indexOf(line)
                      )}
                    />
                  ))}
                </div>
              ))}
            </div>
          ) : (
            <p className='text-xs text-muted-foreground'>
              没有日志（请求在进入测试流程前就被拒了）。
            </p>
          )}
        </div>
      </CardContent>
      {vm ? (
        <VmRecoveryDialog
          returnFocusRef={recoveryTrigger}
          vm={vm}
          open={recoveryOpen}
          onOpenChange={setRecoveryOpen}
        />
      ) : null}
    </Card>
  )
}

function LogRow({
  line,
  elapsed,
}: {
  line: TestChatLogLine
  elapsed: number | null
}) {
  return (
    <div className='flex gap-2 pl-1 font-mono text-xs break-all'>
      <span className='shrink-0 text-muted-foreground/60'>[{line.level}]</span>
      <span className={cn('whitespace-pre-wrap', LEVEL_CLS[line.level])}>
        {line.message}
      </span>
      {/* 只有「发起 → 结果」那段是真耗时，其余全挤在同一毫秒，故差值为 0 时不显示 */}
      {elapsed ? (
        <span className='ms-auto shrink-0 text-muted-foreground/60'>
          +{elapsed}ms
        </span>
      ) : null}
    </div>
  )
}
