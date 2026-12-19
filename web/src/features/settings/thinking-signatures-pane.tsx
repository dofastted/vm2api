import { ShieldCheck, Signature } from 'lucide-react'
import { cn } from '@/lib/utils'
import { Switch } from '@/components/ui/switch'
import { SettingRow } from '@/components/setting-row'
import { PaneSection } from './scheduler-controls'

const policies = [
  {
    key: 'preserve_thinking_signatures',
    label: '保留 Anthropic 思考签名',
    field: 'signature',
    protocol: 'Anthropic',
  },
  {
    key: 'craggemini_preserve_thought_signatures',
    label: '保留 Google 思考签名',
    field: 'thoughtSignature',
    protocol: 'Google',
  },
] as const

function SignatureStatusPill({
  present,
  label,
}: {
  present: boolean
  label: string
}) {
  return (
    <span
      className={cn(
        'inline-flex items-center rounded-md px-2 py-0.5 text-[11px] font-medium whitespace-nowrap',
        present
          ? 'bg-emerald-500/15 text-emerald-700 dark:text-emerald-300'
          : 'bg-muted text-muted-foreground'
      )}
    >
      {label}
    </span>
  )
}

export function ThinkingSignaturesPane({
  compat,
  failover = {},
  onChange,
  onFailoverChange,
}: {
  compat: Record<string, unknown>
  failover?: Record<string, unknown>
  onChange: (next: Record<string, unknown>) => void
  onFailoverChange?: (patch: Record<string, unknown>) => void
}) {
  const anthropicKeep = compat.preserve_thinking_signatures === true
  const googleKeep = compat.craggemini_preserve_thought_signatures === true
  const repairEnabled = failover.signature_repair === true

  const previewRows = [
    { protocol: 'Anthropic', field: 'signature', keep: anthropicKeep },
    { protocol: 'Google', field: 'thoughtSignature', keep: googleKeep },
  ] as const

  return (
    <div className='space-y-6'>
      <PaneSection
        icon={Signature}
        title='入站与切槽思考签名'
        desc='默认关闭：入站和切槽时剥离历史签名；开启后原样保留。模型返回的新签名始终保留。'
      >
        {policies.map(({ key, label }) => {
          const enabled = compat[key] === true
          return (
            <SettingRow
              key={key}
              label={label}
              desc={
                enabled
                  ? '已开启：入站与切槽均保留历史签名'
                  : '已关闭：入站与切槽均剥离历史签名'
              }
            >
              <Switch
                aria-label={label}
                checked={enabled}
                onCheckedChange={(next) => onChange({ ...compat, [key]: next })}
              />
            </SettingRow>
          )
        })}

        <div
          data-testid='thinking-signature-live-preview'
          className='space-y-3 rounded-lg border bg-muted/30 p-3'
        >
          <div className='flex flex-wrap items-center justify-between gap-2'>
            <p className='text-xs font-medium'>
              实时示范：当前设置下思考签名是否存在
            </p>
            <span className='text-[11px] text-muted-foreground'>
              切换上方开关即时预览
            </span>
          </div>

          <div className='overflow-x-auto'>
            <table className='w-full text-left text-xs'>
              <caption className='sr-only'>
                当前设置下各协议思考签名状态示范
              </caption>
              <thead>
                <tr className='border-b text-[11px] text-muted-foreground'>
                  <th scope='col' className='pr-3 pb-1.5 font-medium'>
                    协议
                  </th>
                  <th scope='col' className='pr-3 pb-1.5 font-medium'>
                    第 2 轮入站
                  </th>
                  <th scope='col' className='pr-3 pb-1.5 font-medium'>
                    切槽重试
                  </th>
                  <th scope='col' className='pb-1.5 font-medium'>
                    模型回传
                  </th>
                </tr>
              </thead>
              <tbody className='divide-y'>
                {previewRows.map(({ protocol, field, keep }) => (
                  <tr key={protocol}>
                    <td className='py-2 pr-3 font-medium whitespace-nowrap'>
                      {protocol}
                      <span className='ml-1.5 font-mono text-[11px] font-normal text-muted-foreground'>
                        {field}
                      </span>
                    </td>
                    <td className='py-2 pr-3'>
                      <SignatureStatusPill
                        present={keep}
                        label={keep ? '有签名' : '无（已剥离）'}
                      />
                    </td>
                    <td className='py-2 pr-3'>
                      <SignatureStatusPill
                        present={keep}
                        label={keep ? '有签名' : '无（已剥离）'}
                      />
                    </td>
                    <td className='py-2'>
                      <SignatureStatusPill present label='始终有签名' />
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>

          <div
            aria-live='polite'
            className='space-y-1 border-t pt-2 text-[11px] leading-5 text-muted-foreground'
          >
            <p>
              示范（多轮对话第 2 轮带入上轮签名）：发给上游时 Anthropic{' '}
              <span className='font-medium text-foreground'>
                {anthropicKeep ? '保留原 signature' : '已移除 signature'}
              </span>
              ，Google{' '}
              <span className='font-medium text-foreground'>
                {googleKeep
                  ? '保留原 thoughtSignature'
                  : '已移除 thoughtSignature'}
              </span>
              ；上游新生成的签名始终原样回传给客户端。
            </p>
            {repairEnabled ? (
              <p>
                已开启自动修复：若上游因历史签名报
                400，会自动清理异常思考历史并重试 1 次。
              </p>
            ) : null}
          </div>
        </div>
      </PaneSection>

      <PaneSection
        icon={ShieldCheck}
        title='异常修复'
        desc='签名报错自动补救。'
      >
        <SettingRow
          label='思考签名自动修复'
          desc='上游因签名报 400 时，自动清理异常思考历史并重试 1 次（默认关闭）。'
        >
          <Switch
            id='failover-signature-repair'
            aria-label='思考签名自动修复'
            checked={repairEnabled}
            onCheckedChange={(enabled) =>
              onFailoverChange?.({ signature_repair: enabled })
            }
          />
        </SettingRow>
      </PaneSection>
    </div>
  )
}
