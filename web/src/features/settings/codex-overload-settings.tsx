import { Link } from '@tanstack/react-router'
import type { CodexOverloadConfig } from '@/types/panel-routing'
import { TimerReset } from 'lucide-react'
import { Badge } from '@/components/ui/badge'
import { Label } from '@/components/ui/label'
import { Switch } from '@/components/ui/switch'
import {
  FAILOVER_DEFAULTS,
  normalizeCodexOverload,
  retryAccountLimits,
} from './routing-draft'
import { PaneSection, StepperSetting } from './scheduler-controls'

const BREAKER_TITLE = '账号低权重自动熔断'

type Props = {
  failover: Record<string, unknown>
  onFailoverChange: (patch: { codex_overload: CodexOverloadConfig }) => void
  saving?: boolean
  pending?: boolean
}

export function CodexOverloadSettings({
  failover,
  onFailoverChange,
  saving,
  pending,
}: Props) {
  const value = normalizeCodexOverload(failover.codex_overload)
  const defaults = FAILOVER_DEFAULTS.codex_overload
  const update = (patch: Partial<CodexOverloadConfig>) =>
    onFailoverChange({
      codex_overload: normalizeCodexOverload({ ...value, ...patch }),
    })
  const initial = value.cooldown_sec
  const maximum = value.max_cooldown_sec
  const { accountCap, switches } = retryAccountLimits(failover)
  return (
    <PaneSection
      icon={TimerReset}
      title={BREAKER_TITLE}
      desc='即使池里还有大量可用账号，粘性会话也可能反复命中频繁过载的低权重账号，导致报错率升高。开启后，上游一旦明确返回过载，同一模型的后续请求就会暂时跳过该账号。'
      aside={
        <div className='flex flex-wrap items-center gap-2'>
          {pending && <Badge variant='secondary'>待保存</Badge>}
          <Switch
            id='codex-overload-enabled'
            aria-label={BREAKER_TITLE}
            checked={value.enabled}
            disabled={saving}
            onCheckedChange={(enabled) => update({ enabled })}
          />
        </div>
      }
    >
      {value.enabled && (
        <fieldset disabled={saving} className='min-w-0 space-y-4'>
          <StepperSetting
            id='codex-overload-cooldown'
            label={value.backoff_enabled ? '首次冷却时长' : '固定冷却时长'}
            value={initial}
            min={1}
            max={3600}
            fallback={defaults.cooldown_sec}
            unit='秒'
            onChange={(seconds) =>
              update({ cooldown_sec: Math.round(seconds) })
            }
          />
          <div className='flex items-center justify-between gap-4'>
            <Label htmlFor='codex-overload-backoff'>连续过载时延长冷却</Label>
            <Switch
              id='codex-overload-backoff'
              checked={value.backoff_enabled}
              onCheckedChange={(backoff_enabled) => update({ backoff_enabled })}
            />
          </div>
          {value.backoff_enabled && (
            <StepperSetting
              id='codex-overload-maximum'
              label='冷却上限'
              desc={
                maximum === initial
                  ? '当前上限等于首次时长，每次冷却时间相同。'
                  : `若仍过载，下次冷却 ${Math.min(initial * 2, maximum)} 秒，之后逐级延长至 ${maximum} 秒。`
              }
              value={maximum}
              min={initial}
              max={3600}
              fallback={Math.max(defaults.max_cooldown_sec, initial)}
              unit='秒'
              onChange={(seconds) =>
                update({ max_cooldown_sec: Math.round(seconds) })
              }
            />
          )}
          <p className='text-xs leading-5 text-muted-foreground'>
            冷却结束后先放行一个请求，成功后恢复正常调度。
          </p>
        </fieldset>
      )}
      <p className='text-xs leading-5 text-muted-foreground'>
        各池共用重试上限，每个请求最多使用 {accountCap} 个账号、切号 {switches}{' '}
        次。在
        <Link
          to='/settings/$tab'
          params={{ tab: 'pool' }}
          className='text-primary hover:underline'
        >
          「账号池 → 重试与切号」
        </Link>
        中调整。
      </p>
    </PaneSection>
  )
}
