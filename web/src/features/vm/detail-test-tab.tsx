import { useId, useState } from 'react'
import type { Vm } from '@/types/panel-vm'
import { RefreshCw } from 'lucide-react'
import type { CredType } from '@/lib/cred-type'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { TabsContent } from '@/components/ui/tabs'
import { Textarea } from '@/components/ui/textarea'
import {
  kernelRouteHint,
  kernelRouteLabel,
} from '@/features/vm/dataplane-contract'
import { TestChatResultCard } from '@/features/vm/test-chat-result-card'
import type { TestChatResult } from '@/features/vm/test-chat-types'
import { VmDialogActions } from './vm-dialog-actions'
import type { TestResultBindings } from './vm-test-dialog'

type TestParameterProps = {
  advanced?: React.ReactNode
  disabled?: boolean
  models: { id: string; label?: string; display_name?: string }[]
  model: string
  prompt: string
  maxTokens: number
  reasoningEffort: string
  isCodex?: boolean
  onModelChange: (value: string) => void
  onPromptChange: (value: string) => void
  onMaxTokensChange: (value: number) => void
  onReasoningEffortChange: (value: string) => void
}

type VmTestTabProps = TestParameterProps & {
  vm: Vm
  resultBindings: TestResultBindings
  noticeIcon: React.ReactNode
  credentialLabel: string
  credType: CredType
  dataplane?: string | null
  cragKernelVersion?: 'legacy' | 'v2' | null
  result: TestChatResult | null
  running: boolean
  modelsRefreshing: boolean
  modelsError?: string
  onTest: () => void
  onRefreshModels: () => void
  canRefreshModels?: boolean
  schedule?: React.ReactNode
  schedulePending?: boolean
}

const CODEX_EFFORTS = [
  { id: 'none', label: 'none' },
  { id: 'low', label: 'low' },
  { id: 'medium', label: 'medium' },
  { id: 'high', label: 'high' },
  { id: 'xhigh', label: 'xhigh' },
  { id: 'max', label: 'max' },
  { id: 'ultra', label: 'ultra' },
] as const

export function VmTestParameters({
  advanced,
  disabled,
  models,
  model,
  prompt,
  maxTokens,
  reasoningEffort,
  isCodex,
  onModelChange,
  onPromptChange,
  onMaxTokensChange,
  onReasoningEffortChange,
}: TestParameterProps) {
  const id = useId()
  const [empty, setEmpty] = useState(false)
  const missingModel = model && !models.some((item) => item.id === model)
  const thinking = (
    <div className='space-y-1.5'>
      <Label htmlFor={`${id}-thinking`}>
        {isCodex ? '思考档位' : '思考预算'}
      </Label>
      {isCodex ? (
        <Select
          disabled={disabled}
          value={reasoningEffort}
          onValueChange={onReasoningEffortChange}
        >
          <SelectTrigger id={`${id}-thinking`} className='w-40'>
            <SelectValue placeholder='medium' />
          </SelectTrigger>
          <SelectContent>
            {CODEX_EFFORTS.map((item) => (
              <SelectItem key={item.id} value={item.id}>
                {item.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      ) : (
        <Input
          disabled={disabled}
          id={`${id}-thinking`}
          type='number'
          min={1}
          max={128000}
          className='w-32'
          value={empty ? '' : maxTokens}
          onBlur={() => setEmpty(false)}
          onChange={(event) => {
            setEmpty(!event.target.value)
            if (!event.target.value) return
            const value = Number(event.target.value)
            onMaxTokensChange(
              !Number.isFinite(value) || value <= 0
                ? 8192
                : Math.min(128000, Math.max(1, Math.floor(value)))
            )
          }}
        />
      )}
    </div>
  )
  return (
    <>
      <div className='space-y-1.5'>
        <Label htmlFor={`${id}-model`}>模型</Label>
        <Select
          disabled={disabled}
          value={model || models[0]?.id || ''}
          onValueChange={onModelChange}
        >
          <SelectTrigger id={`${id}-model`} className='w-full min-w-0'>
            <SelectValue placeholder='选择模型' />
          </SelectTrigger>
          <SelectContent>
            {missingModel ? (
              <SelectItem value={model}>{model}</SelectItem>
            ) : null}
            {models.map((m) => (
              <SelectItem key={m.id} value={m.id}>
                {m.label || m.display_name || m.id}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        {missingModel && advanced && (
          <p role='status' className='text-xs text-[color:var(--status-warn)]'>
            当前模型 {model}{' '}
            已不在模型列表中。发送前请核对，或改选列表中的模型。
          </p>
        )}
      </div>
      <div className='space-y-1.5'>
        <Label htmlFor={`${id}-prompt`}>测试提示词</Label>
        <Textarea
          id={`${id}-prompt`}
          disabled={disabled}
          value={prompt}
          onChange={(event) => onPromptChange(event.target.value)}
        />
      </div>
      {advanced ? (
        <details className='space-y-3 rounded-md border p-3'>
          <summary className='cursor-pointer font-medium'>调整测试参数</summary>
          {thinking}
          {advanced}
        </details>
      ) : (
        thinking
      )}
    </>
  )
}

export function VmTestTab(props: VmTestTabProps) {
  return (
    <TabsContent value='test' className='space-y-3 pt-4'>
      <VmTestPanel {...props} className='max-w-lg' />
    </TabsContent>
  )
}

/** 不依赖 Tabs 上下文的测试面板，详情页 Tab 与弹窗共用。 */
export function VmTestPanel(props: VmTestTabProps & { className?: string }) {
  const {
    vm,
    credType,
    isCodex = false,
    dataplane,
    cragKernelVersion,
    result,
    running,
    modelsRefreshing,
    onTest,
    onRefreshModels,
    canRefreshModels = true,
    schedule,
  } = props

  return (
    <>
      <div className={props.className}>
        <div className='space-y-3'>
          <p className='flex items-start gap-2'>
            {props.noticeIcon}
            发送一条真实测试对话，将消耗少量上游额度。确认提交后才会发出请求。
          </p>
          {props.modelsError && (
            <p role='alert' className='text-destructive'>
              {props.modelsError}
            </p>
          )}
          <VmTestParameters
            {...props}
            disabled={running}
            advanced={
              <>
                <div className='space-y-1'>
                  <Label>凭证</Label>
                  <p className='text-xs text-muted-foreground'>
                    {isCodex
                      ? 'GPT OAuth · Codex kernel / OpenAI Responses'
                      : credType === 'none'
                        ? '无凭证 · 测试会被拒绝，请先导入凭证'
                        : `${props.credentialLabel}${
                            credType === 'setup-token' || credType === 'apikey'
                              ? ' · 按通用兼容接口测试，不要求官方 Claude Code 客户端特征'
                              : ' · 按官方 Claude Code 请求形态测试'
                          }`}
                  </p>
                </div>
                {isCodex ? null : (
                  <div className='space-y-1'>
                    <Label>内核</Label>
                    <p className='text-xs text-muted-foreground'>
                      {kernelRouteLabel(dataplane, cragKernelVersion)}。
                      {kernelRouteHint(dataplane, cragKernelVersion)}
                    </p>
                  </div>
                )}
                {canRefreshModels && (
                  <Button
                    variant='outline'
                    disabled={running}
                    onClick={onRefreshModels}
                    loading={modelsRefreshing}
                  >
                    <RefreshCw />
                    刷新模型
                  </Button>
                )}
              </>
            }
          />
          <VmDialogActions pending={running || props.schedulePending}>
            <Button
              onClick={onTest}
              disabled={
                running || props.schedulePending || !props.prompt.trim()
              }
              loading={running}
            >
              发送测试
            </Button>
          </VmDialogActions>
          {(running || result) && (
            <div role={result && !result.ok ? 'alert' : 'status'}>
              <TestChatResultCard
                bindings={props.resultBindings}
                result={result}
                running={running}
                vm={vm}
              />
            </div>
          )}
          <details className='space-y-3 rounded-md border p-3'>
            <summary className='cursor-pointer font-medium'>定时测试</summary>
            {schedule}
          </details>
        </div>
      </div>
    </>
  )
}
