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
    expect(full).toMatch(checked('加载模型附加句', false))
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

  it('shows the long environment switch only when there is text or it is on', () => {
    const empty = { env_instructions_303: '' }
    expect(render('official_full', {}, empty)).not.toContain('加载长环境说明')
    expect(
      render(
        'official_full',
        { persona_env_instructions_presets: { official_full: true } },
        empty
      )
    ).toContain('加载长环境说明')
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
    const toggle = (id: string) =>
      rows(tree)
        .find((el) => el.props.row?.id === id)!
        .props.row!.onChange(true)

    toggle('harness')
    expect(onCompatChange).toHaveBeenLastCalledWith({
      persona_block_presets: { official: { harness: true } },
    })
    toggle('env_extra')
    expect(onCompatChange).toHaveBeenLastCalledWith({
      model_env_extra_presets: { official: true },
    })
  })
})
