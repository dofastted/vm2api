import { renderToStaticMarkup } from 'react-dom/server'
import { describe, it, expect } from 'vitest'
import { PresetDiff } from './model-preset'
import { hydratePolicy } from './policy'
import { presetChanges } from './preset-changes'

const preset = {
  enabled: true,
  aliases: ['built-in'],
  params: {
    max_tokens_default: 128000,
    max_tokens_cap: 128000,
    on_enabled: 'convert_to_adaptive',
  },
  capabilities: {
    thinking_mode: 'adaptive_only',
    supports_adaptive: true,
    requires_adaptive: true,
  },
  betas: { pass_context_1m: true },
}
describe('Claude preset comparison', () => {
  it('keeps the saved conversion when saving an unrelated edit', () => {
    const policy = hydratePolicy({ models: { 'claude-opus-5-6': preset } })
    const row = policy.models!['claude-opus-5-6']
    expect(row.params?.on_enabled).toBe('convert_to_adaptive')
    expect(presetChanges(row, preset)).toEqual([])
  })
  it('does not offer an effort setting disabled in the editor', () => {
    const defaults = { params: { default_effort: 'medium' as const } }
    expect(presetChanges({}, defaults)).toEqual([])
    expect(
      presetChanges({ capabilities: { supports_effort: true } }, defaults)
    ).toHaveLength(1)
  })
  it('previews without writing and updates only the selected setting', () => {
    const row = {
      enabled: false,
      aliases: ['custom'],
      params: {
        max_tokens_cap: 64000,
        max_tokens_default: 4096,
        on_enabled: 'passthrough',
      },
      capabilities: { context_window: 500000, requires_adaptive: false },
      betas: { drop: ['custom'] },
    }
    const before = structuredClone(row)
    const html = renderToStaticMarkup(
      <PresetDiff
        model={row}
        preset={preset}
        onModel={() => {
          throw new Error('unexpected edit')
        }}
      />
    )
    expect(html).toContain('64000 → 128000')
    expect(row).toEqual(before)
    const changes = presetChanges(row, preset)
    changes.find((x) => x.label === '输出上限')!.apply(row)
    expect(row).toEqual({
      ...before,
      params: { ...before.params, max_tokens_cap: 128000 },
    })
    changes.find((x) => x.label === '思考能力')!.apply(row)
    expect(row.capabilities).toEqual({
      ...preset.capabilities,
      context_window: 500000,
    })
    expect(presetChanges(row, preset).map((c) => c.label)).toEqual([
      '默认输出',
      'enabled 处理',
      '传递 1M 标记',
    ])
  })
})
