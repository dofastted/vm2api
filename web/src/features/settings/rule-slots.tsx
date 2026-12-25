import { useState, type ReactNode } from 'react'
import { useMutation } from '@tanstack/react-query'
import { Plus, Trash2 } from 'lucide-react'
import { NO_AUTOFILL_INPUT_PROPS } from '@/lib/autofill'
import { Button } from '@/components/ui/button'
import { Switch } from '@/components/ui/switch'
import { Segmented } from './fields'
import {
  MAX_REDACTION_RULES,
  MAX_SANITIZER_RULES,
  RULE_SCOPES,
  SANITIZERS,
  newSanitizerRule,
  previewSanitizer,
  redactionRuleProblem,
  sanitizerRuleProblem,
  toRedactionRule,
  toRuleItem,
  type PreviewText,
  type RedactionRule,
  type RedactionRuleItem,
  type SanitizerId,
  type SanitizerRule,
} from './sanitizer-rules'
import { useSettings } from './settings-context'
import { getIn, isUnder, sameValue } from './settings-model'

type RuleListProps = { path: string; disabled: boolean }

const firstProblem = (problems: (string | null)[]): string | null => {
  const index = problems.findIndex(Boolean)
  return index < 0 ? null : `第 ${index + 1} 条：${problems[index]}`
}

function RuleCard({
  index,
  problem,
  disabled,
  onRemove,
  children,
}: {
  index: number
  problem: string | null
  disabled: boolean
  onRemove: () => void
  children: ReactNode
}) {
  return (
    <li className='set-rule' data-invalid={problem ? true : undefined}>
      <div className='set-rule-fields'>
        {children}
        <Button
          type='button'
          size='sm'
          variant='destructive-outline'
          disabled={disabled}
          aria-label={`删除第 ${index + 1} 条规则`}
          onClick={onRemove}
        >
          <Trash2 aria-hidden />
          删除
        </Button>
      </div>
      {problem ? <p className='set-error'>{problem}</p> : null}
    </li>
  )
}

export function RedactionRules({ path, disabled }: RuleListProps) {
  const store = useSettings()
  const saved = store.value(path) as RedactionRule[]
  const [items, setItems] = useState(() => saved.map(toRuleItem))
  // 放弃改动或读到新值时，换成新的内容；自己刚改的不会走到这里。
  if (!sameValue(items.map(toRedactionRule), saved)) {
    setItems(saved.map(toRuleItem))
  }
  const update = (next: RedactionRuleItem[]) => {
    setItems(next)
    store.change(
      path,
      next.map(toRedactionRule),
      firstProblem(next.map(redactionRuleProblem))
    )
  }
  const patch = (index: number, part: Partial<RedactionRuleItem>) =>
    update(items.map((item, i) => (i === index ? { ...item, ...part } : item)))
  return (
    <div className='space-y-3'>
      {items.length ? (
        <ul className='space-y-2'>
          {items.map((item, index) => {
            const n = index + 1
            return (
              <RuleCard
                key={index}
                index={index}
                problem={redactionRuleProblem(item)}
                disabled={disabled}
                onRemove={() => update(items.filter((_, i) => i !== index))}
              >
                <input
                  {...NO_AUTOFILL_INPUT_PROPS}
                  className='set-in set-rule-name'
                  aria-label={`第 ${n} 条的名称`}
                  placeholder='名称'
                  disabled={disabled}
                  value={item.name}
                  onChange={(event) =>
                    patch(index, { name: event.target.value })
                  }
                />
                <Segmented
                  label={`第 ${n} 条的匹配方式`}
                  options={[
                    ['prefix', '前缀'],
                    ['regex', '正则'],
                  ]}
                  value={item.mode}
                  disabled={disabled}
                  onChange={(mode) => patch(index, { mode })}
                />
                <input
                  {...NO_AUTOFILL_INPUT_PROPS}
                  className='set-in set-rule-text'
                  aria-label={`第 ${n} 条要匹配的内容`}
                  placeholder={
                    item.mode === 'regex' ? 'sk_[a-z0-9]{20,}' : 'sk_live_'
                  }
                  disabled={disabled}
                  value={item.text}
                  onChange={(event) =>
                    patch(index, { text: event.target.value })
                  }
                />
              </RuleCard>
            )
          })}
        </ul>
      ) : null}
      <Button
        type='button'
        size='sm'
        variant='outline'
        disabled={disabled || items.length >= MAX_REDACTION_RULES}
        onClick={() =>
          update([...items, { name: '', mode: 'prefix', text: '' }])
        }
      >
        <Plus aria-hidden />
        添加规则
      </Button>
      {items.length >= MAX_REDACTION_RULES ? (
        <p className='set-hint'>最多 {MAX_REDACTION_RULES} 条。</p>
      ) : null}
    </div>
  )
}

export function SanitizerRules({
  kind,
  path,
  disabled,
}: RuleListProps & { kind: SanitizerId }) {
  const store = useSettings()
  const rules = store.value(path) as SanitizerRule[]
  const full = rules.length >= MAX_SANITIZER_RULES
  const update = (next: SanitizerRule[]) =>
    store.change(path, next, firstProblem(next.map(sanitizerRuleProblem)))
  const patch = (index: number, part: Partial<SanitizerRule>) =>
    update(rules.map((rule, i) => (i === index ? { ...rule, ...part } : rule)))
  return (
    <div className='space-y-3'>
      <p className='set-hint'>* 代表任意内容，不分大小写。</p>
      {rules.length ? (
        <ul className='space-y-2'>
          {rules.map((rule, index) => {
            const n = index + 1
            return (
              <RuleCard
                key={rule.id}
                index={index}
                problem={sanitizerRuleProblem(rule)}
                disabled={disabled}
                onRemove={() => update(rules.filter((_, i) => i !== index))}
              >
                <Switch
                  aria-label={`启用第 ${n} 条规则`}
                  checked={rule.enabled}
                  disabled={disabled}
                  onCheckedChange={(enabled) => patch(index, { enabled })}
                />
                <input
                  {...NO_AUTOFILL_INPUT_PROPS}
                  className='set-in set-rule-name'
                  aria-label={`第 ${n} 条的备注`}
                  placeholder='备注'
                  disabled={disabled}
                  value={rule.label}
                  onChange={(event) =>
                    patch(index, { label: event.target.value })
                  }
                />
                <Segmented
                  label={`第 ${n} 条对哪里生效`}
                  options={RULE_SCOPES}
                  value={rule.scope}
                  disabled={disabled}
                  onChange={(scope) => patch(index, { scope })}
                />
                <input
                  {...NO_AUTOFILL_INPUT_PROPS}
                  className='set-in set-rule-text'
                  aria-label={`第 ${n} 条要匹配的内容`}
                  placeholder='要匹配的内容'
                  disabled={disabled}
                  value={rule.pattern}
                  onChange={(event) =>
                    patch(index, { pattern: event.target.value })
                  }
                />
                <input
                  {...NO_AUTOFILL_INPUT_PROPS}
                  className='set-in set-rule-text'
                  aria-label={`第 ${n} 条换成什么`}
                  placeholder='换成什么，留空就删除'
                  disabled={disabled}
                  value={rule.replacement}
                  onChange={(event) =>
                    patch(index, { replacement: event.target.value })
                  }
                />
              </RuleCard>
            )
          })}
        </ul>
      ) : null}
      <div className='flex flex-wrap items-center gap-2'>
        <Button
          type='button'
          size='sm'
          variant='outline'
          disabled={disabled || full}
          onClick={() => update([...rules, newSanitizerRule(kind, rules)])}
        >
          <Plus aria-hidden />
          添加规则
        </Button>
        {SANITIZERS[kind].examples.map((example) => (
          <Button
            key={example.label}
            type='button'
            size='sm'
            variant='ghost'
            disabled={disabled || full}
            onClick={() =>
              update([...rules, newSanitizerRule(kind, rules, example)])
            }
          >
            示例：{example.label}
          </Button>
        ))}
      </div>
      {full ? (
        <p className='set-hint'>最多 {MAX_SANITIZER_RULES} 条。</p>
      ) : null}
      <SanitizerPreview kind={kind} blocked={!!store.problem(path)} />
    </div>
  )
}

const PREVIEW_FIELDS = [
  ['prompt', '系统提示词'],
  ['user_message', '用户消息'],
  ['tool_description', '工具说明'],
] as const

/** 试一段文本：用页面上的设置跑一遍，原文和结果并排。 */
function SanitizerPreview({
  kind,
  blocked,
}: {
  kind: SanitizerId
  blocked: boolean
}) {
  const store = useSettings()
  const [open, setOpen] = useState(false)
  const [text, setText] = useState<PreviewText>({
    prompt: '',
    user_message: '',
    tool_description: '',
  })
  const run = useMutation({
    mutationFn: () => {
      const { configPath } = SANITIZERS[kind]
      const saved = getIn(store.docs.routing, configPath.split('.')) as Record<
        string,
        unknown
      >
      const changed = Object.entries(store.draft[store.scope] ?? {}).flatMap(
        ([path, value]) =>
          isUnder(path, configPath)
            ? [[path.slice(configPath.length + 1), value] as const]
            : []
      )
      return previewSanitizer(kind, text, {
        ...saved,
        ...Object.fromEntries(changed),
      })
    },
  })
  const empty = !Object.values(text).some((value) => value.trim())
  if (!open) {
    return (
      <Button
        type='button'
        size='sm'
        variant='outline'
        onClick={() => setOpen(true)}
      >
        试一段文本
      </Button>
    )
  }
  return (
    <div className='set-try'>
      <div className='grid gap-3 md:grid-cols-3'>
        {PREVIEW_FIELDS.map(([key, label]) => (
          <label key={key} className='grid gap-1.5'>
            <span>{label}</span>
            <textarea
              {...NO_AUTOFILL_INPUT_PROPS}
              className='set-in set-area'
              rows={4}
              value={text[key]}
              onChange={(event) =>
                setText({ ...text, [key]: event.target.value })
              }
            />
          </label>
        ))}
      </div>
      <div className='flex flex-wrap items-center gap-2'>
        <Button
          type='button'
          size='sm'
          variant='outline'
          loading={run.isPending}
          disabled={empty || blocked}
          onClick={() => run.mutate()}
        >
          查看结果
        </Button>
        <Button
          type='button'
          size='sm'
          variant='ghost'
          onClick={() => {
            run.reset()
            setOpen(false)
          }}
        >
          收起
        </Button>
        <span className='set-hint'>
          {blocked
            ? '先改好上面填错的规则。'
            : empty
              ? '至少填一处。'
              : '用的是页面上的设置，没保存的也算。'}
        </span>
      </div>
      {run.error ? (
        <p role='alert' className='set-error'>
          没有得到结果：{run.error.message}
        </p>
      ) : null}
      {run.data ? (
        <div role='status' className='grid gap-3'>
          {run.data.changed ? (
            PREVIEW_FIELDS.filter(
              ([key]) => run.data.before[key] !== run.data.after[key]
            ).map(([key, label]) => (
              <div key={key} className='grid gap-2 md:grid-cols-2'>
                <figure>
                  <figcaption>{label}：原文</figcaption>
                  <pre>{run.data.before[key]}</pre>
                </figure>
                <figure>
                  <figcaption>清洗后</figcaption>
                  <pre>{run.data.after[key] || '（全部删除）'}</pre>
                </figure>
              </div>
            ))
          ) : (
            <p>没有内容被改动。</p>
          )}
        </div>
      ) : null}
    </div>
  )
}
