import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import type { JevInterceptConfig, JevScopeOption } from '@/types/panel-routing'
import { ChevronDown } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { cn } from '@/lib/utils'
import { useServerDraft } from '@/hooks/use-server-draft'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@/components/ui/collapsible'
import { Textarea } from '@/components/ui/textarea'
import { ConfirmDialog } from '@/components/confirm-dialog'
import { SaveBar } from '@/features/settings/save-bar'
import {
  COARSE_TARGET_CLASS,
  Group,
  linesOf,
  LoadError,
  LoadingPulse,
  ResetButton,
} from './blocks'
import {
  type AccountScope,
  defaultScopeCopy,
  scopeConfigured,
  scopeMatches,
} from './model'
import { jevInterceptQueryOptions } from './queries'

type Draft = {
  account_platform_plans: string[]
  account_ids: string
}

function draftOf(data: JevInterceptConfig): Draft {
  return {
    account_platform_plans: data.account_platform_plans || [],
    account_ids: (data.account_ids || []).join('\n'),
  }
}

function scopeOf(draft: Draft): AccountScope {
  return {
    account_platform_plans: draft.account_platform_plans,
    account_ids: linesOf(draft.account_ids),
  }
}

function sameScope(left: AccountScope, right: AccountScope) {
  return (
    [...left.account_platform_plans].sort().join('\n') ===
      [...right.account_platform_plans].sort().join('\n') &&
    [...left.account_ids].sort().join('\n') ===
      [...right.account_ids].sort().join('\n')
  )
}

function scopeDiffers(left: Draft, right: Draft) {
  return !sameScope(scopeOf(left), scopeOf(right))
}

function Chip({
  option,
  active,
  onToggle,
}: {
  option: JevScopeOption
  active: boolean
  onToggle: () => void
}) {
  return (
    <button
      type='button'
      aria-pressed={active}
      onClick={onToggle}
      className={cn(
        'flex min-h-6 cursor-pointer items-baseline gap-1.5 rounded-lg border px-3 py-1.5 text-xs transition-colors duration-150 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none',
        COARSE_TARGET_CLASS,
        active
          ? 'border-select-border bg-select-surface text-foreground'
          : 'border-border bg-card text-muted-foreground hover:border-select-border/60 hover:text-foreground'
      )}
    >
      <span>{option.label}</span>
      <span className='tabular-nums opacity-60'>{option.count}</span>
    </button>
  )
}

/**
 * 风控的账号范围，独立于当前关卡。按平台+套餐收窄，可收起。
 * 全空 = 默认检查 Anthropic 和 Google 账号（以平台开关为准）。指定账号和勾选是并集。
 */
export function AccountScopeSettings({
  onDirtyChange,
}: {
  onDirtyChange: (dirty: boolean) => void
}) {
  const qc = useQueryClient()
  const q = useQuery(jevInterceptQueryOptions())
  const [draft, setDraft] = useServerDraft(q.data, draftOf, scopeDiffers)
  const [open, setOpen] = useState(false)
  const [clearConfirmOpen, setClearConfirmOpen] = useState(false)

  const saved = q.data ? draftOf(q.data) : null
  const current = draft ? scopeOf(draft) : null
  const dirty = !!current && !!saved && !sameScope(current, scopeOf(saved))
  useEffect(() => onDirtyChange(dirty), [dirty, onDirtyChange])

  const save = useMutation({
    mutationFn: () => {
      if (!draft) throw new Error('没有可保存的配置')
      return api<JevInterceptConfig>('/api/panel/jev-intercept', {
        method: 'PUT',
        body: JSON.stringify({
          account_platform_plans: draft.account_platform_plans,
          account_ids: linesOf(draft.account_ids),
          account_types: [],
          account_plan_types: [],
        }),
      })
    },
    onSuccess: (data) => {
      toast.success('已保存账号范围')
      setDraft(draftOf(data))
      qc.setQueryData(jevInterceptQueryOptions().queryKey, data)
    },
    onError: (error: Error) => toast.error(error.message),
  })

  if (q.error) return <LoadError error={q.error} />
  if (!draft || !current) return <LoadingPulse className='h-12 rounded-xl' />

  const inventory = q.data?.account_scope
  const accounts = inventory?.accounts || []
  const total = inventory?.accounts_total ?? accounts.length
  const options = inventory?.account_platform_plan_options || []
  const configured = scopeConfigured(current)
  const effective = {
    ...current,
    openai_platform_enabled: q.data?.openai_platform_enabled,
    google_platform_enabled: q.data?.google_platform_enabled,
  }
  const matched = scopeMatches(effective, accounts)
  const selectedLabels = options
    .filter((option) => draft.account_platform_plans.includes(option.id))
    .map((option) => option.label)
  const named = linesOf(draft.account_ids).length
  const summary = configured
    ? [
        selectedLabels.join('、') || (named ? '指定账号' : '未选'),
        named ? `另指定 ${named}` : '',
        `命中 ${matched.length}/${total}`,
      ]
        .filter(Boolean)
        .join(' · ')
    : `${defaultScopeCopy(effective)} · 命中 ${matched.length}/${total}`
  const shown = open || dirty

  const toggle = (id: string) =>
    setDraft({
      ...draft,
      account_platform_plans: draft.account_platform_plans.includes(id)
        ? draft.account_platform_plans.filter((item) => item !== id)
        : [...draft.account_platform_plans, id],
    })

  return (
    <Collapsible
      open={shown}
      onOpenChange={(next) => {
        if (!next && dirty) return
        setOpen(next)
      }}
      className='rounded-xl border bg-card'
    >
      <CollapsibleTrigger className='flex w-full cursor-pointer items-center justify-between gap-3 px-4 py-3 text-left transition-colors duration-200 hover:bg-muted/40 focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none'>
        <span className='shrink-0 text-sm font-semibold'>账号范围</span>
        <span className='flex min-w-0 items-center gap-2 text-xs text-muted-foreground'>
          <span className='truncate'>{summary}</span>
          <ChevronDown
            className={cn(
              'size-4 shrink-0 transition-transform duration-200',
              shown && 'rotate-180'
            )}
            aria-hidden='true'
          />
        </span>
      </CollapsibleTrigger>
      <CollapsibleContent className='space-y-6 border-t px-4 py-4'>
        <p className='text-xs leading-5 text-muted-foreground'>
          选定账号后才判断范围，对全部风控生效：封禁、拒答缓存、硬规则、限速、重复请求和
          JEV。都不选时默认检查 Anthropic（Claude）和 Google 账号，OpenAI、Google
          看各自的平台开关，第三方 API
          渠道不检查；勾选套餐（或「全部」）或指定账号后仅命中的账号生效，两者取并集。范围外的账号不拦截，也不写入风控记录。
        </p>

        <Group
          title='平台 · 套餐'
          hint='数字是当前槽位数。同一套餐的不同写法合成一档，例如 Team 和 Business Premium 都是 Business。'
          action={
            draft.account_platform_plans.length ? (
              <ResetButton
                label='清空套餐选择'
                className='text-xs'
                onClick={() => setClearConfirmOpen(true)}
              />
            ) : undefined
          }
        >
          {options.length ? (
            <div className='flex flex-wrap gap-2'>
              {options.map((option) => (
                <Chip
                  key={option.id}
                  option={option}
                  active={draft.account_platform_plans.includes(option.id)}
                  onToggle={() => toggle(option.id)}
                />
              ))}
            </div>
          ) : (
            <p className='text-xs text-muted-foreground'>还没有槽位。</p>
          )}
        </Group>

        <Group
          title='指定账号'
          hint='一行一个：槽位 id、账号 id、邮箱或名称，不区分大小写。第三方 API 渠道只能在这里指定。'
        >
          <Textarea
            aria-label='指定账号'
            rows={3}
            className='font-mono text-xs'
            placeholder={'vm-02\nuser@example.com'}
            value={draft.account_ids}
            onChange={(event) =>
              setDraft({ ...draft, account_ids: event.target.value })
            }
          />
        </Group>

        <div className='space-y-1 text-xs leading-5'>
          <p className='font-medium'>
            {configured
              ? `当前范围命中 ${matched.length} / ${total} 个槽位`
              : `${defaultScopeCopy(effective)}（${matched.length} / ${total} 个槽位）`}
          </p>
          {configured && !matched.length ? (
            <p className='text-[var(--status-caution)]'>
              没有槽位命中，等于所有请求都不检查。请重选。
            </p>
          ) : null}
        </div>

        {dirty ? (
          <SaveBar
            saving={save.isPending}
            onSave={() => save.mutate()}
            onDiscard={() => q.data && setDraft(draftOf(q.data))}
          />
        ) : null}
      </CollapsibleContent>
      <ConfirmDialog
        open={clearConfirmOpen}
        onOpenChange={setClearConfirmOpen}
        title='清空所有套餐选择？'
        desc='将取消当前勾选的平台与套餐范围（保存后生效）。'
        confirmText='清空套餐选择'
        cancelBtnText='取消'
        destructive
        isLoading={false}
        handleConfirm={() => {
          setDraft({ ...draft, account_platform_plans: [] })
          setClearConfirmOpen(false)
        }}
      />
    </Collapsible>
  )
}
