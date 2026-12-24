import type { PersonaPreset } from '@/types/panel-routing'
import { FileText, Globe2 } from 'lucide-react'
import {
  isPresetEnvEnabled,
  isPresetEnvSent,
  isPresetSectionEnabled,
  presetFlagEnabled,
  setPresetFlag,
  setPresetSection,
  type PresetFlagField,
  type SectionId,
} from '@/lib/persona-template'
import { cn } from '@/lib/utils'
import { Switch } from '@/components/ui/switch'
import { promptBlockLabel } from './prompt-presentation'
import { ZeroInjectNotice } from './zero-inject-warning'

type Compat = Record<string, unknown>

const ENV_FLAGS: [string, PresetFlagField][] = [
  ['env_extra', 'model_env_extra_presets'],
  ['env_instructions', 'persona_env_instructions_presets'],
  ['env_timezone', 'persona_timezone_presets'],
  ['env_locale', 'persona_locale_presets'],
]

type Row = {
  id: string
  /** 开关位置。 */
  on: boolean
  /** 实际是否发送。 */
  sent: boolean
  effect: string
  disabled?: boolean
  onChange: (on: boolean) => void
}

function SwitchRow({ preset, row }: { preset: PersonaPreset; row: Row }) {
  const [label] = promptBlockLabel(row.id)
  const effectId = `prompt-effect-${preset}-${row.id}`
  return (
    <li className='flex items-start gap-2.5 py-3 transition-colors duration-150'>
      <span
        className={cn(
          'mt-1.5 size-2 shrink-0 rounded-full transition-colors duration-150',
          row.sent ? 'bg-primary' : 'bg-muted-foreground/30'
        )}
        aria-hidden
      />
      <div className='min-w-0 flex-1 space-y-0.5'>
        <div className='flex flex-wrap items-center gap-x-2 gap-y-0.5'>
          <span
            className={cn(
              'text-sm font-medium transition-colors duration-150',
              row.sent ? 'text-foreground' : 'text-muted-foreground'
            )}
          >
            {label}
          </span>
          {!row.sent ? (
            <span className='rounded bg-muted px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground'>
              不发送
            </span>
          ) : null}
        </div>
        <p
          id={effectId}
          className='text-xs leading-5 break-words text-muted-foreground'
        >
          {row.effect}
        </p>
      </div>
      <div className='flex shrink-0 items-center gap-1 pt-0.5'>
        <Switch
          aria-label={`加载${label}`}
          aria-describedby={effectId}
          checked={row.on}
          disabled={row.disabled ?? false}
          onCheckedChange={row.onChange}
        />
      </div>
    </li>
  )
}

/** 当前档里真正影响出站请求的开关。 */
export function PromptFields({
  preset,
  compat,
  server,
  previewVars,
  onCompatChange,
}: {
  preset: PersonaPreset
  compat: Compat
  server: Compat | undefined
  previewVars?: Record<string, string>
  onCompatChange: (next: Compat) => void
}) {
  if (preset === 'zero') return <ZeroInjectNotice />
  if (preset === 'custom') {
    return (
      <p className='text-sm leading-6 text-muted-foreground'>
        只发送调用方自己的 system，不带官方提示词。
      </p>
    )
  }

  const envOn = isPresetEnvEnabled(compat, preset)
  const envSent = isPresetEnvSent(compat, preset)
  const isFull4x = previewVars?.prompt_shape === 'full'
  const effect = (id: string, sent: boolean) =>
    `${sent ? '关闭将移除' : '不发送'}「${promptBlockLabel(id)[0]}」段`
  const section = (id: SectionId) => (on: boolean) =>
    onCompatChange(setPresetSection(compat, preset, id, on, server))

  const system: Row[] = (['harness', 'guidance'] as const).map((id) => {
    const on = isPresetSectionEnabled(compat, preset, id)
    let text = effect(id, on)
    if (isFull4x && id === 'guidance') {
      text = on
        ? '4.x 模型已内置于核心提示词整段，此开关仅对 5.5 / 5.x 模型生效'
        : '不发送「行为指引」段（4.x 模型已内置于核心提示词整段）'
    } else if (isFull4x && on) {
      text = '4.x 模型发送完整官方提示词（关闭将移除）'
    }
    return { id, on, sent: on, effect: text, onChange: section(id) }
  })

  const runtimeOn = isPresetSectionEnabled(compat, preset, 'env')
  const environment: Row[] = [
    {
      id: 'env',
      on: runtimeOn,
      sent: envSent,
      disabled: !envOn,
      effect:
        !runtimeOn && envSent
          ? '下面还有打开的子项，整个环境段照常发送'
          : effect('env', envSent),
      onChange: section('env'),
    },
    ...ENV_FLAGS.flatMap(([id, field]): Row[] => {
      const on = presetFlagEnabled(compat, field, preset)
      // 2.1.321 起长环境说明没有官方文本，只在已经打开时显示，方便关掉。
      if (
        id === 'env_instructions' &&
        previewVars !== undefined &&
        !previewVars.env_instructions_303?.trim() &&
        !on
      )
        return []
      const sent = envSent && on
      return [
        {
          id,
          on,
          sent,
          disabled: !envOn,
          effect: effect(id, sent),
          onChange: (next) =>
            onCompatChange(setPresetFlag(compat, field, preset, next, server)),
        },
      ]
    }),
  ]

  return (
    <div className='space-y-4'>
      <section aria-label='system'>
        <div className='flex items-center gap-2 pb-1.5'>
          <FileText className='size-3.5 text-muted-foreground' aria-hidden />
          <h4 className='text-xs font-semibold tracking-wide text-muted-foreground'>
            系统提示词
          </h4>
          <span className='ml-auto rounded bg-muted/70 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground'>
            system
          </span>
        </div>
        <ul className='divide-y divide-border/50'>
          {system.map((row) => (
            <SwitchRow key={row.id} preset={preset} row={row} />
          ))}
        </ul>
      </section>

      <section className='border-t border-border/70 pt-4' aria-label='环境注入'>
        <div className='flex items-center gap-2'>
          <Globe2
            className={cn(
              'size-3.5 transition-colors duration-150',
              envOn ? 'text-primary' : 'text-muted-foreground'
            )}
            aria-hidden
          />
          <h4 className='text-sm font-medium'>环境注入</h4>
          <span className='rounded bg-muted/70 px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground'>
            system 末尾
          </span>
          <Switch
            className='ml-auto'
            aria-label='加载环境'
            aria-describedby={`prompt-environment-effect-${preset}`}
            checked={envOn}
            onCheckedChange={(on) =>
              onCompatChange(
                setPresetFlag(compat, 'persona_env_presets', preset, on, server)
              )
            }
          />
        </div>
        <p
          id={`prompt-environment-effect-${preset}`}
          className='pt-1.5 pb-2.5 text-xs leading-5 text-muted-foreground'
        >
          {envOn
            ? '关闭将移除环境注入段；其余 system 保留。'
            : '环境注入段已移除；其余 system 保留。'}
        </p>
        <div
          className={cn(
            'rounded-xl border px-3 transition-all duration-200',
            envOn
              ? 'border-border/60 bg-muted/20'
              : 'border-border/40 bg-muted/15 opacity-75'
          )}
        >
          <ul className='divide-y divide-border/50'>
            {environment.map((row) => (
              <SwitchRow key={row.id} preset={preset} row={row} />
            ))}
          </ul>
        </div>
      </section>
    </div>
  )
}
