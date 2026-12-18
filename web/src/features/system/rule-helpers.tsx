import { useState, type ReactNode } from 'react'
import {
  Check,
  ChevronDown,
  ChevronUp,
  CircleAlert,
  FlaskConical,
  Layers,
  Play,
  RotateCcw,
  ShieldCheck,
  Sparkles,
  Trash2,
} from 'lucide-react'
import { cn } from '@/lib/utils'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { handleRovingKeyDown } from './prompt-presentation'

const TIP_CLASS =
  'pointer-events-none absolute -top-8 left-1/2 z-50 -translate-x-1/2 rounded-md bg-foreground px-2 py-1 text-[11px] whitespace-nowrap text-background opacity-0 shadow-xs transition-opacity group-focus-within/tip:opacity-100 group-hover/tip:opacity-100'

const TRACK_TONES: Record<string, string> = {
  header: 'border-select-border/40 bg-select-surface text-select-fg',
  system: 'border-ok-2/60 bg-ok-1 text-ok-5 dark:bg-ok-1/70',
  leading_messages:
    'border-caution-2/60 bg-caution-1 text-caution-5 dark:bg-caution-1/75',
  anchored:
    'border-caution-2/60 bg-caution-1 text-caution-5 dark:bg-caution-1/75',
  tools_description: 'border-select-border/40 bg-select-surface text-select-fg',
  payload: 'border-warn-2/60 bg-warn-1 text-warn-5 dark:bg-warn-1/75',
  invariant: 'border-border/75 bg-muted/60 text-foreground',
}

export function sanitizerTrackTone(track: string): string {
  return TRACK_TONES[track] ?? TRACK_TONES.invariant
}

export function sanitizerScopeLabel(scope: string): string {
  if (scope === 'prompt') return '提示词'
  if (scope === 'tools') return '工具描述'
  return '全部'
}

export function RuleMoveButton({
  ariaLabel,
  boundaryLabel,
  tooltipText,
  disabled,
  icon,
  onClick,
}: {
  ariaLabel: string
  boundaryLabel: string
  tooltipText: string
  disabled: boolean
  icon: ReactNode
  onClick: () => void
}) {
  return (
    <span className='group/tip relative inline-flex'>
      <span
        tabIndex={disabled ? 0 : undefined}
        role={disabled ? 'note' : undefined}
        title={tooltipText}
        aria-label={disabled ? boundaryLabel : undefined}
        className={cn(
          'inline-flex rounded-md',
          disabled &&
            'cursor-not-allowed focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'
        )}
      >
        <Button
          type='button'
          variant='outline'
          size='icon'
          aria-label={ariaLabel}
          disabled={disabled}
          className='size-6'
          onClick={onClick}
        >
          {icon}
        </Button>
      </span>
      <span role='tooltip' className={TIP_CLASS}>
        {tooltipText}
      </span>
    </span>
  )
}

export function ConfirmRuleDeleteButton({
  testId,
  ariaLabel,
  tooltipText,
  dialogTitle,
  dialogDescription,
  confirmText = '删除规则',
  buttonClassName = 'size-7',
  iconClassName = 'size-3.5',
  onConfirm,
}: {
  testId?: string
  ariaLabel: string
  tooltipText: string
  dialogTitle: string
  dialogDescription: string
  confirmText?: string
  buttonClassName?: string
  iconClassName?: string
  onConfirm: () => void
}) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <span className='group/tip relative inline-flex'>
        <Button
          type='button'
          variant='destructive-outline'
          size='icon'
          data-testid={testId}
          aria-label={ariaLabel}
          title={tooltipText}
          className={buttonClassName}
          onClick={() => setOpen(true)}
        >
          <Trash2 className={iconClassName} aria-hidden />
        </Button>
        <span role='tooltip' className={TIP_CLASS}>
          {tooltipText}
        </span>
      </span>
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        title={dialogTitle}
        desc={dialogDescription}
        confirmText={confirmText}
        isLoading={false}
        destructive
        handleConfirm={() => {
          onConfirm()
          setOpen(false)
        }}
      />
    </>
  )
}

export function ConfirmClearPromptButton({
  onConfirm,
}: {
  onConfirm: () => void
}) {
  const [open, setOpen] = useState(false)
  return (
    <>
      <Button
        type='button'
        variant='destructive-outline'
        size='sm'
        data-testid='google-clear-global-prompt-btn'
        className='h-7 gap-1 px-2 text-xs'
        onClick={() => setOpen(true)}
      >
        <RotateCcw className='size-3' aria-hidden />
        清空全局提示词
      </Button>
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        title='清空 Google 全局系统提示词？'
        desc='将清空当前草稿中的全局系统提示词内容，保存路由配置前可点击撤销修改恢复。'
        confirmText='清空全局提示词'
        isLoading={false}
        destructive
        handleConfirm={() => {
          onConfirm()
          setOpen(false)
        }}
      />
    </>
  )
}

export type SanitizerRuleLike<S extends string = string> = {
  id: string
  enabled: boolean
  label: string
  scope: S
  pattern: string
  replacement: string
}

export function renderSanitizerRuleRow<S extends string>({
  rule,
  index,
  rowKey,
  prefix,
  noun,
  fallbackIdPrefix,
  problem,
  replacementProblem,
  maxLabelLength,
  labelPlaceholder,
  patternPlaceholder,
  replacementPlaceholder,
  scopeOptions,
  deleteTooltip,
  deleteAriaLabel,
  deleteDesc,
  onUpdate,
  onRemove,
}: {
  rule: SanitizerRuleLike<S>
  index: number
  rowKey: string
  prefix: string
  noun: string
  fallbackIdPrefix: string
  problem: string | null
  replacementProblem: boolean
  maxLabelLength: number
  labelPlaceholder: string
  patternPlaceholder: string
  replacementPlaceholder: string
  scopeOptions: readonly { value: S; label: string }[]
  deleteTooltip: string
  deleteAriaLabel?: string
  deleteDesc: string
  onUpdate: (patch: Partial<SanitizerRuleLike<S>>) => void
  onRemove: () => void
}) {
  const num = index + 1
  return (
    <div
      key={rowKey}
      data-testid={`${prefix}-rule-row-${index}`}
      className={cn(
        'space-y-3 rounded-xl border bg-card p-3.5 transition-colors',
        problem ? 'border-destructive/65' : 'border-border/70'
      )}
    >
      <div className='flex flex-wrap items-center gap-2'>
        <span className='font-mono text-[11px] font-medium text-muted-foreground tabular-nums'>
          #{num}
        </span>
        <span className='rounded bg-muted/65 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground'>
          {rule.id || `${fallbackIdPrefix}-${num}`}
        </span>

        <label className='flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground'>
          <Switch
            data-testid={`${prefix}-rule-enabled-${index}`}
            aria-label={`启用第 ${num} 条${noun}`}
            checked={rule.enabled}
            onCheckedChange={(enabled) => onUpdate({ enabled })}
          />
          <span>{rule.enabled ? '启用' : '停用'}</span>
        </label>

        <div className='min-w-[10rem] flex-1'>
          <Input
            value={rule.label}
            data-testid={`${prefix}-rule-label-${index}`}
            aria-label={`第 ${num} 条${noun}备注`}
            maxLength={maxLabelLength}
            placeholder={labelPlaceholder}
            onChange={(e) => onUpdate({ label: e.target.value })}
            className='h-7 text-xs'
          />
        </div>

        <div
          className='inline-flex rounded-lg border border-border/70 bg-muted/30 p-0.5 text-[11px]'
          role='group'
          aria-label={`第 ${num} 条${noun}作用域`}
        >
          {scopeOptions.map((opt) => {
            const active = rule.scope === opt.value
            return (
              <button
                key={opt.value}
                type='button'
                data-testid={`${prefix}-rule-scope-${index}-${opt.value}`}
                aria-pressed={active}
                onClick={() => onUpdate({ scope: opt.value })}
                className={cn(
                  'rounded-md px-2 py-0.5 font-medium transition-colors',
                  active
                    ? 'bg-card text-foreground shadow-xs'
                    : 'text-muted-foreground hover:text-foreground'
                )}
              >
                {opt.label}
              </button>
            )
          })}
        </div>

        <ConfirmRuleDeleteButton
          testId={`${prefix}-rule-delete-${index}`}
          ariaLabel={deleteAriaLabel ?? `删除第 ${num} 条${noun}`}
          tooltipText={deleteTooltip}
          dialogTitle={`删除第 ${num} 条${noun}？`}
          dialogDescription={deleteDesc}
          onConfirm={onRemove}
        />
      </div>

      <div className='grid gap-2.5 md:grid-cols-2'>
        <div className='space-y-1'>
          <Label
            htmlFor={`${prefix}-rule-pattern-${index}`}
            className='text-[11px] text-muted-foreground'
          >
            匹配模式（支持行内 * 通配，大小写不敏感）
          </Label>
          <Input
            id={`${prefix}-rule-pattern-${index}`}
            data-testid={`${prefix}-rule-pattern-${index}`}
            value={rule.pattern}
            aria-label={`第 ${num} 条${noun}匹配模式`}
            aria-invalid={problem && !replacementProblem ? true : undefined}
            aria-describedby={
              problem && !replacementProblem
                ? `${prefix}-rule-error-${index}`
                : undefined
            }
            placeholder={patternPlaceholder}
            onChange={(e) => onUpdate({ pattern: e.target.value })}
            className='h-8 font-mono text-xs'
          />
        </div>

        <div className='space-y-1'>
          <Label
            htmlFor={`${prefix}-rule-replacement-${index}`}
            className='text-[11px] text-muted-foreground'
          >
            替换内容（留空表示直接删除）
          </Label>
          <Input
            id={`${prefix}-rule-replacement-${index}`}
            data-testid={`${prefix}-rule-replacement-${index}`}
            value={rule.replacement}
            aria-label={`第 ${num} 条${noun}替换内容`}
            aria-invalid={replacementProblem ? true : undefined}
            aria-describedby={
              replacementProblem ? `${prefix}-rule-error-${index}` : undefined
            }
            placeholder={replacementPlaceholder}
            onChange={(e) => onUpdate({ replacement: e.target.value })}
            className='h-8 font-mono text-xs'
          />
        </div>
      </div>

      {problem ? (
        <p
          id={`${prefix}-rule-error-${index}`}
          role='alert'
          data-testid={`${prefix}-rule-error-${index}`}
          className='text-[11px] text-destructive'
        >
          {problem}
        </p>
      ) : null}
    </div>
  )
}

export type SanitizerDiffField = {
  show: boolean
  label: string
  before: string
  after: string
  changed: boolean
  beforeTestId?: string
  afterTestId?: string
  maxHeightClass?: string
}

export function renderSanitizerPreviewResult({
  testIdPrefix,
  positiveBadge,
  positiveIcon,
  statusText,
  channelText,
  invariantLabel,
  showInvariant,
  toolsUntouchedText,
  rulesApplied,
  noRulesText,
  customMatches,
  sanitizeText,
  formatLocation,
  diffs,
}: {
  testIdPrefix: string
  positiveBadge: boolean
  positiveIcon: 'shield' | 'check' | null
  statusText: string
  channelText: string
  invariantLabel: string
  showInvariant: boolean
  toolsUntouchedText: string | null
  rulesApplied: readonly string[]
  noRulesText: string
  customMatches: readonly {
    id: string
    label?: string
    scope: string
    match_count: number
    locations: readonly string[]
  }[]
  sanitizeText: (value: string) => string
  formatLocation: (loc: string) => string
  diffs: readonly SanitizerDiffField[]
}) {
  return (
    <div
      data-testid={`${testIdPrefix}-result`}
      className='animate-prompt-pane-in space-y-3 rounded-xl border border-border/70 bg-card p-3.5'
    >
      <div className='flex flex-wrap items-center gap-2'>
        <span
          className={cn(
            'inline-flex items-center gap-1 rounded-full px-2.5 py-0.5 text-[11px] font-medium',
            positiveBadge
              ? 'bg-ok-1 text-ok-5 dark:bg-ok-1/80'
              : 'bg-muted text-muted-foreground'
          )}
        >
          {positiveIcon === 'shield' ? (
            <ShieldCheck className='size-3' aria-hidden />
          ) : positiveIcon === 'check' ? (
            <Check className='size-3' aria-hidden />
          ) : null}
          {statusText}
        </span>
        <Badge variant='outline' className='font-normal'>
          {channelText}
        </Badge>
        {showInvariant ? (
          <span className='inline-flex items-center gap-1 rounded-md border border-ok-2/60 bg-ok-1/40 px-2 py-0.5 text-[11px] text-ok-5 dark:bg-ok-1/30'>
            <ShieldCheck className='size-3' aria-hidden />
            {invariantLabel}
          </span>
        ) : null}
        {toolsUntouchedText ? (
          <span className='text-[11px] text-muted-foreground'>
            {toolsUntouchedText}
          </span>
        ) : null}
      </div>

      <div data-testid={`${testIdPrefix}-rules`} className='space-y-1.5'>
        <span className='text-[11px] font-medium text-muted-foreground'>
          命中规则（{rulesApplied.length}）
        </span>
        {rulesApplied.length > 0 ? (
          <div className='flex flex-wrap items-center gap-1.5'>
            {rulesApplied.map((ruleId) => (
              <code
                key={ruleId}
                className='rounded-md border border-select-border/40 bg-select-surface px-2 py-0.5 font-mono text-[11px] text-select-fg'
              >
                {sanitizeText(ruleId)}
              </code>
            ))}
          </div>
        ) : (
          <p className='text-xs text-muted-foreground'>{noRulesText}</p>
        )}
      </div>

      {customMatches.length > 0 ? (
        <div
          data-testid={`${testIdPrefix}-custom-matches`}
          className='space-y-1.5'
        >
          <span className='text-[11px] font-medium text-muted-foreground'>
            自定义规则命中详情
          </span>
          <div className='flex flex-wrap gap-1.5'>
            {customMatches.map((match) => (
              <span
                key={match.id}
                className='inline-flex flex-wrap items-center gap-1.5 rounded-lg border border-ok-2/70 bg-ok-1/45 px-2.5 py-1 text-[11px] text-ok-5 dark:bg-ok-1/30'
              >
                <span className='font-medium'>
                  {sanitizeText(match.label || match.id)}
                </span>
                <span className='rounded bg-card/75 px-1 py-0.5 text-[10px] text-foreground'>
                  {sanitizerScopeLabel(match.scope)}
                </span>
                <span className='font-mono tabular-nums'>
                  命中 {match.match_count} 次
                </span>
                {match.locations.length > 0 ? (
                  <span className='text-[10px] opacity-85'>
                    ({match.locations.map(formatLocation).join(' / ')})
                  </span>
                ) : null}
              </span>
            ))}
          </div>
        </div>
      ) : null}

      {diffs.map((item) => {
        if (!item.show) return null
        const maxH = item.maxHeightClass ?? 'max-h-40'
        const baseCls =
          'overflow-auto rounded-lg border p-3 font-mono text-xs leading-5 break-words whitespace-pre-wrap'
        return (
          <div key={item.label} className='grid gap-3 lg:grid-cols-2'>
            <div className='space-y-1'>
              <span className='text-[11px] font-medium text-muted-foreground'>
                {item.label} · 清洗前
              </span>
              <pre
                data-testid={item.beforeTestId}
                className={cn(
                  maxH,
                  baseCls,
                  'border-border/70 bg-muted/30 text-foreground/85'
                )}
              >
                {item.before || '（空）'}
              </pre>
            </div>
            <div className='space-y-1'>
              <span className='text-[11px] font-medium text-foreground'>
                {item.label} · 清洗后
                {item.changed ? '（已改写）' : '（无变化）'}
              </span>
              <pre
                data-testid={item.afterTestId}
                className={cn(
                  maxH,
                  baseCls,
                  item.changed
                    ? 'border-ok-2/70 bg-ok-1/25 text-foreground'
                    : 'border-border/70 bg-muted/30 text-foreground/85'
                )}
              >
                {item.after || '（空）'}
              </pre>
            </div>
          </div>
        )
      })}
    </div>
  )
}

export function SanitizerCatalogShell({
  open,
  onToggleOpen,
  title,
  countText,
  toggleTestId,
  panelTestId,
  emptyText,
  hasCatalog,
  tracks,
  renderToggleText,
  children,
}: {
  open: boolean
  onToggleOpen: () => void
  title: string
  countText: string | null
  toggleTestId: string
  panelTestId: string
  emptyText: string
  hasCatalog: boolean
  tracks: readonly { id: string; name: string }[]
  renderToggleText: (open: boolean) => string
  children: ReactNode
}) {
  return (
    <div className='space-y-3 border-t border-border/60 pt-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <Layers className='size-4 text-primary' aria-hidden />
          <h4 className='text-sm font-medium text-foreground'>{title}</h4>
          {tracks.length > 0 ? (
            <div className='flex flex-wrap items-center gap-1'>
              {tracks.map((track) => (
                <span
                  key={track.id}
                  className={cn(
                    'inline-flex items-center rounded-md border px-1.5 py-0.5 text-[10px] font-medium',
                    sanitizerTrackTone(track.id)
                  )}
                >
                  {track.name}
                </span>
              ))}
            </div>
          ) : null}
          {countText ? (
            <span className='font-mono text-[11px] text-muted-foreground tabular-nums'>
              {countText}
            </span>
          ) : null}
        </div>
        <Button
          type='button'
          size='sm'
          variant={open ? 'secondary' : 'outline'}
          data-testid={toggleTestId}
          aria-expanded={open}
          className='h-7 gap-1 px-2.5 text-xs'
          onClick={onToggleOpen}
        >
          {open ? (
            <ChevronUp className='size-3.5' aria-hidden />
          ) : (
            <ChevronDown className='size-3.5' aria-hidden />
          )}
          {renderToggleText(open)}
        </Button>
      </div>

      {open ? (
        <div
          data-testid={panelTestId}
          className='animate-prompt-pane-in space-y-4 rounded-xl border border-border/70 bg-muted/15 p-4'
        >
          {hasCatalog ? (
            children
          ) : (
            <p className='text-xs text-muted-foreground'>{emptyText}</p>
          )}
        </div>
      ) : null}
    </div>
  )
}

export function renderSanitizerRadioPills<T extends string>({
  ariaLabel,
  testIdPrefix,
  options,
  value,
  disabled,
  onChange,
  itemClassName = 'px-2.5 py-1',
  groupClassName = 'inline-flex flex-wrap rounded-lg border border-border/70 bg-muted/35 p-0.5 text-[11px]',
}: {
  ariaLabel: string
  testIdPrefix: string
  options: readonly { value: T; label: string; testIdSuffix?: string }[]
  value: T
  disabled?: boolean
  onChange: (next: T) => void
  itemClassName?: string
  groupClassName?: string
}) {
  const values = options.map((o) => o.value)
  return (
    <div role='radiogroup' aria-label={ariaLabel} className={groupClassName}>
      {options.map((opt, index) => {
        const selected = value === opt.value
        return (
          <button
            key={opt.testIdSuffix ?? opt.value}
            type='button'
            role='radio'
            aria-checked={selected}
            tabIndex={selected ? 0 : -1}
            disabled={disabled}
            data-testid={`${testIdPrefix}-${opt.testIdSuffix ?? opt.value}`}
            onClick={() => onChange(opt.value)}
            onKeyDown={(e) => handleRovingKeyDown(e, index, values, onChange)}
            className={cn(
              'rounded-md font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none disabled:cursor-not-allowed',
              itemClassName,
              selected
                ? 'bg-card text-foreground shadow-xs'
                : 'text-muted-foreground hover:text-foreground'
            )}
          >
            {opt.label}
          </button>
        )
      })}
    </div>
  )
}

export function SanitizerPreviewDrawerShell({
  open,
  onToggleOpen,
  title,
  toggleTestId,
  panelTestId,
  controlsBar,
  exemptBanner,
  primaryField,
  toolField,
  userField,
  runButtonTestId,
  runButtonLabel,
  canRun,
  loading,
  draftProblem,
  hasResult,
  error,
  onRun,
  onClearResult,
  resultNode,
}: {
  open: boolean
  onToggleOpen: () => void
  title: string
  toggleTestId: string
  panelTestId: string
  controlsBar: ReactNode
  exemptBanner: ReactNode
  primaryField: {
    id: string
    label: string
    value: string
    placeholder: string
    onChange: (value: string) => void
  }
  toolField: {
    id: string
    label: string
    value: string
    placeholder: string
    onChange: (value: string) => void
  }
  userField: {
    id: string
    label: string
    value: string
    placeholder: string
    onChange: (value: string) => void
  }
  runButtonTestId: string
  runButtonLabel: string
  canRun: boolean
  loading: boolean
  draftProblem: string | null
  hasResult: boolean
  error: string | null
  onRun: () => void
  onClearResult: () => void
  resultNode: ReactNode
}) {
  const fields = [primaryField, toolField]
  return (
    <div className='space-y-3 border-t border-border/60 pt-4'>
      <div className='flex flex-wrap items-center justify-between gap-2'>
        <div className='flex flex-wrap items-center gap-2'>
          <FlaskConical className='size-4 text-primary' aria-hidden />
          <h4 className='text-sm font-medium text-foreground'>{title}</h4>
          <Badge variant='secondary' className='font-normal'>
            仅模拟 · 不改动线上配置
          </Badge>
        </div>
        <Button
          type='button'
          size='sm'
          variant={open ? 'secondary' : 'outline'}
          data-testid={toggleTestId}
          aria-expanded={open}
          className='h-7 gap-1 px-2.5 text-xs'
          onClick={onToggleOpen}
        >
          {open ? (
            <>
              <ChevronUp className='size-3.5' aria-hidden />
              收起测试台
            </>
          ) : (
            <>
              <ChevronDown className='size-3.5' aria-hidden />
              展开测试台
            </>
          )}
        </Button>
      </div>

      {open ? (
        <div
          data-testid={panelTestId}
          className='animate-prompt-pane-in space-y-3.5 rounded-xl border border-border/70 bg-muted/15 p-4'
        >
          {controlsBar}
          {exemptBanner}
          <div className='grid gap-3 lg:grid-cols-2'>
            {fields.map((f) => (
              <div key={f.id} className='space-y-1.5'>
                <Label htmlFor={f.id} className='text-xs text-muted-foreground'>
                  {f.label}
                </Label>
                <Textarea
                  id={f.id}
                  rows={4}
                  value={f.value}
                  placeholder={f.placeholder}
                  onChange={(e) => f.onChange(e.target.value)}
                  className='font-mono text-xs leading-5'
                />
              </div>
            ))}
          </div>
          <div className='space-y-1.5'>
            <Label
              htmlFor={userField.id}
              className='text-xs text-muted-foreground'
            >
              {userField.label}
            </Label>
            <Textarea
              id={userField.id}
              rows={2}
              value={userField.value}
              placeholder={userField.placeholder}
              onChange={(e) => userField.onChange(e.target.value)}
              className='font-mono text-xs leading-5'
            />
          </div>
          <div className='flex flex-wrap items-center gap-2.5'>
            <Button
              type='button'
              size='sm'
              data-testid={runButtonTestId}
              disabled={!canRun || Boolean(draftProblem) || loading}
              loading={loading}
              className='h-8 gap-1.5 px-3 text-xs'
              onClick={onRun}
            >
              <Play className='size-3.5' aria-hidden />
              {runButtonLabel}
            </Button>
            {hasResult ? (
              <Button
                type='button'
                size='sm'
                variant='ghost'
                className='h-8 gap-1 px-2 text-xs text-muted-foreground'
                onClick={onClearResult}
              >
                <RotateCcw className='size-3' aria-hidden />
                清空结果
              </Button>
            ) : null}
            {draftProblem ? (
              <span className='text-xs text-destructive'>
                请先修正规则校验错误再预览：{draftProblem}
              </span>
            ) : (
              <span className='text-[11px] text-muted-foreground'>
                直接使用当前表单草稿（含未保存自定义规则）运行模拟。
              </span>
            )}
          </div>
          {error ? (
            <div
              role='alert'
              className='flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/5 px-3 py-2 text-xs text-destructive'
            >
              <CircleAlert className='mt-0.5 size-3.5 shrink-0' aria-hidden />
              <span>{error}</span>
            </div>
          ) : null}
          {resultNode}
        </div>
      ) : null}
    </div>
  )
}

export function FillSampleButton({
  testId,
  onClick,
}: {
  testId: string
  onClick: () => void
}) {
  return (
    <Button
      type='button'
      size='sm'
      variant='ghost'
      data-testid={testId}
      className='ml-auto h-7 gap-1 px-2 text-xs text-muted-foreground hover:text-foreground'
      onClick={onClick}
    >
      <Sparkles className='size-3' aria-hidden />
      填充示例
    </Button>
  )
}
