import { useEffect, useMemo, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from '@tanstack/react-router'
import { Copy, ExternalLink } from 'lucide-react'
import { toast } from 'sonner'
import { api } from '@/lib/api'
import { copyText } from '@/lib/clipboard'
import {
  geminiAccountErrorText,
  geminiAuthorizationLabel,
  geminiEligibilityNotice,
  geminiInferenceErrorAction,
  geminiInferenceLabel,
  geminiInferenceErrorLabel,
  geminiModelAvailability,
  geminiUnschedulableLabel,
  isGeminiQuotaUnprobeable,
  safeGoogleAppealUrl,
  safeGoogleValidationUrl,
} from '@/lib/gemini-account-status'
import { geminiPlanLabel } from '@/lib/gemini-plan'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Progress } from '@/components/ui/progress'
import { WsTerminal } from '@/components/ws-terminal-lazy'
import {
  buildNodePoolsIndex,
  NodePoolBadges,
} from '@/features/pools/node-pool-badges'
import { WeightTierBadge } from '@/features/pools/pool-badges'
import { schedulerPoolsQueryOptions } from '@/features/pools/queries'
import { GeminiMaintenanceLink } from '@/features/settings/gemini-maintenance-link'
import { usersQueryOptions } from '@/features/users/queries'
import { AutoStopBadge } from '@/features/vm/auto-stop-badge'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import { geminiSlot } from '@/features/vm/gemini-slot'
import { SubscriptionExpiryDialog } from '@/features/vm/subscription-expiry-dialog'
import { resolveOwnerUsername } from '@/features/vm/vm-owner'
import { useVmPerms } from '@/features/vm/vm-perms'
import { fmtClock, geminiSampleTime } from '@/features/vm/vm-stats-model'
import type { GeminiEnvironment } from './gemini-environments'
import { GeminiOnboardingNotice } from './gemini-onboarding'
import {
  GEMINI_ROOT as ROOT,
  geminiProxyOptionLabel,
  type GeminiProxy,
  syncGeminiEnvironment,
  useGeminiMutation,
  useGeminiWrite,
} from './gemini-operations'
import { localTime } from './gemini-startup-status'

type QuotaReading = {
  remaining_fraction: number | null
  reset_at: string | null
}

const CRAG_LICENSE_SANDBOX_CODES = new Set([
  'gemini_sandbox_apparmor_restricted',
  'gemini_sandbox_unavailable',
])

/** Host FD exhaustion (EMFILE/ENFILE) — not a seat/license binding problem. */
const CRAG_LICENSE_HOST_RESOURCE_CODES = new Set([
  'gemini_host_resource_exhausted',
])

export function cragLicenseSeatActionBlocked(code?: string | null) {
  if (!code) return false
  return (
    CRAG_LICENSE_SANDBOX_CODES.has(code) ||
    CRAG_LICENSE_HOST_RESOURCE_CODES.has(code)
  )
}

const ACCOUNT_LABELS = {
  ok: '已读取',
  partial: '部分数据未返回',
  error: '读取失败，可能显示上次成功的数据',
  reauth_required: '凭据已失效，可能显示上次成功的数据',
}

const percent = new Intl.NumberFormat(undefined, {
  style: 'percent',
  maximumFractionDigits: 2,
})

function QuotaRow({
  label,
  reading,
  badge,
  independent,
}: {
  label: string
  reading: QuotaReading
  independent?: number | null
  badge?: { text: string; tone: 'ok' | 'bad' | 'muted' } | null
}) {
  const fraction = reading.remaining_fraction
  const reset = Date.parse(reading.reset_at ?? '')
  const expired = reset > 0 && reset <= Date.now()
  const remaining =
    fraction != null && fraction >= 0 && fraction <= 1 && !expired
      ? fraction
      : null
  return (
    <li className='grid gap-x-4 gap-y-1 py-2.5 text-sm sm:grid-cols-[minmax(0,1fr)_auto]'>
      <span className='flex flex-wrap items-center gap-1.5 break-all'>
        <span>{label}</span>
        {independent !== undefined &&
        remaining != null &&
        (independent == null || independent > remaining) ? (
          <span className='text-xs text-muted-foreground'>
            {independent == null
              ? '单项未上报'
              : `单项剩余 ${percent.format(independent)}`}{' '}
            · 受共享额度限制
          </span>
        ) : null}
        {badge ? (
          <span
            className={cn(
              'rounded px-1.5 py-0.5 text-[11px] font-medium',
              badge.tone === 'bad'
                ? 'bg-destructive/15 text-destructive'
                : badge.tone === 'ok'
                  ? 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'
                  : 'bg-muted text-muted-foreground'
            )}
          >
            {badge.text}
          </span>
        ) : null}
      </span>
      <span className='tabular-nums'>
        {remaining === null
          ? '未提供比例'
          : `已用 ${percent.format(1 - remaining)} · 剩余 ${percent.format(remaining)}`}
      </span>
      <span className='text-xs text-muted-foreground'>
        {expired ? '已过期' : '重置'} {localTime(reading.reset_at)}
      </span>
      {remaining === null ? null : (
        <Progress
          aria-hidden='true'
          className='my-auto h-1.5'
          value={(1 - remaining) * 100}
        />
      )}
    </li>
  )
}

export function AntigravityUsage({
  environment,
  stale,
}: {
  environment: GeminiEnvironment
  stale: boolean
}) {
  const account = environment.account
  const isOAuth = environment.auth_method === 'oauth'
  const unknown = environment.quota_status?.snapshot_state === 'unknown'
  const unprobeable = isGeminiQuotaUnprobeable(environment)
  const groups =
    isOAuth && !unknown && !unprobeable
      ? (account?.quota_groups?.filter((group) => group.windows.length) ?? [])
      : []
  const now = Date.now()
  const availability = geminiModelAvailability(environment, now)
  const independent = new Map<string, number | null>()
  if (groups.length) {
    const readings = geminiModelAvailability(
      {
        ...environment,
        account: { ...account, quota_groups: [] },
      },
      now
    )
    for (const item of readings.models)
      independent.set(item.publicId, item.remainingFraction)
  }
  const count = (rows: typeof availability.models) =>
    rows.filter((item) => item.remainingFraction != null && !item.exhausted)
      .length
  const canReport =
    isOAuth &&
    !unknown &&
    !stale &&
    availability.models.some(
      (item) => item.remainingFraction != null || item.exhausted
    )
  return (
    <section className='space-y-3 border-b pb-4' aria-label='额度与使用分析'>
      <h3 className='text-base font-semibold'>
        {isOAuth ? 'Antigravity 额度与使用分析' : 'Gemini 使用分析'}
      </h3>
      {isOAuth ? (
        <>
          {stale && account ? (
            <p role='status' className='text-sm text-muted-foreground'>
              {account.state === 'error' || account.state === 'reauth_required'
                ? ACCOUNT_LABELS[account.state]
                : '额度快照已过期，显示上次成功的数据'}{' '}
              · 数据时间 {fmtClock(geminiSampleTime(environment))}
            </p>
          ) : null}
          {groups.length ? (
            <div className='space-y-3'>
              <p className='text-sm text-muted-foreground'>
                上游共享额度，同组模型不重复合计。
              </p>
              {groups.map((group) => (
                <div key={group.windows[0].id} className='space-y-1'>
                  <h4 className='text-sm font-medium break-words'>
                    {group.name}
                  </h4>
                  <ul className='divide-y border-y'>
                    {group.windows.map((window) => (
                      <QuotaRow
                        key={window.id}
                        label={window.period === '5h' ? '5 小时' : '每周'}
                        reading={window}
                      />
                    ))}
                  </ul>
                </div>
              ))}
            </div>
          ) : unprobeable ? (
            <p className='text-sm text-muted-foreground'>
              当前计划不支持前置额度探测，额度可用性按实际请求上游返回判定。
            </p>
          ) : (
            <p className='text-sm text-muted-foreground'>
              共享额度窗口未提供。
            </p>
          )}
          <p className='text-sm break-words'>
            <span className='text-muted-foreground'>
              AI Credits 余额（不等同于费用）：
            </span>
            {(!unknown &&
              account?.credits
                ?.map((credit) => `${credit.type}: ${credit.amount}`)
                .join('、')) ||
              '未提供'}
          </p>
        </>
      ) : (
        <p className='text-sm text-muted-foreground'>
          Gemini API Key 不提供 Antigravity 订阅额度。
        </p>
      )}
      {availability.total ? (
        <details open={!groups.length}>
          <summary className='cursor-pointer text-sm font-medium'>
            按模型查看（
            {canReport
              ? `可用 ${count(availability.models)}/${availability.total}`
              : `${availability.total} 个模型`}
            ）
          </summary>
          <p className='mt-1 text-xs text-muted-foreground'>
            分模型读数不与共享窗口叠加。
          </p>
          {availability.groups.map((group) => (
            <div key={group.provider}>
              <h4 className='mt-2 text-sm font-medium'>
                {group.label}（
                {canReport && group.models.some((item) => item.exhausted)
                  ? `${count(group.models)}/`
                  : ''}
                {group.models.length}）：
              </h4>
              <ul className='mt-1 divide-y border-y'>
                {group.models.map((item) => (
                  <QuotaRow
                    key={item.publicId}
                    label={item.publicId}
                    independent={independent.get(item.publicId)}
                    reading={{
                      remaining_fraction:
                        isOAuth && !unknown ? item.remainingFraction : null,
                      reset_at: isOAuth && !unknown ? item.resetAt : null,
                    }}
                    badge={
                      !canReport
                        ? null
                        : item.exhausted
                          ? { text: '已耗尽', tone: 'bad' }
                          : item.remainingFraction != null
                            ? { text: '可用', tone: 'ok' }
                            : { text: '未上报额度', tone: 'muted' }
                    }
                  />
                ))}
              </ul>
            </div>
          ))}
        </details>
      ) : (
        <p className='text-sm text-muted-foreground'>
          {environment.models_discovered ? '模型未提供' : '尚未拉取模型'}
        </p>
      )}
      <p className='text-xs text-muted-foreground'>
        {environment.billing_ready
          ? '本地逐回合用量已接入请求日志与计费统计；上方额度窗口仅反映上游订阅余量。'
          : '本地逐回合用量尚不可用；请求数、Token 和费用不从额度变化推算。'}
      </p>
      <CredentialLifecyclePanel
        lifecycle={environment.credential_lifecycle}
        aggregate={environment.credential_aggregate}
        history={environment.credential_history}
        compact
      />
    </section>
  )
}

export function GeminiBasicPrefs({
  detailsRef,
  environment,
  busy,
  onDirtyChange,
}: {
  environment: GeminiEnvironment
  busy: boolean
  detailsRef: React.RefObject<HTMLDetailsElement | null>
  onDirtyChange: (dirty: boolean) => void
}) {
  const client = useQueryClient()
  const users = useQuery(usersQueryOptions())
  const poolsQ = useQuery({
    ...schedulerPoolsQueryOptions(),
    retry: false,
  })
  const belongingPools = buildNodePoolsIndex(poolsQ.data).get(environment.id)
  // 轮询可更新未编辑的字段。已输入的值只在保存成功后交回库存接管。
  const [draft, setDraft] = useState<{
    name?: string
    concurrency?: string
    weight?: string
    level?: number | null
  }>({})
  const name = draft.name ?? environment.name ?? ''
  const concurrency =
    draft.concurrency ?? String(environment.max_concurrency ?? '')
  const weight = draft.weight ?? String(environment.weight ?? '')
  const manualLevel =
    draft.level !== undefined
      ? draft.level
      : environment.schedule_level_mode === 'manual'
        ? environment.schedule_level
        : null
  const levelMode = manualLevel == null ? 'auto' : 'manual'
  const level = manualLevel ?? 5

  const isApiKeyEnv = environment.auth_method === 'api_key'
  const dirty =
    name !== (environment.name ?? '') ||
    (isApiKeyEnv &&
      concurrency !== String(environment.max_concurrency ?? '')) ||
    weight !== String(environment.weight ?? '') ||
    manualLevel !==
      (environment.schedule_level_mode === 'manual'
        ? environment.schedule_level
        : null)
  useEffect(() => onDirtyChange(dirty), [dirty, onDirtyChange])
  const save = useGeminiMutation({
    write: '保存基础与调度配置',
    mutationFn: async () => {
      const payload: Record<string, unknown> = {
        name: name.trim(),
        schedule_level: levelMode === 'manual' ? level : null,
      }
      if (isApiKeyEnv && concurrency.trim() !== '') {
        const parsed = Number(concurrency.trim())
        if (!Number.isSafeInteger(parsed) || parsed < 1 || parsed > 64) {
          throw new Error('同时请求数上限必须为 1 到 64 的整数')
        }
        if (parsed !== environment.max_concurrency) {
          payload.max_concurrency = parsed
        }
      }
      if (weight.trim() === '') {
        if (environment.weight != null && environment.weight !== 10) {
          payload.weight = null
        }
      } else {
        const parsedWeight = Number(weight.trim())
        if (
          !Number.isSafeInteger(parsedWeight) ||
          parsedWeight < 1 ||
          parsedWeight > 100
        ) {
          throw new Error('同级权重必须为 1 到 100 的整数')
        }
        if (parsedWeight !== environment.weight) {
          payload.weight = parsedWeight
        }
      }
      const updated = await api<GeminiEnvironment>(
        `${ROOT}/environments/${encodeURIComponent(environment.id)}/prefs`,
        {
          method: 'PATCH',
          body: JSON.stringify(payload),
        }
      )
      await syncGeminiEnvironment(client, updated)
    },
    onSuccess: () => {
      setDraft({})
      toast.success('已保存基础与调度配置')
    },
    onError: (err: Error) => toast.error(err.message),
  })

  const ownerLabel = resolveOwnerUsername(
    environment.owner_user_id,
    users.data?.items
  )

  return (
    <details
      ref={detailsRef}
      className='rounded-lg border border-border/70 px-3.5 py-2.5'
    >
      <summary className='flex cursor-pointer flex-wrap items-center justify-between gap-2 text-sm font-medium'>
        <span>基础与调度配置</span>
        <span className='text-xs font-normal text-muted-foreground'>
          {environment.name} · {levelMode === 'manual' ? `P${level}` : '自动'} ·
          权重 {environment.weight ?? 10} · 属主 {ownerLabel}
        </span>
      </summary>
      <div className='mt-3 space-y-3 border-t pt-3' aria-label='基础与调度配置'>
        <div className='grid gap-3 sm:grid-cols-3'>
          <div className='space-y-1.5'>
            <Label htmlFor={`gemini-pref-name-${environment.id}`}>
              显示名称
            </Label>
            <Input
              id={`gemini-pref-name-${environment.id}`}
              maxLength={80}
              value={name}
              disabled={busy || save.isPending}
              onChange={(e) => setDraft({ ...draft, name: e.target.value })}
            />
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor={`gemini-pref-conc-${environment.id}`}>
              {isApiKeyEnv
                ? '同时请求数上限（1–64）'
                : '同时请求数上限（OAuth 固定）'}
            </Label>
            <Input
              id={`gemini-pref-conc-${environment.id}`}
              type='number'
              min={1}
              max={64}
              step={1}
              placeholder={isApiKeyEnv ? '默认（宿主配置）' : '1'}
              value={isApiKeyEnv ? concurrency : '1'}
              disabled={!isApiKeyEnv || busy || save.isPending}
              onChange={(e) =>
                setDraft({ ...draft, concurrency: e.target.value })
              }
            />
            {!isApiKeyEnv ? (
              <p className='text-[11px] text-muted-foreground'>
                OAuth / Antigravity 单账号固定 1 在途隔离；多并发仅 API Key 生效
              </p>
            ) : null}
          </div>
          <div className='space-y-1.5'>
            <Label htmlFor={`gemini-pref-weight-${environment.id}`}>
              同级权重（1–100）
            </Label>
            <Input
              id={`gemini-pref-weight-${environment.id}`}
              type='number'
              min={1}
              max={100}
              step={1}
              placeholder='默认（10）'
              value={weight}
              disabled={busy || save.isPending}
              onChange={(e) => setDraft({ ...draft, weight: e.target.value })}
            />
          </div>
        </div>
        <div className='space-y-1.5'>
          <div className='flex flex-wrap items-center justify-between gap-2 text-sm'>
            <span className='font-medium'>权重模式与权重等级（1–10）</span>
            <div className='flex flex-wrap items-center gap-1.5'>
              <WeightTierBadge
                tier={levelMode === 'manual' ? level : 5}
                mode={levelMode}
              />
              <span className='text-xs text-muted-foreground'>
                {levelMode === 'manual' ? `P${level} · manual` : 'P5 · auto'}
              </span>
            </div>
          </div>
          <div
            role='radiogroup'
            aria-label='Gemini 调度优先级'
            className='flex flex-wrap items-center gap-1'
          >
            <button
              type='button'
              role='radio'
              aria-checked={levelMode === 'auto'}
              disabled={busy || save.isPending}
              onClick={() => setDraft({ ...draft, level: null })}
              className={cn(
                'h-7 rounded-md border px-2 text-xs font-medium transition-colors',
                levelMode === 'auto'
                  ? 'border-primary bg-primary text-primary-foreground'
                  : 'border-border bg-background text-muted-foreground hover:bg-muted'
              )}
            >
              自动
            </button>
            {[1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map((n) => (
              <button
                key={n}
                type='button'
                role='radio'
                aria-checked={levelMode === 'manual' && level === n}
                disabled={busy || save.isPending}
                onClick={() => {
                  setDraft({ ...draft, level: n })
                }}
                className={cn(
                  'h-7 w-7 rounded-md border font-mono text-xs font-semibold tabular-nums transition-colors',
                  levelMode === 'manual' && level === n
                    ? 'border-primary bg-primary text-primary-foreground'
                    : 'border-border bg-background text-muted-foreground hover:bg-muted'
                )}
              >
                {n}
              </button>
            ))}
          </div>
        </div>
        <div className='flex flex-wrap items-center justify-between gap-2 text-xs'>
          <div className='flex flex-wrap items-center gap-1.5'>
            <span className='text-muted-foreground'>所属分组池：</span>
            {belongingPools?.length ? (
              <NodePoolBadges pools={belongingPools} maxVisible={4} />
            ) : (
              <span className='text-muted-foreground'>未加入分组池</span>
            )}
          </div>
          <Link
            to='/pools'
            className='text-primary underline underline-offset-4'
          >
            管理分组池 →
          </Link>
        </div>
        <div className='flex items-center gap-2'>
          <Button
            type='button'
            size='sm'
            disabled={busy || save.isPending}
            onClick={() => save.mutate(undefined)}
          >
            {save.isPending ? '保存中…' : '保存配置'}
          </Button>
        </div>
      </div>
    </details>
  )
}

export function EnvironmentData({
  environment,
  proxy,
  now,
}: {
  environment: GeminiEnvironment
  proxy?: GeminiProxy | null
  now?: number
}) {
  const account = environment.account
  const perms = useVmPerms()
  const beginWrite = useGeminiWrite()
  const [subDialogOpen, setSubDialogOpen] = useState(false)
  const expiryTrigger = useRef<HTMLButtonElement>(null)
  const envVm = useMemo(() => geminiSlot(environment), [environment])
  const subExpiry = resolveSubscriptionExpiry(envVm, now)
  return (
    <dl className='grid gap-2 text-sm sm:grid-cols-2 lg:grid-cols-3'>
      <div>
        <dt className='text-muted-foreground'>凭证</dt>
        <dd>{geminiAuthorizationLabel(environment)}</dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>绑定代理</dt>
        <dd>
          {proxy ? geminiProxyOptionLabel(proxy) : environment.proxy_id}
          {environment.proxy_ready === false ? ' · 不可用' : null}
        </dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>最近连通与推理</dt>
        <dd>{geminiInferenceLabel(environment)}</dd>
        {environment.last_inference ? (
          <dd className='text-xs [overflow-wrap:anywhere] text-muted-foreground'>
            {environment.last_inference.model} ·{' '}
            {localTime(
              environment.last_inference.finished_at ||
                environment.last_inference.started_at
            )}
            {environment.last_inference.state === 'failed'
              ? ` · ${geminiInferenceErrorLabel(
                  environment.last_inference.error_code,
                  environment.last_inference.upstream_reason
                )}`
              : ''}
          </dd>
        ) : null}
        {environment.last_inference?.state === 'failed' &&
        environment.last_inference.error_detail ? (
          <dd className='mt-1 rounded border border-destructive/20 bg-destructive/5 px-2 py-1 font-mono text-xs [overflow-wrap:anywhere] text-foreground/90'>
            {environment.last_inference.upstream_reason
              ? `${environment.last_inference.upstream_reason}: `
              : ''}
            {environment.last_inference.error_detail}
          </dd>
        ) : null}
        {environment.last_inference?.state === 'failed' &&
        geminiInferenceErrorAction(
          environment.last_inference.error_code,
          environment.last_inference.upstream_reason
        ) ? (
          <dd className='mt-0.5 text-xs text-muted-foreground'>
            {geminiInferenceErrorAction(
              environment.last_inference.error_code,
              environment.last_inference.upstream_reason
            )}
          </dd>
        ) : null}
      </div>
      {environment.auth_method === 'oauth' && environment.crag_license ? (
        <div>
          <dt className='text-muted-foreground'>CRAGGemini 授权名额</dt>
          <dd>
            {environment.crag_license.valid
              ? environment.crag_license.seat
                ? `已绑定授权名额 #${environment.crag_license.seat}`
                : '许可有效'
              : geminiInferenceErrorLabel(
                  environment.crag_license.code ?? 'license_required'
                )}
          </dd>
          {!environment.crag_license.valid &&
          geminiInferenceErrorAction(
            environment.crag_license.code ?? 'license_required'
          ) ? (
            <dd className='mt-0.5 text-xs text-muted-foreground'>
              {geminiInferenceErrorAction(
                environment.crag_license.code ?? 'license_required'
              )}
            </dd>
          ) : null}
        </div>
      ) : null}
      <div>
        <dt className='text-muted-foreground'>账号</dt>
        <dd className='break-all'>
          {account?.email || environment.email || '未提供'}
        </dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>项目 / 地区 / 订阅</dt>
        <dd>
          {account?.project_id || '—'} / {account?.region || '—'} /{' '}
          {geminiPlanLabel(account) || '—'}
        </dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>凭据有效期</dt>
        <dd>{localTime(account?.expires_at)}</dd>
      </div>
      <div>
        <dt className='text-muted-foreground'>订阅到期</dt>
        <dd className='flex flex-wrap items-center gap-1.5'>
          <span
            className={cn(
              subExpiry?.tone === 'bad' && 'text-[color:var(--status-bad)]',
              subExpiry?.tone === 'warn' && 'text-[color:var(--status-warn)]',
              subExpiry?.tone === 'caution' &&
                'text-[color:var(--status-caution)]',
              !subExpiry && 'text-muted-foreground'
            )}
            title={subExpiry?.title}
          >
            {subExpiry ? subExpiry.detailText : '—'}
          </span>
          {subExpiry ? (
            <span className='rounded bg-muted px-1 py-0.5 text-[10px] text-muted-foreground'>
              {subExpiry.source === 'manual' ? '手工' : '凭证'}
            </span>
          ) : null}
          {perms.admin ? (
            <>
              <Button
                type='button'
                size='sm'
                variant='ghost'
                ref={expiryTrigger}
                className='h-6 px-1.5 text-xs text-primary'
                onClick={() => setSubDialogOpen(true)}
              >
                {subExpiry ? '修改' : '设置'}
              </Button>
              <SubscriptionExpiryDialog
                vm={envVm}
                beginWrite={beginWrite}
                open={subDialogOpen}
                onOpenChange={setSubDialogOpen}
                returnFocusRef={expiryTrigger}
              />
            </>
          ) : null}
        </dd>
      </div>
      <div className='sm:col-span-2 lg:col-span-3'>
        <dt className='text-muted-foreground'>数据状态</dt>
        <dd>
          {account
            ? `${ACCOUNT_LABELS[account.state]} · 最近检查 ${localTime(account.checked_at)}`
            : '尚未读取'}
        </dd>
        {account &&
        (account.state === 'error' ||
          account.state === 'reauth_required' ||
          account.error_message ||
          account.error_code) ? (
          <dd className='mt-1 text-xs text-destructive'>
            {geminiAccountErrorText(account)}
          </dd>
        ) : null}
      </div>
      {environment.onboarding &&
      environment.onboarding.status !== 'completed' ? (
        <div className='sm:col-span-2 lg:col-span-3'>
          <GeminiOnboardingNotice environment={environment} />
        </div>
      ) : null}
      {(() => {
        const notice = geminiEligibilityNotice(
          account,
          environment.last_inference
        )
        const appeal =
          notice?.appealUrl ||
          safeGoogleAppealUrl(environment.appeal_url) ||
          safeGoogleAppealUrl(environment.unschedulable?.appeal_url) ||
          safeGoogleAppealUrl(
            environment.last_inference?.appeal_url ??
              environment.last_inference?.validation_url
          )
        const verify =
          notice?.validationUrl ||
          safeGoogleValidationUrl(environment.validation_url) ||
          safeGoogleValidationUrl(environment.unschedulable?.validation_url) ||
          safeGoogleValidationUrl(environment.last_inference?.validation_url)
        const href =
          notice?.appealUrl || notice?.validationUrl || appeal || verify
        const action = href === appeal ? '申诉' : '验证'
        return (
          <>
            {environment.unschedulable ? (
              <div className='space-y-1 rounded-md border border-destructive/40 bg-destructive/10 p-3 sm:col-span-2 lg:col-span-3'>
                <dt className='font-medium text-destructive'>
                  不可调度 ·{' '}
                  {geminiUnschedulableLabel(
                    environment.unschedulable.reason,
                    environment.unschedulable.detail
                  )}
                </dt>
                {environment.unschedulable.detail ? (
                  <dd className='text-xs text-muted-foreground'>
                    {environment.unschedulable.detail}
                  </dd>
                ) : null}
                <dd className='text-xs text-muted-foreground'>
                  触发时间：{localTime(environment.unschedulable.at)}
                </dd>
              </div>
            ) : null}
            {environment.auto_stop?.state === 'pending' ||
            environment.auto_stop?.state === 'completed' ? (
              <div className='sm:col-span-2 lg:col-span-3'>
                <AutoStopBadge
                  vmId={environment.id}
                  beginWrite={beginWrite}
                  isGemini
                  autoStop={environment.auto_stop}
                  canCancel={Boolean(perms.power || perms.admin)}
                />
              </div>
            ) : null}
            {notice ? (
              <div
                className={
                  notice.advisory
                    ? 'space-y-1.5 rounded-md border border-border bg-muted/40 p-3 sm:col-span-2 lg:col-span-3'
                    : 'space-y-1.5 rounded-md border border-amber-500/40 bg-amber-500/10 p-3 sm:col-span-2 lg:col-span-3'
                }
              >
                <dt
                  className={
                    notice.advisory
                      ? 'font-medium text-foreground'
                      : 'font-medium text-amber-700 dark:text-amber-300'
                  }
                >
                  {notice.advisory
                    ? notice.label
                    : `上游资格状态 · ${notice.label}`}
                </dt>
                <dd className='text-xs text-muted-foreground'>
                  {notice.action}
                </dd>
                {notice.detail ? (
                  <dd className='rounded border border-border/60 bg-background/60 px-2 py-1 font-mono text-xs [overflow-wrap:anywhere] text-foreground/90'>
                    {notice.detail}
                  </dd>
                ) : null}
              </div>
            ) : null}
            {href ? (
              <div className='sm:col-span-2 lg:col-span-3'>
                <dt className='sr-only'>Google 账号操作</dt>
                <dd className='flex flex-wrap items-center gap-2'>
                  <a
                    href={href}
                    target='_blank'
                    rel='noopener noreferrer'
                    className='inline-flex items-center gap-1 text-xs font-medium text-primary underline underline-offset-4'
                  >
                    打开 Google {action}页<ExternalLink className='size-3' />
                  </a>
                  <Button
                    variant='outline'
                    size='sm'
                    onClick={async () => {
                      if (await copyText(href))
                        toast.success(`已复制 Google ${action}链接`)
                      else toast.error('复制失败，请点击链接直接打开')
                    }}
                  >
                    <Copy className='size-3' />
                    复制{action}链接
                  </Button>
                </dd>
              </div>
            ) : null}
          </>
        )
      })()}
    </dl>
  )
}

export function GeminiTerminal({
  environmentId,
  busy,
}: {
  environmentId: string
  busy: boolean
}) {
  const [open, setOpen] = useState(false)
  const resource = `${ROOT}/environments/${encodeURIComponent(environmentId)}`
  const begin = useGeminiWrite()
  const terminalId = `gemini-terminal-${environmentId}`

  return (
    <div className='min-w-0 space-y-2 border-t pt-3'>
      <div className='flex flex-wrap items-center gap-x-3 gap-y-2'>
        <Button
          type='button'
          variant='outline'
          disabled={busy && !open}
          aria-expanded={open}
          aria-controls={open ? terminalId : undefined}
          onClick={() => setOpen((current) => !current)}
        >
          {open ? '关闭 Gemini 终端' : '启动 Gemini'}
        </Button>
        <p className='text-sm text-muted-foreground'>
          通过绑定代理以 Plan 模式运行 Antigravity CLI，不启用 API 推理。
        </p>
        <GeminiMaintenanceLink />
      </div>
      {open ? (
        <div
          id={terminalId}
          data-gemini-terminal=''
          role='region'
          aria-label='Gemini 终端'
          className='h-[min(420px,65dvh)]'
        >
          <WsTerminal
            beginWrite={begin}
            ticketPath={`${resource}/terminal-ticket`}
            socketPath={`${resource}/terminal/ws`}
          />
        </div>
      ) : null}
    </div>
  )
}
