import { Signature } from 'lucide-react'
import { Switch } from '@/components/ui/switch'
import { SettingRow } from '@/components/setting-row'
import { PaneSection } from './scheduler-controls'

const policies = [
  {
    key: 'preserve_thinking_signatures',
    label: '保留 Anthropic 思考签名',
    desc: '适用于 Claude 账号和 Anthropic API 直连。关闭时移除历史中的签名思考块和 redacted_thinking。',
  },
  {
    key: 'craggemini_preserve_thought_signatures',
    label: '保留 Google 思考签名',
    desc: '适用于 Google 账号清洗链路。关闭时移除历史中的 thoughtSignature，不影响 API Key 直连或 Google AI Plan。',
  },
] as const

export function ThinkingSignaturesPane({
  compat,
  onChange,
}: {
  compat: Record<string, unknown>
  onChange: (next: Record<string, unknown>) => void
}) {
  return (
    <PaneSection
      icon={Signature}
      title='思考签名'
      desc='默认关闭：入站和切槽时都剥离历史签名。开启后，即使切换账号也保留原签名。保存后从下一次请求起生效。'
    >
      {policies.map(({ key, label, desc }) => (
        <SettingRow key={key} label={label} desc={desc}>
          <Switch
            aria-label={label}
            checked={compat[key] === true}
            onCheckedChange={(enabled) =>
              onChange({ ...compat, [key]: enabled })
            }
          />
        </SettingRow>
      ))}
      <p className='pt-3 text-xs leading-5 text-muted-foreground'>
        不改变模型新返回的签名。若在「账号池 →
        重试与切号」开启思考签名自动修复，Anthropic 返回签名错误 400
        时会剥离签名重试一次。
      </p>
    </PaneSection>
  )
}
