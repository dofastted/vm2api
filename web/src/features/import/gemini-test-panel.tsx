import { useId, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { ExternalLink } from 'lucide-react'
import { api } from '@/lib/api'
import {
  DEFAULT_GEMINI_TEST_PROMPT,
  type GeminiGroupedModel,
  defaultGeminiTestModel,
  geminiEligibilityNotice,
  geminiInferenceErrorAction,
  groupGeminiModels,
  isGoogleGeminiBase,
  safeGoogleAppealUrl,
  safeGoogleValidationUrl,
  sortGeminiEfforts,
} from '@/lib/gemini-account-status'
import { isGeminiHostIssue } from '@/lib/gemini-recovery'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectLabel,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Textarea } from '@/components/ui/textarea'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import type { GeminiEnvironment } from './gemini-environments'
import {
  GEMINI_INVENTORY_KEY,
  type GeminiError,
  geminiError,
  geminiResource,
  syncGeminiEnvironment,
  useGeminiBusy,
  useGeminiMutation,
  useGeminiWrite,
} from './gemini-operations'
import { useGeminiTestChat } from './use-gemini-test-chat'

const MAX_PROMPT_BYTES = 4096
const promptEncoder = new TextEncoder()
const NON_THINKING_GEMINI_RE =
  /(?:^|-)(?:image|imagen|tts|embedding|banana)(?:-|$)/i

const GEMINI_EFFORT_LABELS: Readonly<Record<string, string>> = {
  minimal: 'minimal（极低）',
  low: 'low（低）',
  medium: 'medium（中）',
  high: 'high（高）',
  xhigh: 'xhigh（超高）',
}

function resolveModelEfforts(
  selected: string,
  selectedItem: GeminiGroupedModel | null,
  modelEfforts?: GeminiEnvironment['model_efforts']
): { supportedEfforts: string[]; defaultEffort: string } {
  if (!selected) return { supportedEfforts: [], defaultEffort: '' }
  const configured = modelEfforts?.[selected]
  if (configured) {
    const supported = sortGeminiEfforts(configured.supported_efforts ?? [])
    if (!supported.length) {
      return { supportedEfforts: [], defaultEffort: '' }
    }
    const configuredDefault = configured.default_effort?.trim().toLowerCase()
    const defaultEffort = supported.includes(configuredDefault)
      ? configuredDefault
      : supported.includes('low')
        ? 'low'
        : supported[0]
    return { supportedEfforts: supported, defaultEffort }
  }
  if (selectedItem?.efforts.length) {
    const supported = sortGeminiEfforts(selectedItem.efforts)
    const defaultEffort = supported.includes('low') ? 'low' : supported[0]
    return { supportedEfforts: supported, defaultEffort }
  }
  if (
    selectedItem?.provider === 'google' &&
    isGoogleGeminiBase(selected) &&
    !NON_THINKING_GEMINI_RE.test(selected)
  ) {
    return {
      supportedEfforts: ['low', 'medium', 'high'],
      defaultEffort: 'low',
    }
  }
  return { supportedEfforts: [], defaultEffort: '' }
}

const usageFields = [
  ['input_tokens', '输入'],
  ['output_tokens', '输出'],
  ['total_tokens', '总计'],
] as const

const resultLabels = {
  running: '正在发送测试…',
  cancelling: '正在取消…',
  cancelled: '测试已取消',
  completed: '连通性测试通过',
  failed: '连通性测试失败',
}

function ErrorMessage({ error }: { error: GeminiError }) {
  const action = geminiInferenceErrorAction(error.code, error.upstream_reason)
  const detail = error.detail?.trim() || null
  const validationUrl = safeGoogleValidationUrl(error.validation_url)
  const appealUrl = safeGoogleAppealUrl(
    error.appeal_url ?? error.validation_url
  )
  return (
    <div className='space-y-1.5'>
      <p role='alert' className='text-sm text-destructive'>
        {error.message}
        {error.code ? ` (${error.code})` : ''}
      </p>
      {detail ? (
        <p className='rounded-md border border-destructive/20 bg-destructive/5 px-2.5 py-1.5 font-mono text-xs [overflow-wrap:anywhere] text-foreground/90'>
          {error.upstream_reason ? `${error.upstream_reason}: ` : ''}
          {detail}
        </p>
      ) : null}
      {action ? (
        <p className='text-xs text-muted-foreground'>{action}</p>
      ) : null}
      {appealUrl ? (
        <a
          href={appealUrl}
          target='_blank'
          rel='noopener noreferrer'
          className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
        >
          打开 Google 申诉页
          <ExternalLink className='size-3' />
        </a>
      ) : validationUrl ? (
        <a
          href={validationUrl}
          target='_blank'
          rel='noopener noreferrer'
          className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
        >
          打开 Google 验证页
          <ExternalLink className='size-3' />
        </a>
      ) : null}
      {isGeminiHostIssue(error.code) ? <GeminiMaintenanceLink /> : null}
    </div>
  )
}

export function GeminiTestPanel({
  environment,
  blocked = false,
}: {
  environment: GeminiEnvironment
  blocked?: boolean
}) {
  const client = useQueryClient()
  const busy = useGeminiBusy()
  const modelId = useId()
  const effortId = useId()
  const promptId = useId()
  const [model, setModel] = useState('')
  const [effort, setEffort] = useState('')
  const [prompt, setPrompt] = useState(DEFAULT_GEMINI_TEST_PROMPT)
  const resource = geminiResource(environment.id)
  const begin = useGeminiWrite()
  const test = useGeminiTestChat(resource, begin)
  const isOAuth = environment.auth_method === 'oauth'
  const eligibilityNotice = geminiEligibilityNotice(
    environment.account,
    environment.last_inference
  )
  const authorizationHint = isOAuth
    ? '请在「账号」完成 Google 授权后再试。'
    : '此 API Key 未处于已授权状态。'
  const unavailable =
    environment.auth_state !== 'authorized'
      ? authorizationHint
      : isOAuth && environment.oauth_imported
        ? '已导入 OAuth 凭据，仍需在「账号」完成官方 Google 授权后再测试。'
        : !environment.proxy_id || environment.proxy_ready === false
          ? '请在「代理」绑定可用的 SOCKS5 / HTTP 代理。'
          : blocked
            ? '当前环境暂不可测试，请检查宿主与授权状态。'
            : null
  const licenseBlocked =
    !unavailable &&
    isOAuth &&
    environment.crag_license &&
    environment.crag_license.valid === false
      ? '请先在「账号」绑定 CRAGGemini 订阅授权名额，再发起 OAuth 测试对话。'
      : null
  const pull = useGeminiMutation({
    write: '拉取模型',
    mutationFn: () =>
      api<GeminiEnvironment>(`${resource}/models`, { method: 'POST' }),
    onSuccess: (updated) => syncGeminiEnvironment(client, updated),
    onError: () => client.invalidateQueries({ queryKey: GEMINI_INVENTORY_KEY }),
  })
  const modelError = pull.isError
    ? geminiError(pull.error, '拉取模型失败，请重试。')
    : null
  const models =
    environment.models_discovered === true &&
    modelError?.code !== 'gemini_models_empty'
      ? [...new Set(environment.models.filter(Boolean))]
      : []
  const modelGroups = groupGeminiModels(
    models,
    environment.account?.model_catalog
  )
  const selectableItems = modelGroups.flatMap((group) => group.models)
  const selectableIds = selectableItems.map((item) => item.rawId)
  const selected = selectableIds.includes(model)
    ? model
    : defaultGeminiTestModel(models)
  const selectedItem =
    selectableItems.find((item) => item.rawId === selected) ?? null
  const { supportedEfforts, defaultEffort } = resolveModelEfforts(
    selected,
    selectedItem,
    environment.model_efforts
  )
  const thinkingSupported = supportedEfforts.length > 0
  const selectedEffort = thinkingSupported
    ? supportedEfforts.includes(effort)
      ? effort
      : defaultEffort
    : ''
  const trimmedPrompt = prompt.trim()
  const promptBytes = promptEncoder.encode(trimmedPrompt).length
  const promptTooLong = promptBytes > MAX_PROMPT_BYTES
  const inputDisabled = busy || test.running || !!unavailable
  const startDisabled =
    inputDisabled ||
    Boolean(licenseBlocked) ||
    !selected ||
    !trimmedPrompt ||
    promptTooLong
  const result = test.result
  const usage = result?.usage

  return (
    <div className='min-w-0 space-y-3'>
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>Google / Gemini 连通性测试</CardTitle>
        </CardHeader>
        <CardContent className='pt-0'>
          <form
            autoComplete='off'
            className='space-y-3'
            onSubmit={(event) => {
              event.preventDefault()
              if (!startDisabled) {
                test.start({
                  model: selected,
                  prompt: trimmedPrompt,
                  ...(selectedEffort ? { effort: selectedEffort } : {}),
                })
              }
            }}
          >
            <p className='text-sm text-muted-foreground'>
              {isOAuth
                ? '使用当前环境的 Google OAuth 授权与绑定代理发起真实测试对话，验证凭证、代理出口与模型可用性（会消耗少量配额）。'
                : '使用当前环境的 Gemini API Key 与绑定代理发起真实测试对话，验证密钥权限、代理出口与模型可用性（会消耗少量配额）。'}
            </p>
            {unavailable || licenseBlocked ? (
              <p role='status' className='text-sm text-muted-foreground'>
                {unavailable || licenseBlocked}
              </p>
            ) : null}
            {eligibilityNotice ? (
              <div
                role='status'
                className={
                  eligibilityNotice.advisory
                    ? 'space-y-1.5 rounded-md border border-border bg-muted/40 p-3 text-sm'
                    : 'space-y-1.5 rounded-md border border-amber-500/40 bg-amber-500/10 p-3 text-sm'
                }
              >
                <p
                  className={
                    eligibilityNotice.advisory
                      ? 'font-medium text-foreground'
                      : 'font-medium text-amber-700 dark:text-amber-300'
                  }
                >
                  {eligibilityNotice.label}
                </p>
                <p className='text-xs text-muted-foreground'>
                  {eligibilityNotice.action}
                </p>
                {eligibilityNotice.detail ? (
                  <p className='rounded border border-border/60 bg-background/60 px-2 py-1 font-mono text-xs [overflow-wrap:anywhere] text-foreground/90'>
                    {eligibilityNotice.detail}
                  </p>
                ) : null}
                {eligibilityNotice.appealUrl ? (
                  <a
                    href={eligibilityNotice.appealUrl}
                    target='_blank'
                    rel='noopener noreferrer'
                    className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                  >
                    打开 Google 申诉页
                    <ExternalLink className='size-3' />
                  </a>
                ) : eligibilityNotice.validationUrl ? (
                  <a
                    href={eligibilityNotice.validationUrl}
                    target='_blank'
                    rel='noopener noreferrer'
                    className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                  >
                    打开 Google 验证页
                    <ExternalLink className='size-3' />
                  </a>
                ) : null}
              </div>
            ) : null}
            <div className='grid gap-3 sm:grid-cols-[minmax(0,1fr)_13rem]'>
              <div className='space-y-1.5'>
                <Label htmlFor={modelId}>模型</Label>
                <Select
                  value={selected}
                  onValueChange={(next) => {
                    setModel(next)
                    setEffort('')
                  }}
                  disabled={inputDisabled || !models.length}
                >
                  <SelectTrigger id={modelId} className='w-full'>
                    <SelectValue
                      placeholder={
                        models.length ? '选择已发现的模型' : '请先拉取模型'
                      }
                    >
                      {selectedItem
                        ? selectedItem.provider === 'google'
                          ? selectedItem.rawId
                          : `${selectedItem.publicId} (${selectedItem.rawId})`
                        : undefined}
                    </SelectValue>
                  </SelectTrigger>
                  <SelectContent>
                    {modelGroups.map((group) => (
                      <SelectGroup key={group.provider}>
                        <SelectLabel>{group.label}</SelectLabel>
                        {group.models.map((item) => (
                          <SelectItem value={item.rawId} key={item.rawId}>
                            {item.provider === 'google'
                              ? item.rawId
                              : `${item.publicId} (${item.rawId})`}
                          </SelectItem>
                        ))}
                      </SelectGroup>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              <div className='space-y-1.5'>
                <Label htmlFor={effortId}>思考等级</Label>
                <Select
                  value={selectedEffort}
                  onValueChange={setEffort}
                  disabled={inputDisabled || !thinkingSupported}
                >
                  <SelectTrigger id={effortId} className='w-full'>
                    <SelectValue
                      placeholder={
                        thinkingSupported ? '选择思考等级' : '不支持思考'
                      }
                    >
                      {selectedEffort
                        ? (GEMINI_EFFORT_LABELS[selectedEffort] ??
                          selectedEffort)
                        : undefined}
                    </SelectValue>
                  </SelectTrigger>
                  <SelectContent>
                    {supportedEfforts.map((tier) => (
                      <SelectItem value={tier} key={tier}>
                        {GEMINI_EFFORT_LABELS[tier] ?? tier}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
            </div>
            <div className='flex flex-wrap items-center gap-2'>
              <Button
                type='button'
                variant='outline'
                size='sm'
                disabled={inputDisabled}
                loading={pull.isPending}
                onClick={() => pull.mutate(undefined)}
              >
                拉取模型
              </Button>
              {pull.isSuccess ? (
                <p role='status' className='text-sm text-muted-foreground'>
                  {models.length
                    ? `已拉取 ${models.length} 个模型。`
                    : '未发现可用模型。'}
                </p>
              ) : null}
            </div>
            {modelError ? <ErrorMessage error={modelError} /> : null}
            <div className='space-y-1.5'>
              <Label htmlFor={promptId}>提示词</Label>
              <Textarea
                id={promptId}
                rows={4}
                maxLength={MAX_PROMPT_BYTES}
                value={prompt}
                disabled={inputDisabled}
                aria-invalid={promptTooLong}
                aria-describedby={`${promptId}-limit`}
                onChange={(event) => setPrompt(event.target.value)}
              />
              <p
                id={`${promptId}-limit`}
                className={
                  promptTooLong
                    ? 'text-xs text-destructive'
                    : 'text-xs text-muted-foreground'
                }
              >
                {promptTooLong ? '提示词过长，' : ''}当前 {promptBytes} /{' '}
                {MAX_PROMPT_BYTES} UTF-8 字节（上限 {MAX_PROMPT_BYTES} 个 UTF-8
                字节）。
              </p>
            </div>
            <div className='flex flex-wrap gap-2'>
              <Button
                type='submit'
                disabled={startDisabled}
                loading={test.running}
              >
                开始测试
              </Button>
              {test.running ? (
                <Button
                  type='button'
                  variant='outline'
                  disabled={result?.state !== 'running'}
                  onClick={test.cancel}
                >
                  取消测试
                </Button>
              ) : null}
            </div>
          </form>
        </CardContent>
      </Card>
      <Card>
        <CardHeader className='pb-2'>
          <CardTitle className='text-sm'>测试结果</CardTitle>
        </CardHeader>
        <CardContent className='min-w-0 space-y-3 pt-0'>
          <p
            role='status'
            className='text-sm break-words text-muted-foreground'
          >
            {result
              ? `${resultLabels[result.state]} · ${result.model}`
              : '尚未执行连通性测试。选好模型后点击「开始测试」即可验证整条链路。'}
          </p>
          {result?.text ? (
            <div className='max-h-72 overflow-auto rounded-md border bg-muted/30 p-3 text-sm [overflow-wrap:anywhere] whitespace-pre-wrap'>
              {result.text}
            </div>
          ) : null}
          {usage ? (
            <dl className='flex flex-wrap gap-x-4 gap-y-1 text-xs tabular-nums'>
              {usageFields.map(([key, label]) => {
                const count = usage[key]
                return count == null ? null : (
                  <div key={key} className='flex gap-1'>
                    <dt className='text-muted-foreground'>{label}</dt>
                    <dd>{count.toLocaleString()} tokens</dd>
                  </div>
                )
              })}
            </dl>
          ) : null}
          {result?.state === 'failed' ? (
            <ErrorMessage
              error={result.error ?? { message: 'Gemini 测试未完成。' }}
            />
          ) : null}
          {test.cancelError && result?.state === 'running' ? (
            <ErrorMessage error={test.cancelError} />
          ) : null}
        </CardContent>
      </Card>
    </div>
  )
}
