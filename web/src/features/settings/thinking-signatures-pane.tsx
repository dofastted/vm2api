import { ShieldCheck, Signature } from 'lucide-react'
import { Switch } from '@/components/ui/switch'
import { SettingRow } from '@/components/setting-row'
import {
  cragDropForeignThinkingFromCompat,
  cragDropForeignThinkingToCompat,
} from './protocol-authority'
import { ChipGroup, PaneSection } from './scheduler-controls'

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
  failover = {},
  onChange,
  onFailoverChange,
}: {
  compat: Record<string, unknown>
  failover?: Record<string, unknown>
  onChange: (next: Record<string, unknown>) => void
  onFailoverChange?: (patch: Record<string, unknown>) => void
}) {
  const dropForeignMode = cragDropForeignThinkingFromCompat(compat)
  return (
    <div className='space-y-6'>
      <PaneSection
        icon={Signature}
        title='入站与切槽思考签名'
        desc='默认关闭：首次入站和切槽时都剥离历史思考签名；开启后跨槽保留原签名。上游模型回传给客户端的新签名始终原样保留。保存后从下一次请求起生效。'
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
      </PaneSection>

      <PaneSection
        icon={ShieldCheck}
        title='签名修复与旧版兼容'
        desc='统一管理思考签名 400 自动修复以及旧版 Node CRAG 外来 thinking 过滤策略。'
      >
        <SettingRow
          label='思考签名自动修复'
          desc='当历史消息中的 thinking 签名损坏或跨账号不兼容导致上游返回 400 时，自动清理异常思考历史并重试一次；默认关闭。'
        >
          <Switch
            id='failover-signature-repair'
            aria-label='思考签名自动修复'
            checked={failover.signature_repair === true}
            onCheckedChange={(enabled) =>
              onFailoverChange?.({ signature_repair: enabled })
            }
          />
        </SettingRow>
        <SettingRow
          label='旧版 Node：CRAG 丢弃外来 thinking'
          desc={
            dropForeignMode === 'all'
              ? '全部：不是本账号签发的块都丢（含签名无记录的）。签名记录不完整时（清库、记录开始前的老会话）会误丢本账号 thinking 并让提示缓存失效。'
              : dropForeignMode === 'foreign_only'
                ? '仅他账号：只丢明确记在别账号名下的块；签名无记录的保留，切换实例后不必先撞一次签名 400。'
                : '关：旧版 Node 不按账号过滤；Rust 网关以上方两个开关为准。'
          }
        >
          <ChipGroup
            label='旧版 Node：CRAG 丢弃外来 thinking'
            value={dropForeignMode}
            options={[
              ['off', '关'],
              ['foreign_only', '仅他账号'],
              ['all', '全部'],
            ]}
            onChange={(mode) =>
              onChange({
                ...compat,
                crag_drop_foreign_thinking: cragDropForeignThinkingToCompat(
                  mode as 'off' | 'foreign_only' | 'all'
                ),
              })
            }
          />
        </SettingRow>
      </PaneSection>
    </div>
  )
}
