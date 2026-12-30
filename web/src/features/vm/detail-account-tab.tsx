import { useState, type ComponentProps } from 'react'
import type {
  CredentialLifecycleAggregate,
  CredentialLifecycleSummary,
  Vm,
} from '@/types/panel-vm'
import {
  type CredType,
  authSchemeLabel,
  authSchemeOf,
  credTypeLabel,
} from '@/lib/cred-type'
import { extraUsageText } from '@/lib/fable-status'
import { fmtExpiresAt, fmtNum, pct } from '@/lib/format'
import { resolveSubscriptionExpiry } from '@/lib/subscription-expiry'
import { cn } from '@/lib/utils'
import {
  isCodexVm,
  isRemoteVm,
  REMOTE_UNSUPPORTED_TEXT,
  slotRawEmail,
  vmHasAccount,
} from '@/lib/vm-kind'
import { claudeTier, credExpiry } from '@/lib/vm-status'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { TabsContent } from '@/components/ui/tabs'
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from '@/components/ui/tooltip'
import { StatusMark } from '@/components/status-mark'
import { supplierOfSlot } from '@/features/afo/types'
import { SlotTranslationNotice } from '@/features/plugins/slot-translation-notice'
import { AllowedModelsCard } from '@/features/vm/allowed-models-card'
import { AuthSchemeEditor } from '@/features/vm/auth-scheme-editor'
import { CodexCredentialPanel } from '@/features/vm/codex-credential-panel'
import { ConvertOauthToSetupButton } from '@/features/vm/convert-oauth-button'
import { CredentialEditorButton } from '@/features/vm/credential-editor'
import { CredentialLifecyclePanel } from '@/features/vm/credential-lifecycle-panel'
import { CredentialPanel } from '@/features/vm/credential-panel'
import { Field, Meter } from '@/features/vm/detail-section-primitives'
import type { VmTodayCounts } from '@/features/vm/detail-today'
import { OfficialCcCard } from '@/features/vm/official-cc-card'
import { OpenaiPlanBadge } from '@/features/vm/openai-plan-badge'
import {
  latestProbe,
  probeOutcome,
  probeSourceLabel,
  type ProbeCheck,
} from '@/features/vm/probe-status'
import { SubscriptionExpiryDialog } from '@/features/vm/subscription-expiry-dialog'
import { VmPackageButton } from '@/features/vm/vm-package-dialog'
import { useVmPerms } from '@/features/vm/vm-perms'

type VmAccountTabProps = {
  id: string
  vm: Vm
  acc: Record<string, unknown>
  active?: boolean
  credType: CredType
  officialCc: boolean
  tierKey: string
  todayReadCache: number
  todayWriteCache: number
  todayHit: number | null
  today: VmTodayCounts
  lifecycle?: CredentialLifecycleSummary | null
  aggregate?: CredentialLifecycleAggregate | null
  history?: CredentialLifecycleSummary[]
  canRefresh: boolean
  refreshBlocked: string
  busy: (path: string) => boolean
  onNeedProxy: () => void
  onAction: (path: string, body?: unknown) => void
  onCredentialCommitted: NonNullable<
    ComponentProps<typeof CredentialPanel>['onCommitted']
  >
}

export function VmAccountTab(props: VmAccountTabProps) {
  const {
    id,
    vm,
    acc,
    active = true,
    credType,
    officialCc,
    todayReadCache,
    todayWriteCache,
    todayHit,
    today,
    canRefresh,
    refreshBlocked,
    busy,
    onNeedProxy,
    onAction,
    onCredentialCommitted,
  } = props
  const perms = useVmPerms()
  const now = useNow(60_000)
  const [subDialogOpen, setSubDialogOpen] = useState(false)
  const subExpiry = resolveSubscriptionExpiry(vm, now)
  const blocked = vm.can_import_credential === false
  const gpt = isCodexVm(vm)
  const remote = isRemoteVm(vm)
  const probe = latestProbe(
    acc.last_probe_check as ProbeCheck | undefined,
    vm.last_probe_check,
    acc.last_probe as ProbeCheck | undefined,
    vm.last_probe
  )
  const verifiedSub = vm.plan_hidden ? null : vm.verified_subscription
  const rateLimitTier = vm.plan_hidden
    ? null
    : verifiedSub?.rate_limit_tier || vm.rate_limit_tier || null
  const seatTier = verifiedSub?.seat_tier || null
  const orgRole = verifiedSub?.organization_role || null
  const supplier = supplierOfSlot(vm)
  const supplierLabel =
    supplier?.supplier_name?.trim() || supplier?.supplier_id?.trim() || null
  const ownerId =
    perms.admin && typeof vm.owner_user_id === 'string'
      ? vm.owner_user_id.trim()
      : ''
  const noteText = typeof vm.note === 'string' ? vm.note.trim() : ''
  const refreshError =
    typeof vm.refresh_error === 'string' ? vm.refresh_error.trim() : ''

  return (
    // forceMount：授权链接等面板状态跨 tab 保活——生成授权链接后可自由切到
    // 「桌面」tab 完成浏览器登录，切回来链接与回调输入不丢
    <TabsContent
      value='account'
      forceMount
      className='space-y-3 pt-3 data-[state=inactive]:hidden'
    >
      <div
        className={cn(
          'grid gap-3',
          perms.credential &&
            'xl:grid-cols-[minmax(0,1.15fr)_minmax(20rem,0.85fr)]'
        )}
      >
        {perms.credential ? (
          <Card className='min-w-0'>
            <CardHeader className='pb-2'>
              <CardTitle className='text-sm'>导入凭证</CardTitle>
            </CardHeader>
            <CardContent className='pt-0'>
              {perms.admin && !gpt ? <SlotTranslationNotice vmId={id} /> : null}
              {blocked ? (
                <div className='min-w-0 space-y-3'>
                  <p className='text-sm text-muted-foreground'>
                    该槽需要已绑定且健康的 SOCKS5 才能换票。
                  </p>
                  {perms.admin ? (
                    <Button size='sm' onClick={onNeedProxy}>
                      去绑定代理
                    </Button>
                  ) : null}
                </div>
              ) : gpt ? (
                <CodexCredentialPanel
                  vm={vm}
                  onCommitted={onCredentialCommitted}
                />
              ) : (
                <CredentialPanel
                  vm={vm}
                  onCommitted={onCredentialCommitted}
                  showConvert={false}
                />
              )}
            </CardContent>
          </Card>
        ) : null}

        <div className='min-w-0 space-y-3'>
          <Card>
            <CardHeader className='pb-2'>
              <CardTitle className='text-sm'>账号</CardTitle>
            </CardHeader>
            <CardContent className='divide-y pt-0'>
              <Field label='类型' compact>
                {credType === 'none' ? '—' : credTypeLabel(credType)}
              </Field>
              <Field label='状态' compact>
                <StatusMark tone={credExpiry(vm)} variant='pill' />
              </Field>
              {claudeTier(vm).key !== 'none' ? (
                <Field label='套餐' compact>
                  {gpt ? (
                    <OpenaiPlanBadge vm={vm} />
                  ) : (
                    <StatusMark tone={claudeTier(vm)} variant='pill' />
                  )}
                </Field>
              ) : null}
              {rateLimitTier ? (
                <Field label='速率档位' compact>
                  <span className='font-mono text-xs'>{rateLimitTier}</span>
                </Field>
              ) : null}
              {seatTier ? (
                <Field label='席位档位' compact>
                  <span className='font-mono text-xs'>{seatTier}</span>
                </Field>
              ) : null}
              {orgRole ? (
                <Field label='组织角色' compact>
                  <span className='font-mono text-xs'>{orgRole}</span>
                </Field>
              ) : null}
              <Field label='订阅到期' compact>
                <div className='flex flex-wrap items-center gap-1.5'>
                  <span
                    className={cn(
                      subExpiry?.tone === 'bad' &&
                        'text-[color:var(--status-bad)]',
                      subExpiry?.tone === 'warn' &&
                        'text-[color:var(--status-warn)]',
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
                    <Button
                      type='button'
                      size='sm'
                      variant='ghost'
                      className='h-6 px-1.5 text-xs text-primary'
                      onClick={() => setSubDialogOpen(true)}
                    >
                      {subExpiry ? '修改' : '设置'}
                    </Button>
                  ) : null}
                </div>
              </Field>
              {credType === 'apikey' ? (
                <Field label='Key' compact>
                  {vm.has_token ? '已写入' : '—'}
                </Field>
              ) : (
                <>
                  <Field label='Access' compact>
                    {vmHasAccount(vm) ? '已绑定' : '—'}
                  </Field>
                  <Field label='Refresh' compact>
                    {vm.has_refresh || vm.siwc ? '已绑定' : '—'}
                  </Field>
                  <Field label='过期' compact>
                    {fmtExpiresAt(vm.siwc ? vm.siwc.expires_at : vm.expires_at)}
                  </Field>
                  {vm.refreshed_at ? (
                    <Field label='最近刷新' compact>
                      <span className='font-mono text-xs'>
                        {fmtExpiresAt(vm.refreshed_at)}
                      </span>
                    </Field>
                  ) : null}
                  {refreshError ? (
                    <Field label='刷新错误' compact>
                      <span className='text-xs break-all text-[color:var(--status-bad)]'>
                        {refreshError}
                        {vm.refresh_error_at
                          ? ` (${fmtExpiresAt(vm.refresh_error_at)})`
                          : ''}
                      </span>
                    </Field>
                  ) : null}
                </>
              )}
              {gpt ? null : (
                <Field label='上游认证' compact>
                  <div className='flex items-center gap-1'>
                    <span>{authSchemeLabel(authSchemeOf(vm))}</span>
                    {vm.auth_scheme ? null : (
                      <span className='text-xs text-muted-foreground'>
                        默认
                      </span>
                    )}
                    <AuthSchemeEditor vm={vm} />
                  </div>
                </Field>
              )}
              {gpt ? null : (
                <Field label='邮箱' compact>
                  <span className='text-sm break-all'>
                    {slotRawEmail(vm) || '—'}
                  </span>
                </Field>
              )}
              <Field label={gpt ? 'ChatGPT 账号' : 'UUID'} compact>
                {gpt ? (
                  // 详情面管理员审阅用：完整邮箱，不做脱敏
                  <span className='text-sm break-all'>
                    {slotRawEmail(vm) ||
                      String(vm.account_uuid || acc.account_id || '—')}
                  </span>
                ) : (
                  <span className='font-mono text-xs'>
                    {String(vm.account_uuid || acc.account_id || '—')}
                  </span>
                )}
              </Field>
              <Field label='Org' compact>
                <span className='font-mono text-xs'>
                  {String(vm.org_uuid || '—')}
                </span>
              </Field>
              {gpt ? null : (
                <Field label='来源' compact>
                  {String(vm.oauth_source || '—')}
                </Field>
              )}
              {!gpt &&
              credType !== 'none' &&
              credType !== 'apikey' &&
              vm.oauth_registration ? (
                <Field label='注册方式' compact>
                  {vm.oauth_registration === 'console' ? 'Console' : 'OAuth'}
                </Field>
              ) : null}
              {supplierLabel ? (
                <Field label='供应商' compact>
                  <span className='text-xs'>
                    {supplierLabel}
                    {supplier?.supplier_tier
                      ? ` · ${supplier.supplier_tier}`
                      : ''}
                  </span>
                </Field>
              ) : null}
              {ownerId ? (
                <Field label='归属用户' compact>
                  <span className='font-mono text-xs break-all'>{ownerId}</span>
                </Field>
              ) : null}
              {noteText ? (
                <Field label='备注' compact>
                  <span className='text-xs break-words'>{noteText}</span>
                </Field>
              ) : null}
              <div className='flex flex-wrap items-center gap-2 pt-2'>
                {gpt ? null : (
                  <ConvertOauthToSetupButton
                    vm={vm}
                    onCommitted={onCredentialCommitted}
                  />
                )}
                {gpt ? null : <CredentialEditorButton vmId={id} />}
                <VmPackageButton vmId={id} />
                {perms.credential && !vm.siwc ? (
                  <Tooltip>
                    <TooltipTrigger asChild>
                      <span>
                        <Button
                          size='sm'
                          variant='outline'
                          disabled={!canRefresh}
                          loading={busy('/oauth/refresh')}
                          onClick={() => onAction('/oauth/refresh', {})}
                        >
                          刷新凭证
                        </Button>
                      </span>
                    </TooltipTrigger>
                    {refreshBlocked ? (
                      <TooltipContent>{refreshBlocked}</TooltipContent>
                    ) : null}
                  </Tooltip>
                ) : null}
              </div>
            </CardContent>
          </Card>

          <div className='grid grid-cols-1 gap-3 sm:grid-cols-2'>
            <Card className='min-w-0'>
              <CardHeader className='pb-2'>
                <CardTitle className='text-sm'>探测</CardTitle>
              </CardHeader>
              <CardContent className='divide-y pt-0'>
                <Field label='时间' compact>
                  <span className='font-mono text-xs'>
                    {probe.at || probe.probed_at
                      ? fmtExpiresAt(probe.at || probe.probed_at)
                      : '未探测'}
                  </span>
                </Field>
                <Field label='来源' compact>
                  {probeSourceLabel(
                    probe.source ||
                      String(acc.probe_source ?? vm.probe_source ?? '')
                  )}
                </Field>
                <Field label='结果' compact>
                  {probeOutcome(probe)}
                </Field>
                {probe.via === 'passive-headers' ? (
                  <Field label='采样时间' compact>
                    {probe.data_at ? fmtExpiresAt(probe.data_at) : '未知'}
                  </Field>
                ) : null}
                {gpt ? null : (
                  <Field label='超额' compact>
                    {extraUsageText(acc.extra_usage ?? vm.extra_usage)}
                  </Field>
                )}
              </CardContent>
            </Card>
            <Card className='min-w-0'>
              <CardHeader className='pb-2'>
                <CardTitle className='text-sm'>今日</CardTitle>
              </CardHeader>
              <CardContent className='space-y-2 pt-0'>
                <div className='grid min-w-0 grid-cols-3 gap-2 text-center'>
                  <div className='min-w-0'>
                    <div className='text-[11px] text-muted-foreground'>
                      请求
                    </div>
                    <div className='truncate text-sm font-semibold tabular-nums'>
                      {fmtNum(today.requests)}
                    </div>
                  </div>
                  <div className='min-w-0'>
                    <div className='text-[11px] text-muted-foreground'>入</div>
                    <div className='truncate text-sm font-semibold tabular-nums'>
                      {fmtNum(today.input)}
                    </div>
                  </div>
                  <div className='min-w-0'>
                    <div className='text-[11px] text-muted-foreground'>出</div>
                    <div className='truncate text-sm font-semibold tabular-nums'>
                      {fmtNum(today.output)}
                    </div>
                  </div>
                </div>
                <Meter
                  label='缓存命中'
                  value={todayHit ?? 0}
                  kind='remain'
                  hint={`${fmtNum(todayReadCache)} 读 / ${fmtNum(todayWriteCache)} 写`}
                />
                {gpt ? null : (
                  <Meter
                    label='7 天 Sonnet'
                    value={pct(
                      acc.utilization_7d_sonnet ?? vm.utilization_7d_sonnet
                    )}
                  />
                )}
              </CardContent>
            </Card>
          </div>
        </div>
      </div>

      <CredentialLifecyclePanel
        lifecycle={props.lifecycle ?? vm.credential_lifecycle}
        aggregate={props.aggregate ?? vm.credential_aggregate}
        history={props.history ?? vm.credential_history}
        compact
      />

      {gpt || !perms.admin ? null : officialCc ? (
        <OfficialCcCard
          vmId={id}
          enabled={active}
          blockedReason={remote ? REMOTE_UNSUPPORTED_TEXT : ''}
        />
      ) : credType !== 'none' ? (
        <p className='text-xs text-muted-foreground'>
          官方 Claude Code 初装仅支持完整 OAuth 凭证，当前槽为{' '}
          {credTypeLabel(credType)}。
        </p>
      ) : null}

      <AllowedModelsCard vm={vm} enabled={active} />
      {perms.admin ? (
        <SubscriptionExpiryDialog
          vm={vm}
          open={subDialogOpen}
          onOpenChange={setSubDialogOpen}
        />
      ) : null}
    </TabsContent>
  )
}
