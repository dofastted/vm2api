import { useEffect, useRef, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { JevInterceptConfig, PolicyRule } from '@/types/panel-routing'
import { Plus, RotateCcw } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { useServerDraft } from '@/hooks/use-server-draft'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { apiKeysQueryOptions } from '@/features/keys/queries'
import { SaveBar } from '@/features/settings/save-bar'
import { Group, ToggleItem, ToggleList, Trash2Icon } from './blocks'
import { jevInterceptQueryOptions, refusalGuardsQueryOptions } from './queries'
import { formatDurationMinutes } from './upstream-400'

const RULE_LABELS: Record<string, string> = {
  nsfw: '色情',
  distill: '蒸馏',
  crack: '破解',
  jailbreak: '破限',
  custom: '自定义',
}

function linesOf(text: string) {
  return text
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)
}

function ruleKey(rules: PolicyRule[] = []) {
  return JSON.stringify(
    rules
      .filter((rule) => rule.source.trim())
      .map((rule) => ({
        category: rule.category || 'custom',
        source: rule.source.trim(),
        enabled: rule.enabled !== false,
      }))
  )
}

type Draft = {
  hard_regex_enabled: boolean
  openai_platform_enabled: boolean
  google_platform_enabled: boolean
  expand_base64: boolean
  strip_reminders: boolean
  rules: PolicyRule[]
  patterns: string
  bypass_api_key_id: string
}

function draftOf(data: JevInterceptConfig): Draft {
  return {
    hard_regex_enabled: data.hard_regex_enabled,
    openai_platform_enabled: data.openai_platform_enabled === true,
    google_platform_enabled: data.google_platform_enabled === true,
    expand_base64: data.expand_base64 !== false,
    strip_reminders: data.strip_reminders !== false,
    rules: data.rules || [],
    patterns: (data.patterns || []).join('\n'),
    bypass_api_key_id: data.bypass_api_key_id || '',
  }
}

function draftDiffers(draft: Draft, saved: Draft) {
  return (
    draft.hard_regex_enabled !== saved.hard_regex_enabled ||
    draft.openai_platform_enabled !== saved.openai_platform_enabled ||
    draft.google_platform_enabled !== saved.google_platform_enabled ||
    draft.expand_base64 !== saved.expand_base64 ||
    draft.strip_reminders !== saved.strip_reminders ||
    ruleKey(draft.rules) !== ruleKey(saved.rules) ||
    linesOf(draft.patterns).join('\n') !== linesOf(saved.patterns).join('\n') ||
    draft.bypass_api_key_id !== saved.bypass_api_key_id
  )
}

/** The stored hit carries `rule.source.slice(0, 120)`; find the rule it came from. */
function ruleIndexOf(rules: PolicyRule[], source: string) {
  const want = source.trim()
  if (!want) return -1
  return rules.findIndex((rule) => rule.source.trim().slice(0, 120) === want)
}

export function HardRegexSettings({
  focusRule,
  onDirtyChange,
}: {
  /** Rule source picked from today's hits; scrolled to and highlighted. */
  focusRule: string | null
  onDirtyChange: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(jevInterceptQueryOptions())
  const apiKeys = useQuery(apiKeysQueryOptions())
  const guards = useQuery(refusalGuardsQueryOptions())
  const [draft, setDraft] = useServerDraft(q.data, draftOf, draftDiffers)
  const listRef = useRef<HTMLUListElement>(null)
  const [pendingAction, setPendingAction] = useState<{
    title: string
    desc: string
    confirmText: string
    run: () => void
  } | null>(null)

  const focusIndex =
    draft && focusRule ? ruleIndexOf(draft.rules, focusRule) : -1
  useEffect(() => {
    if (focusIndex < 0) return
    listRef.current
      ?.querySelector(`[data-rule='${focusIndex}']`)
      ?.scrollIntoView({ block: 'center' })
  }, [focusIndex, focusRule])

  const saved = q.data ? draftOf(q.data) : null
  const dirty = !!draft && !!saved && draftDiffers(draft, saved)
  useEffect(() => onDirtyChange(dirty), [dirty, onDirtyChange])

  const save = useMutation({
    mutationFn: () => {
      if (!draft) throw new Error('没有可保存的配置')
      const body: Record<string, unknown> = {
        hard_regex_enabled: draft.hard_regex_enabled,
        openai_platform_enabled: draft.openai_platform_enabled,
        google_platform_enabled: draft.google_platform_enabled,
        expand_base64: draft.expand_base64,
        strip_reminders: draft.strip_reminders,
        patterns: linesOf(draft.patterns),
        bypass_api_key_id: draft.bypass_api_key_id,
      }
      const builtin = q.data?.builtin_rules || []
      const current = draft.rules.filter((rule) => rule.source.trim())
      if (q.data?.rules_customized || ruleKey(current) !== ruleKey(builtin)) {
        // null resets to the shipped list so later builtin updates still apply.
        body.rules = ruleKey(current) === ruleKey(builtin) ? null : current
      }
      return api<JevInterceptConfig>('/api/panel/jev-intercept', {
        method: 'PUT',
        body: JSON.stringify(body),
      })
    },
    onSuccess: (data) => {
      toast.success('已保存硬正则关')
      setDraft(draftOf(data))
      qc.setQueryData(jevInterceptQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  if (q.error) {
    return (
      <p className='p-4 text-sm text-destructive' role='alert'>
        {(q.error as Error).message}
      </p>
    )
  }
  if (!draft) {
    return (
      <div className='h-40 animate-pulse bg-muted/40 motion-reduce:animate-none' />
    )
  }

  const setRule = (index: number, next: Partial<PolicyRule>) =>
    setDraft({
      ...draft,
      rules: draft.rules.map((rule, i) =>
        i === index ? { ...rule, ...next } : rule
      ),
    })
  const enabledCount = draft.rules.filter((r) => r.enabled !== false).length
  const sessionBlockLabel = formatDurationMinutes(
    guards.data?.risk_audit?.session_block_minutes
  )

  return (
    <div className='space-y-8 p-4'>
      <Group title='何时拦截'>
        <ToggleList>
          <ToggleItem
            label='硬正则'
            desc={`命中后直接拒绝、不再转发上游。普通规则仅拒绝本次请求（400），色情规则强制封禁，思考泄露仅封会话 ${sessionBlockLabel}。`}
          >
            <Switch
              checked={draft.hard_regex_enabled}
              onCheckedChange={(v) =>
                setDraft({ ...draft, hard_regex_enabled: v })
              }
            />
          </ToggleItem>
          <ToggleItem
            label='OpenAI 平台'
            desc='默认仅 Anthropic Claude 进关卡；没设账号范围时，GPT 与 Google Gemini 默认不过关卡。设了范围后，只有命中的平台和套餐进关卡'
          >
            <Switch
              checked={draft.openai_platform_enabled}
              onCheckedChange={(v) =>
                setDraft({ ...draft, openai_platform_enabled: v })
              }
            />
          </ToggleItem>
          <ToggleItem
            label='Google 平台'
            desc='没设账号范围时，Google / Gemini 默认不过拦截关卡；开启后或账号范围命中 google:* 时才进入硬正则、蒸馏与 JEV 关卡'
          >
            <Switch
              checked={draft.google_platform_enabled}
              onCheckedChange={(v) =>
                setDraft({ ...draft, google_platform_enabled: v })
              }
            />
          </ToggleItem>
          <ToggleItem label='展开 base64' desc='长文本还原后再扫'>
            <Switch
              checked={draft.expand_base64}
              onCheckedChange={(v) => setDraft({ ...draft, expand_base64: v })}
            />
          </ToggleItem>
          <ToggleItem
            label='去掉 reminder'
            desc='提醒块不参与判断，决策模型同样适用'
          >
            <Switch
              checked={draft.strip_reminders}
              onCheckedChange={(v) =>
                setDraft({ ...draft, strip_reminders: v })
              }
            />
          </ToggleItem>
          <ToggleItem
            label='distill 类别'
            desc='跟随「蒸馏」关的总开关，OpenAI 平台模型不扫'
          >
            <span className='text-xs text-muted-foreground'>由蒸馏关控制</span>
          </ToggleItem>
        </ToggleList>
      </Group>

      <Group
        title='单个 API Key 豁免'
        hint='所选 Key 只跳过硬正则、蒸馏与 JEV。Refusal Guard、封禁和强制检查仍会执行。'
      >
        <div className='flex flex-wrap items-center gap-3'>
          <Select
            value={draft.bypass_api_key_id || 'none'}
            onValueChange={(value) =>
              setDraft({
                ...draft,
                bypass_api_key_id: value === 'none' ? '' : value,
              })
            }
          >
            <SelectTrigger aria-label='JEV 豁免 API Key' className='min-w-64'>
              <SelectValue placeholder='不豁免任何 Key' />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value='none'>不豁免任何 Key</SelectItem>
              {(apiKeys.data?.keys || []).map((key) => (
                <SelectItem key={key.id} value={key.id}>
                  {key.name || key.key_prefix || key.id}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          {draft.bypass_api_key_id ? (
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='cursor-pointer'
              onClick={() => setDraft({ ...draft, bypass_api_key_id: '' })}
            >
              清除豁免
            </Button>
          ) : null}
          {apiKeys.error ? (
            <span className='text-xs text-destructive' role='alert'>
              {(apiKeys.error as Error).message}
            </span>
          ) : null}
        </div>
      </Group>

      <Group
        title='规则'
        hint={`${enabledCount} / ${draft.rules.length} 条启用。误伤多的规则先停用，再改窄。`}
        action={
          <div className='flex gap-2'>
            <Button
              type='button'
              size='sm'
              variant='outline'
              className='cursor-pointer'
              onClick={() =>
                setDraft({
                  ...draft,
                  rules: [
                    ...draft.rules,
                    { category: 'custom', source: '', enabled: true },
                  ],
                })
              }
            >
              <Plus aria-hidden='true' />
              添加规则
            </Button>
            <Button
              type='button'
              size='sm'
              variant='destructive-outline'
              className='cursor-pointer'
              onClick={() =>
                setPendingAction({
                  title: '恢复内置硬正则规则？',
                  desc: '将用出厂内置规则列表替换当前规则草稿，自定义修改将被覆盖。',
                  confirmText: '恢复内置规则',
                  run: () =>
                    setDraft({ ...draft, rules: q.data?.builtin_rules || [] }),
                })
              }
            >
              <RotateCcw aria-hidden='true' />
              恢复内置规则
            </Button>
          </div>
        }
      >
        <ul
          ref={listRef}
          className='max-h-[28rem] divide-y overflow-y-auto rounded-xl border'
        >
          {draft.rules.map((rule, index) => (
            <li
              key={index}
              data-rule={index}
              className={cn(
                'flex flex-wrap items-center gap-2 px-3 py-2 transition-colors duration-500 sm:flex-nowrap',
                index === focusIndex && 'bg-[var(--status-caution-bg)]',
                rule.enabled === false && 'text-muted-foreground'
              )}
            >
              <Switch
                checked={rule.enabled !== false}
                onCheckedChange={(enabled) => setRule(index, { enabled })}
                aria-label={`启用第 ${index + 1} 条规则`}
              />
              <select
                aria-label={`第 ${index + 1} 条规则类别`}
                className='h-8 shrink-0 rounded-md border bg-background px-2 text-xs'
                value={rule.category || 'custom'}
                onChange={(e) => setRule(index, { category: e.target.value })}
              >
                {Object.entries(RULE_LABELS).map(([id, label]) => (
                  <option key={id} value={id}>
                    {label}
                  </option>
                ))}
              </select>
              <Input
                aria-label={`第 ${index + 1} 条规则正则`}
                className='h-8 min-w-40 flex-1 font-mono text-xs'
                value={rule.source}
                onChange={(e) => setRule(index, { source: e.target.value })}
              />
              <Button
                type='button'
                size='sm'
                variant='destructive-outline'
                className='shrink-0 cursor-pointer'
                aria-label={`删除第 ${index + 1} 条规则`}
                onClick={() =>
                  setPendingAction({
                    title: `删除第 ${index + 1} 条硬正则规则？`,
                    desc: rule.source
                      ? `确认删除规则「${rule.source}」？点击底部保存后生效。`
                      : '确认删除这条规则？点击底部保存后生效。',
                    confirmText: '删除规则',
                    run: () =>
                      setDraft({
                        ...draft,
                        rules: draft.rules.filter((_, i) => i !== index),
                      }),
                  })
                }
              >
                <Trash2Icon />
                删除规则
              </Button>
            </li>
          ))}
          {draft.rules.length ? null : (
            <li className='px-3 py-6 text-sm text-muted-foreground'>
              没有规则。点「恢复内置」拿回出厂列表。
            </li>
          )}
        </ul>
      </Group>

      <Group title='附加正则' hint='一行一条，按「自定义」类别处理。'>
        <Textarea
          aria-label='附加正则'
          rows={5}
          className='font-mono text-xs'
          value={draft.patterns}
          onChange={(e) => setDraft({ ...draft, patterns: e.target.value })}
          placeholder='一行一条'
        />
      </Group>

      {dirty ? (
        <SaveBar
          saving={save.isPending}
          onSave={() => save.mutate()}
          onDiscard={() => q.data && setDraft(draftOf(q.data))}
        />
      ) : null}
      <ConfirmDialog
        open={pendingAction !== null}
        onOpenChange={(open) => {
          if (!open) setPendingAction(null)
        }}
        title={pendingAction?.title || ''}
        desc={pendingAction?.desc || ''}
        confirmText={pendingAction?.confirmText || '确认'}
        cancelBtnText='取消'
        destructive
        isLoading={save.isPending}
        handleConfirm={() => {
          pendingAction?.run()
          setPendingAction(null)
        }}
      />
    </div>
  )
}
