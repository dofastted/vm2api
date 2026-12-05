import { useEffect, useState } from 'react'
import {
  Check,
  Copy,
  Download,
  FileJson,
  Layers,
  Plus,
  Replace,
  RotateCcw,
  ShieldCheck,
  Trash2,
} from 'lucide-react'
import { toast } from 'sonner'
import { PREVIEW_CALLER_SYSTEM, estimateTokens } from '@/lib/persona-template'
import { cn } from '@/lib/utils'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import {
  CRAGGEMINI_REPLACEMENT_RULES_MAX,
  CRAGGEMINI_SYSTEM_PROMPT_MAX,
  PREVIEW_SAMPLE_USER_MESSAGE,
  applyCragGeminiReplacementRulesPreview,
  buildGoogleRawJsonPayload,
  cragGeminiGlobalPromptFromCompat,
  cragGeminiInboundSystemPlacementFromCompat,
  cragGeminiPersonaFromCompat,
  cragGeminiReplacementRulesEnabledFromCompat,
  cragGeminiReplacementRulesFromCompat,
  createBlankCragGeminiReplacementRule,
  defaultCragGeminiReplacementFlags,
  mergeImportedReplacementRules,
  normalizeCragGeminiReplacementFlags,
  validateCragGeminiReplacementRule,
  type CragGeminiInboundSystemPlacement,
  type CragGeminiPersona,
  type CragGeminiReplacementMode,
  type CragGeminiReplacementRule,
  type CragGeminiReplacementScope,
} from './google-prompt'
import { RawJsonDisclosure } from './raw-json-panel'
import { SlidingTabs } from './sliding-tabs'

type Compat = Record<string, unknown>

const GOOGLE_MODE_OPTIONS: readonly {
  value: CragGeminiPersona
  label: string
  description: string
}[] = [
  {
    value: 'official_full',
    label: '官方提示词',
    description: '保留官方基础提示词，追加全局与调用方 system',
  },
  {
    value: 'zero',
    label: '0注入',
    description: '不注入官方提示词，仅发送全局或调用方 system',
  },
]

const GOOGLE_INBOUND_PLACEMENT_OPTIONS: readonly {
  value: CragGeminiInboundSystemPlacement
  label: string
  description: string
}[] = [
  {
    value: 'system',
    label: '保留在 system',
    description: '调用方入站 system 保留在 systemInstruction 中',
  },
  {
    value: 'user_attachment',
    label: '用户下方附件',
    description: '包裹为 <attached_system_prompt> 追加到首条用户消息下方',
  },
  {
    value: 'strip',
    label: '剥离第三方 system',
    description: '彻底移除调用方入站与历史 system，仅保留全局系统提示词',
  },
]

const FLAG_TOGGLES: readonly {
  flag: 'i' | 'm' | 's'
  label: string
  title: string
  modes: readonly CragGeminiReplacementMode[]
}[] = [
  {
    flag: 'i',
    label: 'i',
    title: '忽略大小写',
    modes: ['literal', 'wildcard', 'regex'],
  },
  {
    flag: 'm',
    label: 'm',
    title: '多行模式（^ / $ 匹配行首行尾）',
    modes: ['regex'],
  },
  {
    flag: 's',
    label: 's',
    title: '单行模式（. 匹配换行符）',
    modes: ['regex'],
  },
]

const IMPORT_PLACEHOLDER = `[
  { "scope": "提示词", "find": "旧文案", "replace": "新文案" },
  { "scope": "全部", "mode": "regex", "pattern": "(foo)\\\\s+bar", "flags": "gi", "replacement": "$1 baz" }
]`

type GoogleLayer = {
  id: string
  label: string
  placement: string
  tone: string
  text: string
  highlighted?: boolean
  testId?: string
}

function toggleRuleFlag(
  flags: string,
  flag: 'i' | 'm' | 's',
  mode: CragGeminiReplacementMode
): string {
  const normalized = normalizeCragGeminiReplacementFlags(flags, mode)
  const next = normalized.includes(flag)
    ? normalized.replace(flag, '')
    : `${normalized}${flag}`
  return normalizeCragGeminiReplacementFlags(next, mode)
}

function GooglePromptPreview({
  mode,
  globalPrompt,
  inboundSystemPlacement,
  replacementRulesEnabled,
  replacementRules,
}: {
  mode: CragGeminiPersona
  globalPrompt: string
  inboundSystemPlacement: CragGeminiInboundSystemPlacement
  replacementRulesEnabled: boolean
  replacementRules: readonly CragGeminiReplacementRule[]
}) {
  const [withCaller, setWithCaller] = useState(true)
  const [copied, setCopied] = useState(false)

  useEffect(() => {
    if (!copied) return
    const timer = window.setTimeout(() => setCopied(false), 1600)
    return () => window.clearTimeout(timer)
  }, [copied])

  const activeRules = replacementRulesEnabled
    ? replacementRules.filter(
        (rule) => rule.enabled && !validateCragGeminiReplacementRule(rule)
      )
    : []
  const hasAllScopeRules = activeRules.some((rule) => rule.scope === 'all')

  const effectiveGlobalPrompt = activeRules.length
    ? applyCragGeminiReplacementRulesPreview(
        globalPrompt,
        activeRules,
        'system'
      )
    : globalPrompt
  const effectiveCallerSystem = activeRules.length
    ? applyCragGeminiReplacementRulesPreview(
        PREVIEW_CALLER_SYSTEM,
        activeRules,
        'system'
      )
    : PREVIEW_CALLER_SYSTEM
  const effectiveSampleUser = hasAllScopeRules
    ? applyCragGeminiReplacementRulesPreview(
        PREVIEW_SAMPLE_USER_MESSAGE,
        activeRules,
        'all'
      )
    : PREVIEW_SAMPLE_USER_MESSAGE

  const trimmedGlobal = effectiveGlobalPrompt.trim()
  const attachToUser = inboundSystemPlacement === 'user_attachment'
  const stripCaller = inboundSystemPlacement === 'strip'
  const layers: GoogleLayer[] = []

  if (mode === 'official_full') {
    layers.push({
      id: 'google_official',
      label: '官方提示词',
      placement: 'system · 锁定原样',
      tone: 'bg-ok-1 text-ok-5 border-ok-2/60 dark:bg-ok-1/70',
      text: '保留 Google 官方系统提示词与工作区规则原样出站。',
    })
  }
  if (trimmedGlobal) {
    layers.push({
      id: 'google_global',
      label: '全局系统提示词',
      placement: mode === 'official_full' ? 'system · 追加' : 'system · 前置',
      tone: 'bg-select-surface text-select-fg border-select-border/40',
      text: effectiveGlobalPrompt,
    })
  }
  if (withCaller && !stripCaller) {
    layers.push({
      id: 'caller_system',
      label: '调用方提示词',
      placement: attachToUser
        ? 'user · 附件文本追加（用户消息下方）'
        : mode === 'official_full'
          ? 'system · 追加'
          : 'system · 直通',
      tone: 'bg-caution-1 text-caution-5 border-caution-2/60 dark:bg-caution-1/75',
      text: attachToUser
        ? `<attached_system_prompt>\n${effectiveCallerSystem}\n</attached_system_prompt>`
        : effectiveCallerSystem,
      highlighted: true,
    })
  }
  if (hasAllScopeRules) {
    layers.push({
      id: 'sample_user_message',
      label: '示例用户消息',
      placement: 'user · 全局替换预览',
      tone: 'bg-muted text-foreground border-border/70',
      text: effectiveSampleUser,
      testId: 'google-preview-sample-user',
    })
  }

  const plain = layers.map((layer) => layer.text).join('\n\n')
  const totalTokens = estimateTokens(plain)

  return (
    <div className='flex flex-col overflow-hidden rounded-2xl border border-border/75 bg-card'>
      <div className='space-y-3 border-b border-border/60 px-5 py-4'>
        <div className='flex flex-wrap items-center gap-2'>
          <Layers className='size-4 text-primary' aria-hidden />
          <h3 className='text-base font-semibold tracking-tight'>出站预览</h3>
          <Badge variant='secondary' className='font-normal'>
            {mode === 'zero' ? '0注入' : '官方提示词'}
          </Badge>
          {activeRules.length > 0 ? (
            <Badge
              variant='outline'
              className='font-normal text-primary'
              data-testid='google-preview-active-rules-badge'
            >
              替换规则 {activeRules.length} 条
            </Badge>
          ) : null}
          <span className='rounded-md bg-muted/70 px-2 py-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
            {layers.length} 层
          </span>
          <Button
            type='button'
            size='sm'
            variant='ghost'
            className='ml-auto h-7 gap-1 px-2 text-xs text-muted-foreground hover:text-foreground'
            aria-label='复制 Google 提示词预览'
            disabled={!plain}
            onClick={() => {
              void navigator.clipboard.writeText(plain)
              setCopied(true)
              toast.success('已复制')
            }}
          >
            {copied ? (
              <Check className='size-3.5 text-primary' aria-hidden />
            ) : (
              <Copy className='size-3.5' aria-hidden />
            )}
            {copied ? '已复制' : '复制预览'}
          </Button>
        </div>

        <div className='flex items-center justify-end'>
          <label className='flex cursor-pointer items-center gap-2 text-xs text-muted-foreground'>
            <Switch
              aria-label='显示调用方示例（仅预览）'
              checked={withCaller}
              onCheckedChange={setWithCaller}
            />
            <span>调用方示例</span>
          </label>
        </div>
      </div>

      <div className='min-h-60 flex-1 space-y-4 px-5 py-4'>
        {mode === 'zero' ? (
          <div
            data-testid='google-zero-callout'
            className='animate-prompt-pane-in rounded-xl border border-ok-2/70 bg-ok-1/45 px-4 py-3 dark:bg-ok-1/30'
          >
            <div className='flex items-center gap-2 text-sm font-medium text-ok-5'>
              <ShieldCheck className='size-4 shrink-0' aria-hidden />
              <span>0注入直通模式</span>
            </div>
            <div className='mt-2 grid gap-2 text-xs sm:grid-cols-3'>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  官方基座
                </span>
                <span className='font-medium text-foreground'>
                  0注入（已关闭）
                </span>
              </div>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  全局提示词
                </span>
                <span className='font-medium text-foreground'>
                  {trimmedGlobal ? '已配置前置段' : '未配置'}
                </span>
              </div>
              <div className='rounded-lg bg-card/80 px-2.5 py-2'>
                <span className='block text-[11px] text-muted-foreground'>
                  业务 system
                </span>
                <span className='font-medium text-foreground'>
                  {stripCaller
                    ? '已剥离（不发送）'
                    : attachToUser
                      ? '用户下方附件追加'
                      : '调用方原样直通'}
                </span>
              </div>
            </div>
          </div>
        ) : null}

        {layers.length ? (
          <ol key={mode} className='space-y-3'>
            {layers.map((layer, index) => (
              <li
                key={layer.id}
                data-testid={layer.testId}
                className='animate-prompt-layer-in relative flex gap-3'
                style={{ animationDelay: `${Math.min(index * 30, 120)}ms` }}
              >
                <div className='relative flex flex-col items-center pt-2.5'>
                  <span className='z-10 flex size-6 shrink-0 items-center justify-center rounded-full border border-border/80 bg-card font-mono text-[11px] font-medium text-muted-foreground tabular-nums'>
                    {index + 1}
                  </span>
                  {index < layers.length - 1 ? (
                    <span
                      aria-hidden
                      className='mt-1.5 w-px flex-1 bg-border/65'
                    />
                  ) : null}
                </div>
                <div className='min-w-0 flex-1 overflow-hidden rounded-xl border border-border/70 bg-card'>
                  <div className='flex flex-wrap items-center gap-2 border-b border-border/50 bg-muted/25 px-3.5 py-2'>
                    <span
                      className={cn(
                        'inline-flex items-center rounded-md border px-2 py-0.5 text-[11px] font-medium',
                        layer.tone
                      )}
                    >
                      {layer.label}
                    </span>
                    <span className='font-mono text-[11px] text-muted-foreground'>
                      {layer.placement}
                    </span>
                  </div>
                  <pre className='px-3.5 py-3 font-mono text-xs leading-6 break-words whitespace-pre-wrap text-foreground/90'>
                    {layer.highlighted ? (
                      <mark className='rounded-sm bg-primary/12 px-0.5 text-foreground ring-1 ring-primary/25'>
                        {layer.text}
                      </mark>
                    ) : (
                      layer.text
                    )}
                  </pre>
                </div>
              </li>
            ))}
          </ol>
        ) : (
          <div className='rounded-xl border border-dashed border-border/70 px-4 py-6 text-center text-xs text-muted-foreground'>
            {stripCaller && withCaller
              ? '已剥离调用方提示词且全局系统提示词为空，出站将不发送系统提示词。'
              : '全局与调用方提示词均为空，出站将发送空系统提示词。'}
          </div>
        )}

        {withCaller && stripCaller ? (
          <div
            data-testid='google-caller-stripped-notice'
            className='rounded-xl border border-dashed border-border/80 bg-muted/25 px-3.5 py-3'
          >
            <div className='flex flex-wrap items-center gap-2'>
              <span className='inline-flex items-center rounded-md border border-border/70 bg-muted px-2 py-0.5 text-[11px] font-medium text-muted-foreground line-through'>
                调用方提示词
              </span>
              <span className='font-mono text-[11px] text-muted-foreground'>
                已剥离（不发送）
              </span>
            </div>
            <p className='mt-1.5 text-xs leading-5 text-muted-foreground'>
              调用方传入的 system / instructions / systemInstruction 及历史
              system/developer 消息将被彻底移除，不会随请求出站。
            </p>
          </div>
        ) : null}
      </div>

      <div className='space-y-3 border-t border-border/60 bg-muted/20 px-5 py-3.5'>
        {mode !== 'zero' ? (
          <RawJsonDisclosure
            mode={mode}
            buildPayload={() =>
              buildGoogleRawJsonPayload(
                mode,
                globalPrompt,
                withCaller,
                inboundSystemPlacement,
                replacementRulesEnabled || replacementRules.length > 0
                  ? {
                      enabled: replacementRulesEnabled,
                      rules: replacementRules,
                    }
                  : undefined
              )
            }
          />
        ) : null}
        <div className='flex items-center justify-between font-mono text-[11px] text-muted-foreground tabular-nums'>
          <span>共 {layers.length} 层</span>
          <span>
            {plain.length} 字符 · ≈{totalTokens} tok
          </span>
        </div>
      </div>
    </div>
  )
}

export function GoogleReplacementRulesSection({
  enabled,
  rules,
  onToggleEnabled,
  onRulesChange,
}: {
  enabled: boolean
  rules: readonly CragGeminiReplacementRule[]
  onToggleEnabled: (nextEnabled: boolean) => void
  onRulesChange: (nextRules: CragGeminiReplacementRule[]) => void
}) {
  const [importOpen, setImportOpen] = useState(false)
  const [importText, setImportText] = useState('')
  const [importError, setImportError] = useState<string | null>(null)

  const atLimit = rules.length >= CRAGGEMINI_REPLACEMENT_RULES_MAX

  const handleAppendRule = () => {
    if (atLimit) return
    const nextRule = createBlankCragGeminiReplacementRule(
      rules.map((rule) => rule.id)
    )
    onRulesChange([...rules, nextRule])
  }

  const handleUpdateRule = (
    index: number,
    patch: Partial<CragGeminiReplacementRule>
  ) => {
    const next = rules.map((rule, idx) =>
      idx === index ? { ...rule, ...patch } : rule
    )
    onRulesChange(next)
  }

  const handleModeChange = (
    index: number,
    nextMode: CragGeminiReplacementMode
  ) => {
    const current = rules[index]
    if (!current) return
    const prevDefault = defaultCragGeminiReplacementFlags(current.mode)
    let nextFlags =
      current.flags === prevDefault
        ? defaultCragGeminiReplacementFlags(nextMode)
        : normalizeCragGeminiReplacementFlags(current.flags, nextMode)
    if (nextMode !== 'regex') {
      nextFlags = nextFlags.includes('i') ? 'gi' : 'g'
    }
    handleUpdateRule(index, { mode: nextMode, flags: nextFlags })
  }

  const handleDeleteRule = (index: number) => {
    onRulesChange(rules.filter((_, idx) => idx !== index))
  }

  const handleImport = (importMode: 'append' | 'overwrite') => {
    const result = mergeImportedReplacementRules(rules, importText, importMode)
    if (!result.ok) {
      setImportError(result.error)
      return
    }
    setImportError(null)
    setImportText('')
    setImportOpen(false)
    onRulesChange(result.rules)
    toast.success(
      importMode === 'append'
        ? `已追加导入 ${result.importedCount} 条替换规则`
        : `已覆盖导入 ${result.importedCount} 条替换规则`
    )
  }

  const handleExportJson = () => {
    const payload = JSON.stringify(rules, null, 2)
    if (typeof navigator !== 'undefined' && navigator.clipboard?.writeText) {
      void navigator.clipboard.writeText(payload)
      toast.success('已复制规则 JSON 到剪贴板')
    }
  }

  return (
    <section
      aria-label='提示词与内容替换规则（仅 Google 模型）'
      data-testid='google-replacement-rules-section'
      className='overflow-hidden rounded-2xl border border-border/75 bg-card'
    >
      <div className='flex flex-wrap items-center justify-between gap-3 border-b border-border/60 px-5 py-4'>
        <div className='space-y-1'>
          <div className='flex flex-wrap items-center gap-2'>
            <Replace className='size-4 text-primary' aria-hidden />
            <h3 className='text-base font-semibold tracking-tight'>
              提示词与内容替换规则（仅 Google 模型）
            </h3>
            <span className='rounded-md bg-muted/70 px-2 py-0.5 font-mono text-[11px] text-muted-foreground tabular-nums'>
              {rules.length} / {CRAGGEMINI_REPLACEMENT_RULES_MAX}
            </span>
          </div>
          <p className='text-xs leading-5 text-muted-foreground'>
            默认空白，仅在开启总开关后对 Google
            模型请求按顺序执行替换；支持字面量、通配符（
            <code className='font-mono text-[11px]'>*</code>
            ）与安全正则表达式。
          </p>
        </div>

        <label className='flex cursor-pointer items-center gap-2 text-xs font-medium'>
          <Switch
            aria-label='启用 Google 替换规则'
            checked={enabled}
            onCheckedChange={onToggleEnabled}
          />
          <span>{enabled ? '已启用' : '未启用'}</span>
        </label>
      </div>

      <div className='space-y-4 px-5 py-4'>
        <div className='flex flex-wrap items-center gap-2'>
          <Button
            type='button'
            size='sm'
            variant='outline'
            className='h-8 gap-1.5 text-xs'
            disabled={atLimit}
            data-testid='google-replacement-add-btn'
            onClick={handleAppendRule}
          >
            <Plus className='size-3.5' aria-hidden />+ 追加规则
          </Button>
          <Button
            type='button'
            size='sm'
            variant={importOpen ? 'secondary' : 'outline'}
            className='h-8 gap-1.5 text-xs'
            data-testid='google-replacement-import-toggle'
            onClick={() => {
              setImportOpen((open) => !open)
              setImportError(null)
            }}
          >
            <FileJson className='size-3.5' aria-hidden />
            JSON 导入
          </Button>
          {rules.length > 0 ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='h-8 gap-1.5 text-xs'
              data-testid='google-replacement-export-btn'
              onClick={handleExportJson}
            >
              <Download className='size-3.5' aria-hidden />
              导出 JSON
            </Button>
          ) : null}
        </div>

        {importOpen ? (
          <div
            data-testid='google-replacement-import-panel'
            className='space-y-3 rounded-xl border border-border/80 bg-muted/25 p-4'
          >
            <div className='space-y-1'>
              <Label
                htmlFor='google-replacement-import-json'
                className='text-xs font-medium'
              >
                粘贴规则 JSON（支持数组或{' '}
                <code className='font-mono text-[11px]'>
                  {'{ "rules": [...] }'}
                </code>
                ，兼容 <code className='font-mono text-[11px]'>find</code> /{' '}
                <code className='font-mono text-[11px]'>replace</code> 与{' '}
                <code className='font-mono text-[11px]'>提示词</code> /{' '}
                <code className='font-mono text-[11px]'>全部</code>）
              </Label>
              <Textarea
                id='google-replacement-import-json'
                rows={5}
                value={importText}
                placeholder={IMPORT_PLACEHOLDER}
                onChange={(e) => {
                  setImportText(e.target.value)
                  if (importError) setImportError(null)
                }}
                className='font-mono text-xs leading-5'
              />
            </div>
            {importError ? (
              <p
                data-testid='google-replacement-import-error'
                className='text-xs text-destructive'
              >
                {importError}
              </p>
            ) : null}
            <div className='flex flex-wrap items-center gap-2'>
              <Button
                type='button'
                size='sm'
                className='h-8 text-xs'
                data-testid='google-replacement-import-append'
                onClick={() => handleImport('append')}
              >
                追加导入
              </Button>
              <Button
                type='button'
                size='sm'
                variant='destructive'
                className='h-8 text-xs'
                data-testid='google-replacement-import-overwrite'
                onClick={() => handleImport('overwrite')}
              >
                覆盖导入
              </Button>
              <Button
                type='button'
                size='sm'
                variant='outline'
                className='ml-auto h-8 text-xs'
                onClick={() => {
                  setImportOpen(false)
                  setImportError(null)
                }}
              >
                取消
              </Button>
            </div>
          </div>
        ) : null}

        {rules.length === 0 ? (
          <div
            data-testid='google-replacement-rules-empty'
            className='rounded-xl border border-dashed border-border/75 bg-muted/15 px-4 py-8 text-center'
          >
            <p className='text-sm font-medium text-foreground'>
              当前没有替换规则
            </p>
            <p className='mt-1 text-xs leading-5 text-muted-foreground'>
              默认空白且不内置任何预设规则。点击上方「+
              追加规则」手动新增，或使用「JSON 导入」批量追加或覆盖导入。
            </p>
          </div>
        ) : (
          <div className='space-y-3'>
            {rules.map((rule, index) => {
              const error = validateCragGeminiReplacementRule(rule)
              const applicableFlags = FLAG_TOGGLES.filter((item) =>
                item.modes.includes(rule.mode)
              )
              return (
                <div
                  key={rule.id}
                  data-testid='google-replacement-rule-row'
                  className={cn(
                    'space-y-3 rounded-xl border p-3.5 transition-colors',
                    error
                      ? 'border-destructive/60 bg-destructive/5'
                      : 'border-border/70 bg-muted/15'
                  )}
                >
                  <div className='flex flex-wrap items-center gap-2.5'>
                    <span className='font-mono text-[11px] text-muted-foreground tabular-nums'>
                      #{index + 1}
                    </span>
                    <Switch
                      aria-label={`启用第 ${index + 1} 条规则`}
                      checked={rule.enabled}
                      onCheckedChange={(checked) =>
                        handleUpdateRule(index, { enabled: checked })
                      }
                    />
                    <select
                      aria-label={`第 ${index + 1} 条规则范围`}
                      value={rule.scope}
                      onChange={(e) =>
                        handleUpdateRule(index, {
                          scope: e.target.value as CragGeminiReplacementScope,
                        })
                      }
                      className='h-8 rounded-md border border-input bg-background px-2.5 text-xs outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50'
                    >
                      <option value='system'>仅 System（基础）</option>
                      <option value='all'>全局（请求全内容 · 可选）</option>
                    </select>
                    <select
                      aria-label={`第 ${index + 1} 条规则匹配模式`}
                      value={rule.mode}
                      onChange={(e) =>
                        handleModeChange(
                          index,
                          e.target.value as CragGeminiReplacementMode
                        )
                      }
                      className='h-8 rounded-md border border-input bg-background px-2.5 text-xs outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50'
                    >
                      <option value='literal'>字面量</option>
                      <option value='wildcard'>通配符</option>
                      <option value='regex'>正则</option>
                    </select>

                    <div
                      className='flex items-center gap-1'
                      aria-label={`第 ${index + 1} 条规则标志位`}
                    >
                      {applicableFlags.map((item) => {
                        const activeFlag = rule.flags.includes(item.flag)
                        return (
                          <button
                            key={item.flag}
                            type='button'
                            title={item.title}
                            aria-pressed={activeFlag}
                            aria-label={`第 ${index + 1} 条规则标志 ${item.label}`}
                            onClick={() =>
                              handleUpdateRule(index, {
                                flags: toggleRuleFlag(
                                  rule.flags,
                                  item.flag,
                                  rule.mode
                                ),
                              })
                            }
                            className={cn(
                              'inline-flex h-7 w-7 items-center justify-center rounded-md border font-mono text-xs transition-colors',
                              activeFlag
                                ? 'border-primary bg-primary/15 font-semibold text-primary'
                                : 'border-input bg-background text-muted-foreground hover:text-foreground'
                            )}
                          >
                            {item.label}
                          </button>
                        )
                      })}
                    </div>

                    <Input
                      value={rule.note ?? ''}
                      placeholder='备注（可选）'
                      aria-label={`第 ${index + 1} 条规则备注`}
                      onChange={(e) =>
                        handleUpdateRule(index, {
                          note: e.target.value || undefined,
                        })
                      }
                      className='h-8 min-w-36 flex-1 text-xs'
                    />

                    <Button
                      type='button'
                      size='icon'
                      variant='outline'
                      className='ml-auto size-8 text-muted-foreground hover:border-destructive/50 hover:text-destructive'
                      aria-label={`删除第 ${index + 1} 条规则`}
                      onClick={() => handleDeleteRule(index)}
                    >
                      <Trash2 className='size-3.5' aria-hidden />
                    </Button>
                  </div>

                  <div className='grid gap-2.5 md:grid-cols-2'>
                    <div className='space-y-1'>
                      <Label className='text-[11px] text-muted-foreground'>
                        匹配表达式
                      </Label>
                      <Input
                        value={rule.pattern}
                        aria-label={`第 ${index + 1} 条规则匹配表达式`}
                        aria-invalid={Boolean(error) || undefined}
                        placeholder={
                          rule.mode === 'regex'
                            ? '例如：(foo)\\s+bar'
                            : rule.mode === 'wildcard'
                              ? '例如：prefix*suffix（* 匹配单行任意文本）'
                              : '输入要精确匹配的文本'
                        }
                        onChange={(e) =>
                          handleUpdateRule(index, { pattern: e.target.value })
                        }
                        className='h-8 font-mono text-xs'
                      />
                    </div>
                    <div className='space-y-1'>
                      <Label className='text-[11px] text-muted-foreground'>
                        替换为
                        {rule.mode === 'regex'
                          ? '（支持 $1、$&、$$ 引用捕获组与原匹配）'
                          : '（留空表示删除匹配内容）'}
                      </Label>
                      <Input
                        value={rule.replacement}
                        aria-label={`第 ${index + 1} 条规则替换内容`}
                        placeholder={
                          rule.mode === 'regex'
                            ? '例如：$1 baz 或 $&（追加内容）'
                            : '输入替换后的文本，留空即删除'
                        }
                        onChange={(e) =>
                          handleUpdateRule(index, {
                            replacement: e.target.value,
                          })
                        }
                        className='h-8 font-mono text-xs'
                      />
                    </div>
                  </div>

                  {error ? (
                    <p
                      data-testid='google-replacement-rule-error'
                      className='text-xs text-destructive'
                    >
                      {error}
                    </p>
                  ) : null}
                </div>
              )
            })}
          </div>
        )}
      </div>
    </section>
  )
}

export function CragGeminiPanel({
  compat,
  onChange,
}: {
  compat: Compat
  onChange: (next: Compat) => void
}) {
  const active = cragGeminiPersonaFromCompat(compat)
  const globalPrompt = cragGeminiGlobalPromptFromCompat(compat)
  const inboundSystemPlacement =
    cragGeminiInboundSystemPlacementFromCompat(compat)
  const replacementRulesEnabled =
    cragGeminiReplacementRulesEnabledFromCompat(compat)
  const replacementRules = cragGeminiReplacementRulesFromCompat(compat)
  const attachToUser = inboundSystemPlacement === 'user_attachment'
  const stripCaller = inboundSystemPlacement === 'strip'
  const overLimit = globalPrompt.length > CRAGGEMINI_SYSTEM_PROMPT_MAX

  const modeTabs = GOOGLE_MODE_OPTIONS.map((option) => ({
    value: option.value,
    label: option.label,
    description: option.description,
    badge:
      option.value === active ? (
        <span className='inline-flex items-center gap-1 rounded-full bg-ok-1 px-2 py-0.5 text-[10px] font-medium text-ok-5 dark:bg-ok-1/80'>
          <Check className='size-2.5' aria-hidden />
          生效中
        </span>
      ) : null,
  }))

  return (
    <div className='space-y-5'>
      <SlidingTabs
        variant='cards'
        ariaLabel='Google 系统提示词模式'
        items={modeTabs}
        value={active}
        onChange={(nextMode) =>
          onChange({ ...compat, craggemini_persona_preset: nextMode })
        }
        className='grid-cols-1 sm:grid-cols-2'
      />

      <div className='grid items-start gap-5 xl:grid-cols-[minmax(0,25.5rem)_minmax(0,1fr)]'>
        <aside aria-label='Google 提示词配置' className='min-w-0'>
          <div className='overflow-hidden rounded-2xl border border-border/75 bg-card'>
            <div className='flex items-center justify-between gap-2 border-b border-border/60 px-5 py-4'>
              <h3 className='text-base font-semibold tracking-tight'>
                {active === 'zero' ? '0注入' : '官方提示词'}
              </h3>
              <span className='rounded-full bg-ok-1 px-2.5 py-0.5 text-[11px] font-medium text-ok-5 dark:bg-ok-1/80'>
                当前生效
              </span>
            </div>

            <div
              key={active}
              className='animate-prompt-pane-in space-y-4 px-5 py-4'
            >
              <div className='space-y-2'>
                <div className='flex flex-wrap items-center justify-between gap-2'>
                  <Label
                    htmlFor='google-global-system-prompt'
                    className='text-sm font-medium'
                  >
                    全局系统提示词（可选）
                  </Label>
                  <div className='flex items-center gap-2'>
                    <span
                      className={cn(
                        'font-mono text-xs tabular-nums',
                        overLimit ? 'text-destructive' : 'text-muted-foreground'
                      )}
                    >
                      {globalPrompt.length} / {CRAGGEMINI_SYSTEM_PROMPT_MAX}
                    </span>
                    {globalPrompt ? (
                      <Button
                        type='button'
                        variant='ghost'
                        size='sm'
                        className='h-7 gap-1 px-2 text-xs'
                        onClick={() =>
                          onChange({ ...compat, craggemini_system_prompt: '' })
                        }
                      >
                        <RotateCcw className='size-3' aria-hidden />
                        清空
                      </Button>
                    ) : null}
                  </div>
                </div>
                <Textarea
                  id='google-global-system-prompt'
                  rows={5}
                  value={globalPrompt}
                  aria-invalid={overLimit || undefined}
                  placeholder={
                    active === 'official_full'
                      ? '留空仅保留 Google 官方提示词并追加调用方 system；填写后将与调用方 system 一并追加。'
                      : '留空则直接使用调用方请求的 system（均为空时发送空提示词）；填写后将作为前置系统提示词。'
                  }
                  onChange={(e) =>
                    onChange({
                      ...compat,
                      craggemini_system_prompt: e.target.value,
                    })
                  }
                  className='font-mono text-xs leading-6'
                />
                {overLimit ? (
                  <p className='text-xs text-destructive'>
                    Google 全局系统提示词超过 {CRAGGEMINI_SYSTEM_PROMPT_MAX}{' '}
                    字符
                  </p>
                ) : null}
              </div>

              <div className='space-y-2.5 border-t border-border/60 pt-4'>
                <div className='space-y-1'>
                  <Label className='text-sm font-medium'>
                    入站 system 落位方式
                  </Label>
                  <p className='text-xs leading-5 text-muted-foreground'>
                    控制调用方传入的第三方 system
                    提示词处理方式；全局系统提示词始终保留在{' '}
                    <code className='font-mono text-[11px]'>
                      systemInstruction
                    </code>{' '}
                    中。
                  </p>
                </div>
                <SlidingTabs
                  variant='cards'
                  ariaLabel='入站 system 落位方式'
                  items={GOOGLE_INBOUND_PLACEMENT_OPTIONS}
                  value={inboundSystemPlacement}
                  onChange={(nextPlacement) =>
                    onChange({
                      ...compat,
                      craggemini_inbound_system_placement: nextPlacement,
                    })
                  }
                  className='grid-cols-1'
                />
              </div>

              <div className='space-y-2 border-t border-border/60 pt-4 text-xs leading-5 text-muted-foreground'>
                <p>
                  {active === 'official_full'
                    ? stripCaller
                      ? '保留 Google 官方系统提示词不作改动；调用方传入的第三方 system / systemInstruction 及历史 system/developer 消息将被彻底剥离。'
                      : attachToUser
                        ? '保留 Google 官方系统提示词不作改动；调用方传入的 system / systemInstruction 将作为附件文本追加到首条用户消息下方。'
                        : '保留 Google 官方系统提示词不作改动；调用方传入的 system / systemInstruction 经安全清洗后追加到末尾。'
                    : stripCaller
                      ? '不注入 Google 官方系统提示词；调用方传入的第三方 system / systemInstruction 及历史 system/developer 消息将被彻底剥离，仅发送全局系统提示词（为空时省略系统字段）。'
                      : attachToUser
                        ? '不注入 Google 官方系统提示词；调用方传入的 system / systemInstruction 将作为附件文本追加到首条用户消息下方。'
                        : '不注入 Google 官方系统提示词；调用方传入的 system / systemInstruction 直接作为系统提示词出站，均为空时发送空串。'}
                </p>
                <p>
                  统一汇总请求中的 system、systemInstruction、instructions 与
                  system/developer 消息。
                </p>
              </div>
            </div>
          </div>
        </aside>

        <section
          aria-label='Google 出站预览'
          className='min-w-0 xl:sticky xl:top-20'
        >
          <GooglePromptPreview
            mode={active}
            globalPrompt={globalPrompt}
            inboundSystemPlacement={inboundSystemPlacement}
            replacementRulesEnabled={replacementRulesEnabled}
            replacementRules={replacementRules}
          />
        </section>
      </div>

      <GoogleReplacementRulesSection
        enabled={replacementRulesEnabled}
        rules={replacementRules}
        onToggleEnabled={(nextEnabled) =>
          onChange({
            ...compat,
            craggemini_replacement_rules_enabled: nextEnabled,
          })
        }
        onRulesChange={(nextRules) =>
          onChange({
            ...compat,
            craggemini_replacement_rules: nextRules,
          })
        }
      />
    </div>
  )
}
