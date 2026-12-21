import { useEffect, useState } from 'react'
import type { Vm, VmProxySnap } from '@/types/panel-vm'
import {
  TIMEZONE_SOURCE_LABELS,
  validTimezone,
  zoneNowLabel,
} from '@/lib/timezone'
import { useNow } from '@/hooks/use-now'
import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Field } from '@/features/vm/detail-section-primitives'
import { TimezonePicker } from '@/features/vm/timezone-picker'

type VmEnvironmentCardProps = {
  vm: Vm
  proxy: VmProxySnap
  saving: boolean
  onSave: (timezone: string) => void
  onFollowProxy: () => void
}

/**
 * 槽位环境设置。目前只有时区：kernel.json 的 timezone 热读，不必重启内核。
 * 容器进程环境变量 TZ 仍要换容器才变。
 */
export function VmEnvironmentCard({
  vm,
  proxy,
  saving,
  onSave,
  onFollowProxy,
}: VmEnvironmentCardProps) {
  const now = useNow()
  const current = String(vm.timezone || '')
  const [edit, setEdit] = useState<{ id: string; zone: string } | null>(null)
  const draft = edit && edit.id === vm.id ? edit.zone : current
  useEffect(() => {
    if (edit && (edit.id !== vm.id || edit.zone === current)) setEdit(null)
  }, [edit, vm.id, current])

  const proxyZone = validTimezone(proxy?.geo?.timezone)
  const geoText = [proxy?.geo?.country, proxy?.geo?.city]
    .filter(Boolean)
    .join(' · ')
  const dirty = draft.trim() !== current
  const valid = !!validTimezone(draft)

  return (
    <Card>
      <CardHeader className='pb-2'>
        <CardTitle className='text-sm'>环境</CardTitle>
      </CardHeader>
      <p className='px-6 pb-2 text-xs text-muted-foreground'>
        时区写入 kernel.json，kernel 热读，persona 的 Environment
        段随下一次请求生效。容器环境变量 TZ 要换容器才变。
      </p>
      <CardContent className='divide-y pt-0'>
        <Field label='当前时区'>
          {current ? (
            <span className='flex items-center gap-2 text-xs'>
              <span className='field-host'>{current}</span>
              <span className='text-muted-foreground'>
                {TIMEZONE_SOURCE_LABELS[String(vm.timezone_source || 'auto')] ||
                  '自动'}
              </span>
              <span className='field-metric text-muted-foreground'>
                {zoneNowLabel(current, now)}
              </span>
            </span>
          ) : (
            <span className='text-sm'>时区未配置</span>
          )}
        </Field>
        <Field label='代理出口'>
          <span className='text-xs text-muted-foreground'>
            {proxyZone
              ? `${proxyZone}${geoText ? ` · ${geoText}` : ''}`
              : !proxy
                ? '暂无代理出口信息'
                : proxy.geo
                  ? `代理出口时区不可用${geoText ? ` · ${geoText}` : ''}`
                  : '未检测（到代理池点「地理」）'}
          </span>
        </Field>
        <Field label='设置时区'>
          <div className='w-full max-w-[320px] space-y-2'>
            <TimezonePicker
              value={draft}
              onChange={(zone) => setEdit({ id: vm.id, zone })}
              disabled={saving}
            />
            <div className='flex flex-wrap gap-2'>
              <Button
                size='sm'
                disabled={saving || !dirty || !valid}
                loading={saving}
                onClick={() => onSave(draft.trim())}
              >
                保存
              </Button>
              <Button
                size='sm'
                variant='outline'
                disabled={saving || !proxyZone || proxyZone === current}
                title={
                  proxyZone
                    ? `改为 ${proxyZone}`
                    : !proxy
                      ? '暂无代理出口信息'
                      : proxy.geo
                        ? '代理出口时区不可用'
                        : '代理还没有地理位置，先在代理池检测'
                }
                onClick={() => {
                  setEdit(null)
                  onFollowProxy()
                }}
              >
                跟随代理时区
              </Button>
            </div>
            {dirty && !valid ? (
              <p className='text-xs text-[color:var(--status-bad)]'>
                不是有效的 IANA 时区
              </p>
            ) : null}
          </div>
        </Field>
      </CardContent>
    </Card>
  )
}
