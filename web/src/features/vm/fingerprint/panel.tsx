import { useEffect, useRef, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { Check, Copy, RotateCcw } from 'lucide-react'
import { api, isApiError } from '@/lib/api'
import { apiBase } from '@/lib/session'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Textarea } from '@/components/ui/textarea'
import { generateChallenges } from '../../../../vendor/dubias/challenge-browser.js'
import manifest from '../../../../vendor/dubias/manifest.json'
import type { Challenge, Output } from '../../../../vendor/dubias/types'
import { Ranking } from './ranking'
import {
  acceptReply,
  maxChars,
  requestBody,
  sampleProblem,
  sampleStatus,
  type SampleContext,
  type FingerprintReply,
} from './samples'
import { useScorer } from './use-scorer'

type Props = {
  vm: Vm
  model: string
  effort: string
  busy: boolean
  allowed: boolean
}
type Entry = Challenge & Output

function signalText(vm: Vm) {
  const state = vm.openai_degradation
  if (state?.last_probe_detail) return state.last_probe_detail
  return ''
}

export default function FingerprintPanel(props: Props) {
  const [online, setOnline] = useState(false)
  const [epoch, setEpoch] = useState(0)
  if (!globalThis.isSecureContext || !globalThis.crypto?.randomUUID)
    return <p role='status'>请用 HTTPS 打开指纹检测。</p>
  return (
    <div className='space-y-3 text-xs leading-relaxed'>
      <div className='flex flex-wrap items-center gap-1'>
        <Button
          size='sm'
          type='button'
          variant={online ? 'ghost' : 'secondary'}
          aria-pressed={!online}
          onClick={() => setOnline(false)}
        >
          粘贴回答
        </Button>
        <Button
          size='sm'
          type='button'
          disabled={!props.allowed}
          variant={online ? 'secondary' : 'ghost'}
          aria-pressed={online}
          onClick={() => setOnline(true)}
        >
          从此槽采样
        </Button>
        <Button
          size='sm'
          variant='ghost'
          type='button'
          className='ml-auto'
          onClick={() => setEpoch((n) => n + 1)}
        >
          <RotateCcw className='size-3.5' />
          新一轮
        </Button>
      </div>
      <Round key={String(online) + '-' + epoch} online={online} {...props} />
      <div className='border-t pt-2 text-muted-foreground'>
        <p>
          Dubias · {manifest.models} 个候选 · {manifest.bank.slice(0, 10)} ·
          本地评分
        </p>
        <p>切换模式、账号或参数会清空样本。检测不改变账号限制。</p>
      </div>
    </div>
  )
}

function Round({
  vm,
  model,
  effort,
  busy,
  allowed,
  online,
}: Props & { online: boolean }) {
  const [entries, setEntries] = useState<Entry[]>(() =>
    generateChallenges().map((c) => ({ ...c, text: '' }))
  )
  const [originals] = useState(() => entries.map((e) => e.expected_count))
  const [ctx, setCtx] = useState<SampleContext>(() => ({
    slot: vm.id,
    model,
    effort,
    round: crypto.randomUUID(),
  }))
  const [copied, setCopied] = useState('')
  const [active, setActive] = useState('')
  const [error, setError] = useState('')
  const [manual, setManual] = useState('')
  const request = useRef<AbortController | null>(null)
  const { score, reset, result, scoring, failure } = useScorer()
  useEffect(
    () => () => {
      request.current?.abort()
      request.current = null
    },
    []
  )
  const problem = sampleProblem(entries)
  const used = entries.filter((e) => sampleStatus(e).accepted).length
  const blocked =
    busy || !allowed || !model.startsWith('gpt-') || !!active || scoring
  function edit(id: string, change: Partial<Output>) {
    reset()
    setError('')
    setEntries((items) =>
      items.map((x) => (x.id === id ? { ...x, ...change } : x))
    )
  }
  function stop() {
    request.current?.abort()
    request.current = null
    setActive('')
    setError('已停止等待。本次若已发出，仍可能消耗额度。')
  }
  async function copy(entry: Entry) {
    setCopied('')
    setManual('')
    try {
      await navigator.clipboard.writeText(entry.prompt)
      setCopied(entry.id)
    } catch {
      setManual(entry.id)
    }
  }
  async function send(entry: Entry) {
    if (!online || blocked || request.current || sampleStatus(entry).accepted)
      return
    if (new URL(apiBase() || '/', location.href).origin !== location.origin) {
      setError('请直接在当前服务的面板采样。')
      return
    }
    const controller = new AbortController()
    request.current = controller
    setActive(entry.id)
    setError('')
    reset()
    const timer = window.setTimeout(() => controller.abort(), 370000)
    try {
      const reply = await api<FingerprintReply>(
        '/api/panel/vms/' + encodeURIComponent(vm.id) + '/test-chat',
        {
          method: 'POST',
          signal: controller.signal,
          cache: 'no-store',
          redirect: 'error',
          body: JSON.stringify(requestBody(ctx, entry)),
        }
      )
      if (controller !== request.current || controller.signal.aborted) return
      try {
        const { binding, reported, text } = acceptReply(ctx, reply)
        setCtx({ ...ctx, binding, reported })
        edit(entry.id, { text })
      } catch (err) {
        setError(err instanceof Error ? err.message : '未能读取返回的数字。')
      }
    } catch (err) {
      if (request.current === controller)
        setError(
          controller.signal.aborted
            ? '采样超时，未自动重试。'
            : isApiError(err) && err.status === 403
              ? '当前用户没有测试权限。'
              : '采样连接中断或被拒绝，未自动重试。'
        )
    } finally {
      window.clearTimeout(timer)
      if (request.current === controller) {
        request.current = null
        setActive('')
      }
    }
  }
  return (
    <>
      <p className='[overflow-wrap:anywhere]'>
        {online
          ? vm.id + ' · ' + (model || '请先选择模型') + ' · ' + effort
          : '每组使用一次独立回答，填入原题指定的个数。可复制下方随机题目。'}
      </p>
      {online ? (
        <p className='text-muted-foreground'>
          每次点击只发 1 条真实请求，生成约 300
          个数字，单独消耗账号额度。通过容器内官方 App Server
          采样，不会自动重试。
        </p>
      ) : (
        <p className='text-muted-foreground'>
          只在当前浏览器中比对，粘贴的内容不会上传。
        </p>
      )}
      {online && ctx.binding && (
        <p className='[overflow-wrap:anywhere]'>
          响应报告的模型 · {ctx.reported || '未提供'}
        </p>
      )}
      <div className='space-y-2'>
        {entries.map((entry, i) => {
          const stat = sampleStatus(entry)
          const name = '第 ' + (i + 1) + ' 组'
          const passed = stat.accepted
          return (
            <div key={entry.id} className='space-y-1.5 rounded-lg border p-2.5'>
              <div className='flex flex-wrap items-center gap-2'>
                <span className='font-medium'>{name}</span>
                {online ? (
                  <span className='text-muted-foreground'>
                    目标 {entry.expected_count} 个
                  </span>
                ) : (
                  <label className='flex items-center gap-1 text-muted-foreground'>
                    原题个数
                    <Input
                      className='h-7 w-[5rem] px-1.5 text-xs'
                      type='number'
                      min={80}
                      max={1000}
                      inputMode='numeric'
                      aria-label={name + '原题个数'}
                      value={entry.expected_count || ''}
                      onChange={(e) =>
                        edit(entry.id, {
                          expected_count: Number(e.target.value),
                        })
                      }
                    />
                  </label>
                )}
                {online ? (
                  passed ? (
                    <span className='ml-auto flex items-center gap-1 text-emerald-700 dark:text-emerald-400'>
                      <Check className='size-3.5' />
                      已采样
                    </span>
                  ) : (
                    <Button
                      size='sm'
                      type='button'
                      className='ml-auto'
                      variant='outline'
                      loading={active === entry.id}
                      disabled={blocked}
                      onClick={() => void send(entry)}
                    >
                      采样 1 次
                    </Button>
                  )
                ) : (
                  <Button
                    size='sm'
                    variant='ghost'
                    className='ml-auto h-7 px-1.5 text-xs'
                    type='button'
                    onClick={() => {
                      edit(entry.id, { expected_count: originals[i] })
                      void copy(entry)
                    }}
                  >
                    {copied === entry.id ? <Check /> : <Copy />}
                    {copied === entry.id ? '已复制' : '复制题目'}
                  </Button>
                )}
              </div>
              {manual === entry.id && (
                <p className='rounded-md bg-muted p-2 break-words select-text'>
                  {entry.prompt}
                </p>
              )}
              {!online && (
                <Textarea
                  className='field-sizing-fixed h-16 min-h-14 resize-y overflow-y-auto font-mono text-xs'
                  rows={2}
                  aria-label={name + '数字回答'}
                  value={entry.text}
                  autoComplete='off'
                  spellCheck={false}
                  placeholder='粘贴模型输出的数字'
                  onChange={(e) => edit(entry.id, { text: e.target.value })}
                />
              )}
              <div
                className={
                  passed
                    ? 'text-emerald-700 dark:text-emerald-400'
                    : 'text-muted-foreground'
                }
              >
                {!stat.valid
                  ? '原题个数应为 80 至 1000'
                  : entry.text.length > maxChars
                    ? '单条回答过长'
                    : (entry.text ? '识别 ' + stat.count + ' 个 · ' : '') +
                      (passed
                        ? '有效' +
                          (stat.count > entry.expected_count
                            ? '，取前 ' + entry.expected_count + ' 个'
                            : '')
                        : '至少 ' + stat.minimum + ' 个')}
              </div>
            </div>
          )
        })}
      </div>
      {active && (
        <Button type='button' size='sm' variant='outline' onClick={stop}>
          停止等待
        </Button>
      )}
      {(error || failure || (problem && used > 0)) && (
        <p role='alert' className='text-destructive'>
          {error || failure || problem}
        </p>
      )}
      <div className='flex flex-wrap items-center gap-2'>
        <Button
          type='button'
          size='sm'
          disabled={!!problem || !!active}
          loading={scoring}
          onClick={() =>
            score(
              entries
                .filter((e) => sampleStatus(e).accepted)
                .map(({ text, expected_count }) => ({ text, expected_count }))
            )
          }
        >
          本地评分 · {used}/3
        </Button>
        <span className='text-muted-foreground'>
          {scoring
            ? '正在读取指纹库并评分…'
            : used === 3
              ? '可计算置信度'
              : '1–2 组显示排名，3 组显示置信度'}
        </span>
      </div>
      {result && <Ranking result={result} model={model} online={online} />}
      <div className='space-y-0.5 [overflow-wrap:anywhere] text-muted-foreground'>
        <p className='font-medium text-foreground'>槽位最近复核 · {vm.id}</p>
        <p>{signalText(vm)}</p>
        {vm.openai_degradation?.manual_hold && <p>当前为人工限制</p>}
      </div>
    </>
  )
}
