import { useQuery } from '@tanstack/react-query'
import type { PersonaPreset } from '@/types/panel-routing'
import { personaPresetLabel } from '@/lib/persona-template'
import { outboundProfileQueryOptions } from './queries'

/** 只读：按已保存的设置，实际发给 Anthropic 的版本和请求头。 */
export function OutboundReference() {
  const query = useQuery(outboundProfileQueryOptions())
  const profile = query.data?.profile
  if (query.error && !profile) {
    return (
      <p role='alert' className='set-error'>
        没有读到：{query.error.message}
      </p>
    )
  }
  if (!profile) return <p className='set-hint'>正在读取…</p>
  const rows: [string, string][] = [
    ['提示词档', personaPresetLabel(profile.preset as PersonaPreset)],
    ['Claude Code 版本', profile.cli_version],
    ['User-Agent', profile.user_agent],
    ['入口标识', profile.cc_entrypoint],
    [`${profile.beta_sample_model} 的 beta 请求头`, profile.anthropic_beta],
  ]
  return (
    <dl className='set-facts'>
      {rows.map(([label, value]) => (
        <div key={label}>
          <dt>{label}</dt>
          <dd>{value}</dd>
        </div>
      ))}
    </dl>
  )
}
