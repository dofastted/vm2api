import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { GoogleThirdPartyToggleCard } from './index'
import { ModelRow } from './model-row'
import {
  geminiDefaultEffort,
  hydratePolicy,
  preferredGeminiDefaultEffort,
} from './policy'

vi.mock('@/components/ui/dialog', async (importOriginal) => {
  const actual = await importOriginal<typeof import('@/components/ui/dialog')>()
  const Pass = ({ children }: { children?: React.ReactNode }) => <>{children}</>
  return {
    ...actual,
    Dialog: actual.Dialog,
    DialogContent: Pass,
    DialogFooter: Pass,
    DialogClose: Pass,
  }
})

describe('Google Gemini model row', () => {
  it('prefers medium, falls back to the lowest available tier, and retains explicit off or high', () => {
    expect(preferredGeminiDefaultEffort(['high', 'low', 'medium'])).toBe(
      'medium'
    )
    expect(preferredGeminiDefaultEffort(['xhigh', 'high'])).toBe('high')
    expect(preferredGeminiDefaultEffort(['high', 'low'])).toBe('low')
    expect(preferredGeminiDefaultEffort([])).toBe('medium')
    for (const effort of ['high', 'off'] as const) {
      expect(
        geminiDefaultEffort({
          id: 'gemini-4-neon',
          capabilities: {
            supported_efforts: ['low', 'medium', 'high'],
            min_effort: 'low',
          },
          params: { default_effort: effort, default_effort_pinned: true },
        })
      ).toBe(effort)
    }
  })

  it('shows default medium thinking effort when unset, supported efforts, output cap, aliases, and dynamic effort editor', () => {
    const html = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-4-neon',
          display_name: 'Gemini 4 Neon',
          family: 'gemini',
          enabled: true,
          aliases: ['neon-alias'],
          capabilities: {
            context_window: 1_000_000,
            supports_1m: true,
            supports_thinking: true,
            supports_effort: true,
            supported_efforts: ['low', 'medium', 'high', 'xhigh'],
            min_effort: 'low',
            thinking: {
              supported: true,
              types: {
                adaptive: { supported: true },
                enabled: { supported: true },
              },
            },
            effort: {
              supported: true,
              low: { supported: true },
              medium: { supported: true },
              high: { supported: true },
              xhigh: { supported: true },
              max: { supported: true },
            },
          },
          params: {
            max_tokens_default: 16384,
            max_tokens_cap: 65536,
          },
        }}
        live
        pol={{ defaults: {} }}
        pricing={{
          id: 'gemini-4-neon',
          source: 'builtin',
          effective: {
            input: 2,
            output: 12,
            cache_read: 0.2,
            cache_5m: 0,
            cache_1h: 0,
            tiers: [
              {
                above: 200_000,
                input: 4,
                output: 18,
                cache_read: 0.4,
                cache_5m: 0,
                cache_1h: 0,
              },
            ],
          },
        }}
        open
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(html).toContain('Gemini 4 Neon')
    expect(html).toContain('上下文')
    expect(html).toContain('输出上限')
    expect(html).toContain('65K')
    expect(html).toContain('支持思考等级')
    expect(html).toContain('low / medium / high / xhigh')
    expect(html).toContain('缺省 effort')
    expect(html).toContain('neon-alias')
    expect(html).toContain('模型覆写')
    expect(html).toContain('别名')
    expect(html).toContain('默认 max_tokens')
    expect(html).toContain('max_tokens 上限')
    expect(html).toContain('缺省思考等级')
    expect(html).toContain('medium（默认）')
    expect(html).toContain('medium（有 medium 档取 medium，否则取最低可用档）')
    expect(html).toContain('内置')
    expect(html).toContain('&gt;200k')
  })

  it('displays 关闭 when default_effort is off and disables effort selector when effort is unsupported', () => {
    const offHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-4-argon',
          display_name: 'Gemini 4 Argon',
          family: 'gemini',
          enabled: true,
          capabilities: {
            context_window: 1_000_000,
            supports_1m: true,
            supports_thinking: true,
            supports_effort: true,
            supported_efforts: ['low', 'medium', 'high'],
            min_effort: 'low',
          },
          params: { default_effort: 'off', default_effort_pinned: true },
        }}
        live
        pol={{ defaults: {} }}
        pricing={null}
        open={false}
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(offHtml).toContain('关闭')
    expect(offHtml).toContain('未设置别名')

    const imageHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'gemini-3.1-flash-image',
          display_name: 'Nano Banana 2',
          family: 'gemini',
          enabled: true,
          aliases: ['nano-banana-2'],
          capabilities: {
            context_window: 1_000_000,
            supports_1m: true,
            supports_thinking: false,
            supports_effort: false,
            thinking_mode: 'none',
            supported_efforts: [],
          },
          params: { default_effort: 'off' },
        }}
        live
        pol={{ defaults: {} }}
        pricing={null}
        open
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(imageHtml).toContain('Nano Banana 2')
    expect(imageHtml).toContain('nano-banana-2')
    expect(imageHtml).toContain('不支持')
    expect(imageHtml).toContain('关闭')
    expect(imageHtml).toContain('该模型不支持思考等级（effort），已固定关闭。')
    expect(imageHtml).toMatch(/disabled=""[^>]*>/)
  })

  it('renders Antigravity 3P badge on anti-claude-* rows and Google 3P toggle card state', () => {
    const agClaudeHtml = renderToStaticMarkup(
      <ModelRow
        model={{
          id: 'anti-claude-opus-4-6',
          display_name: 'Claude Opus 4.6',
          family: 'claude',
          enabled: true,
          aliases: [],
          capabilities: {
            context_window: 200_000,
            supports_1m: false,
            supports_thinking: true,
            supports_effort: true,
            supported_efforts: ['low', 'medium', 'high', 'xhigh'],
            min_effort: 'low',
          },
          params: {
            max_tokens_default: 16384,
            max_tokens_cap: 65536,
            default_effort: 'low',
          },
        }}
        live
        pol={{ allow_third_party_models: true, defaults: {} }}
        pricing={null}
        open
        platform='google'
        onToggleOpen={() => {}}
        onToggleEnabled={() => {}}
        onModel={() => {}}
        onParam={() => {}}
        onPass1m={() => {}}
      />
    )
    expect(agClaudeHtml).toContain('Claude Opus 4.6')
    expect(agClaudeHtml).toContain('Antigravity 3P')
    expect(agClaudeHtml).toContain(
      'Antigravity 第三方模型（anti- 前缀与原生 Claude 池隔离）'
    )

    const enabledToggleHtml = renderToStaticMarkup(
      <GoogleThirdPartyToggleCard checked={true} onCheckedChange={() => {}} />
    )
    expect(enabledToggleHtml).toContain('id="gemini-allow-third-party"')
    expect(enabledToggleHtml).toContain('aria-checked="true"')
    expect(enabledToggleHtml).toContain(
      '允许 Antigravity 第三方模型（anti-claude-* / ag-gpt-*）'
    )

    const disabledToggleHtml = renderToStaticMarkup(
      <GoogleThirdPartyToggleCard checked={false} onCheckedChange={() => {}} />
    )
    expect(disabledToggleHtml).toContain('aria-checked="false"')

    expect(
      hydratePolicy({ allow_third_party_models: false, models: {} })
        .allow_third_party_models
    ).toBe(false)
    expect(
      hydratePolicy({ allow_third_party_models: true, models: {} })
        .allow_third_party_models
    ).toBe(true)
  })
})
