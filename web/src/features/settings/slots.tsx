import { Suspense, lazy, useId, useState, type ReactNode } from 'react'
import { ChevronDown } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Button } from '@/components/ui/button'
import { extraPaths, type SlotRow } from './registry'
import { useSettings } from './settings-context'

const RedactionRules = lazy(() =>
  import('./rule-slots').then((m) => ({ default: m.RedactionRules }))
)
const SanitizerRules = lazy(() =>
  import('./rule-slots').then((m) => ({ default: m.SanitizerRules }))
)
const ForeignSessionPools = lazy(() =>
  import('./foreign-session-pools').then((m) => ({
    default: m.ForeignSessionPools,
  }))
)
const ThinkingSignaturePool = lazy(() =>
  import('./thinking-signature-pool').then((m) => ({
    default: m.ThinkingSignaturePool,
  }))
)
const ModelPicker = lazy(() =>
  import('./pick-slots').then((m) => ({ default: m.ModelPicker }))
)
const UsageAccounts = lazy(() =>
  import('./pick-slots').then((m) => ({ default: m.UsageAccounts }))
)
const ThinkingSignatureAccounts = lazy(() =>
  import('./pick-slots').then((m) => ({
    default: m.ThinkingSignatureAccounts,
  }))
)
const QuotaAccounts = lazy(() =>
  import('./pick-slots').then((m) => ({ default: m.QuotaAccounts }))
)
const OutboundReference = lazy(() =>
  import('./outbound-reference').then((m) => ({
    default: m.OutboundReference,
  }))
)
const ClientReleasesReference = lazy(() =>
  import('./client-releases-reference').then((m) => ({
    default: m.ClientReleasesReference,
  }))
)
const TelemetryInstances = lazy(() =>
  import('./telemetry-instances').then((m) => ({
    default: m.TelemetryInstances,
  }))
)
const ForwardAccounts = lazy(() =>
  import('./google-ai-plan-section').then((m) => ({
    default: m.ForwardAccounts,
  }))
)
const ForwardEndpoints = lazy(() =>
  import('./google-ai-plan-section').then((m) => ({
    default: m.ForwardEndpoints,
  }))
)
const NotifyDetails = lazy(() =>
  import('./notify-details').then((m) => ({ default: m.NotifyDetails }))
)
const BackupRecords = lazy(() =>
  import('./backup-records').then((m) => ({ default: m.BackupRecords }))
)
const AboutPane = lazy(() =>
  import('./about-pane').then((m) => ({ default: m.AboutPane }))
)

function SlotContent({ row, disabled }: { row: SlotRow; disabled: boolean }) {
  switch (row.slot) {
    case 'redaction-rules':
      return <RedactionRules path={row.path} disabled={disabled} />
    case 'brand-rules':
    case 'waf-rules':
      return (
        <SanitizerRules kind={row.slot} path={row.path} disabled={disabled} />
      )
    case 'foreign-session-pools':
      return <ForeignSessionPools />
    case 'thinking-signatures':
      return <ThinkingSignaturePool path={row.path} disabled={disabled} />
    case 'thinking-signature-accounts':
      return <ThinkingSignatureAccounts path={row.path} disabled={disabled} />
    case 'probe-models':
    case 'cache-models':
      return <ModelPicker path={row.path} disabled={disabled} />
    case 'usage-accounts':
      return <UsageAccounts path={row.path} disabled={disabled} />
    case 'quota-accounts':
      return <QuotaAccounts />
    case 'outbound-profile':
      return <OutboundReference />
    case 'client-releases':
      return <ClientReleasesReference />
    case 'telemetry-instances':
      return <TelemetryInstances />
    case 'forward-accounts':
      return <ForwardAccounts />
    case 'forward-endpoints':
      return <ForwardEndpoints />
    case 'notify-channels':
      return <NotifyDetails />
    case 'backup-records':
      return <BackupRecords />
    case 'about':
      return <AboutPane />
  }
}

export function SlotLoading() {
  return (
    <p role='status' className='set-hint'>
      正在读取…
    </p>
  )
}

/** 值就是一份名单的几种，按钮旁直接说有多少。 */
const LISTS: Partial<Record<SlotRow['slot'], { edit: string; unit: string }>> =
  {
    'redaction-rules': { edit: '编辑', unit: '条' },
    'brand-rules': { edit: '编辑', unit: '条' },
    'waf-rules': { edit: '编辑', unit: '条' },
    'thinking-signatures': { edit: '管理', unit: '条' },
    'thinking-signature-accounts': { edit: '选择', unit: '个' },
    'probe-models': { edit: '选择', unit: '个' },
    'cache-models': { edit: '选择', unit: '个' },
    'usage-accounts': { edit: '选择', unit: '个' },
  }

export function SettingSlot({
  row,
  disabled,
  text,
}: {
  row: SlotRow
  disabled: boolean
  text: ReactNode
}) {
  const store = useSettings()
  const [open, setOpen] = useState(false)
  const bodyId = useId()
  const list = LISTS[row.slot]
  const content = (
    <Suspense fallback={<SlotLoading />}>
      <SlotContent row={row} disabled={disabled} />
    </Suspense>
  )
  if (!list && !row.action) return content

  const value = store.value(row.path)
  const count = Array.isArray(value) ? value.length : 0
  // 「探测全部模型」打开时，名单不起作用。
  const everything =
    row.slot === 'probe-models' &&
    store.value(row.path.replace(/models$/, 'all_models')) === true
  let summary: ReactNode = null
  if (list) {
    summary = everything
      ? '全部模型'
      : count
        ? `${count} ${list.unit}`
        : (row.all ?? (list.unit === '条' ? '还没有规则' : '未选择'))
  } else if (row.slot === 'notify-channels') {
    const paths = extraPaths(store.scope)
    const changed = Object.keys(store.draft[store.scope] ?? {}).filter((path) =>
      paths.has(path)
    ).length
    summary = changed ? <span className='set-tag'>未保存 {changed}</span> : null
  }
  return (
    <div className='set-slot'>
      <div
        className='set-row'
        data-off={disabled || undefined}
        data-changed={store.isChanged(row.path) || undefined}
      >
        {text}
        <div className='set-control'>
          {list && !Array.isArray(value) ? (
            <span className='set-unread'>没有读到</span>
          ) : (
            <>
              {summary ? <span className='set-summary'>{summary}</span> : null}
              <Button
                type='button'
                variant='outline'
                aria-expanded={open}
                aria-controls={bodyId}
                onClick={() => setOpen(!open)}
              >
                {open ? '收起' : (list?.edit ?? row.action)}
                <span className='sr-only'>{row.label}</span>
                <ChevronDown
                  aria-hidden
                  className={cn('set-chevron', open && 'rotate-180')}
                />
              </Button>
            </>
          )}
        </div>
      </div>
      <div id={bodyId} hidden={!open} className='set-slot-body'>
        {open ? content : null}
      </div>
    </div>
  )
}
