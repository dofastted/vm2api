import { useQuery } from '@tanstack/react-query'
import {
  type ClaudeTranslationConfig,
  isClaudeTranslation,
} from '@/types/panel-plugins'
import { translationModeLabels } from './claude-translation-modes'
import { pluginDetailQueryOptions } from './queries'

function ruleText(config: ClaudeTranslationConfig, vmId: string): string {
  const rule = config.account_rules[vmId]
  if (rule) return rule === 'off' ? '不翻译' : translationModeLabels[rule]
  return config.rule_fallback === 'off'
    ? '未单独设置，不翻译'
    : `未单独设置，沿用全局方向（${translationModeLabels[config.mode]}）`
}

/** Account rules belong to the slot, so they outlive the account that is signed in to it. */
export function SlotTranslationNotice({ vmId }: { vmId: string }) {
  const { data } = useQuery(pluginDetailQueryOptions('claude-translation'))
  if (
    !isClaudeTranslation(data) ||
    !data.enabled ||
    data.config.rule_scope !== 'account'
  ) {
    return null
  }
  return (
    <p
      role='note'
      className='mb-3 rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-sm'
    >
      本槽翻译规则：{ruleText(data.config, vmId)}
      。规则跟随槽位，更换账号后不会自动改变，请到「插件 → Claude
      语言转换」核对。
    </p>
  )
}
