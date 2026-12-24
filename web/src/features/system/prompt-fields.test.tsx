import { Children, isValidElement, type ReactNode } from 'react'
import type { PersonaPreset } from '@/types/panel-routing'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { PromptFields } from './prompt-fields'

function render(
  preset: PersonaPreset,
  compat: Record<string, unknown> = {},
  previewVars?: Record<string, string>
) {
  return renderToStaticMarkup(
    <PromptFields
      preset={preset}
      compat={compat}
      server={{}}
      previewVars={previewVars}
      onCompatChange={() => {}}
    />
  )
}

const checked = (label: string, on: boolean) =>
  new RegExp(
    `<button(?=[^>]*aria-label="${label}")(?=[^>]*aria-checked="${on}")`
  )

describe('prompt fields', () => {
  it('shows the gateway defaults for the official presets', () => {
    const official = render('official')
    expect(official).toMatch(checked('加载核心提示词', false))
    expect(official).toMatch(checked('加载行为指引', false))
    expect(official).toMatch(checked('加载环境', false))

    const full = render('official_full')
    for (const label of [
      '加载核心提示词',
      '加载行为指引',
      '加载环境',
      '加载运行环境',
      '加载槽位时区',
      '加载槽位语言',
    ]) {
      expect(full).toMatch(checked(label, true))
    }
    expect(full).not.toContain('详情')
    expect(full).not.toContain('<textarea')
  })

  it('has no section switches in zero and custom', () => {
    expect(render('zero')).toContain('data-testid="zero-inject-notice"')
    expect(render('zero')).not.toContain('role="switch"')
    const custom = render('custom')
    expect(custom).toContain('只发送调用方自己的 system，不带官方提示词。')
    expect(custom).not.toContain('role="switch"')
  })

  it('has no switch for the two keys the kernel ignores, even when stored on', () => {
    const html = render(
      'official_full',
      {
        persona_env_instructions_presets: { official_full: true },
        model_env_extra_presets: { official_full: true },
      },
      { env_instructions_303: 'LONG' }
    )
    expect(html).not.toContain('长环境说明')
    expect(html).not.toContain('模型附加句')
  })

  it('says how to stop the environment when the runtime switch is off', () => {
    const runtimeOff = {
      persona_block_presets: { official_full: { env: false } },
    }
    const master = '要停止发送请关闭「环境注入」总开关'
    const subItems = '下面还有打开的子项，整个环境段照常发送'

    for (const field of [
      'persona_env_instructions_presets',
      'model_env_extra_presets',
    ]) {
      const html = render('official_full', {
        ...runtimeOff,
        [field]: { official_full: true },
      })
      expect(html).toContain(master)
      expect(html).not.toContain(subItems)
    }
    for (const field of [
      'persona_timezone_presets',
      'persona_locale_presets',
    ]) {
      const html = render('official_full', {
        ...runtimeOff,
        [field]: { official_full: true },
      })
      expect(html).toContain(subItems)
      expect(html).not.toContain(master)
    }
    // Turning the timezone off would not stop it while a hidden key is on.
    const both = render('official_full', {
      ...runtimeOff,
      persona_timezone_presets: { official_full: true },
      model_env_extra_presets: { official_full: true },
    })
    expect(both).toContain(master)
  })

  it('writes the key behind the toggled switch', () => {
    const onCompatChange = vi.fn()
    const tree = PromptFields({
      preset: 'official',
      compat: {},
      server: {},
      onCompatChange,
    })
    const rows = (node: ReactNode): React.ReactElement<Row>[] =>
      Children.toArray(node).flatMap((child) =>
        isValidElement<Row & { children?: ReactNode }>(child)
          ? [child, ...rows(child.props.children)]
          : []
      )
    type Row = { row?: { id: string; onChange: (on: boolean) => void } }
    const toggle = (id: string, on = true) =>
      rows(tree)
        .find((el) => el.props.row?.id === id)!
        .props.row!.onChange(on)

    toggle('harness')
    expect(onCompatChange).toHaveBeenLastCalledWith({
      persona_block_presets: { official: { harness: true } },
    })
    toggle('env_timezone', false)
    expect(onCompatChange).toHaveBeenLastCalledWith({
      persona_timezone_presets: { official: false },
    })
  })
})
