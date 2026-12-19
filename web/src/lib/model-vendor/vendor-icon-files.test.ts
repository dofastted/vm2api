import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it, vi } from 'vitest'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import { allVendorIconFiles, iconFileForVendor } from './vendor-icon-files'
import {
  getLoadedVendorIcon,
  getVendorEntry,
  getVendorIconLoader,
  loadVendorIcon,
  subscribeVendorIcon,
  type VendorIconComponent,
} from './vendor-icons'

// Vite glob keeps this check inside the browser tsconfig (no node typings).
const VENDORED = Object.keys(
  import.meta.glob('/public/model-icons/*.svg', { query: '?url' })
).map((key) => key.slice(key.lastIndexOf('/') + 1))

describe('vendor icon files', () => {
  it('vendors every mapped SVG under public/model-icons', () => {
    const files = allVendorIconFiles()
    expect(files.length).toBe(109)
    expect(files.filter((file) => !VENDORED.includes(file))).toEqual([])
  })

  it('falls back to the dash-prefix family', () => {
    expect(iconFileForVendor('alibaba-coding-plan-cn')?.file).toBe(
      'alibaba-color.svg'
    )
    expect(iconFileForVendor('unknown-vendor')).toBeNull()
  })

  it('exposes lazy icon loaders via getVendorEntry and deduplicates imports', async () => {
    const entry = getVendorEntry('anthropic')
    expect(entry.vendor).toBe('anthropic')
    expect(typeof entry.iconLoader).toBe('function')
    expect(entry.iconFile?.file).toBe('anthropic.svg')
    expect(getVendorIconLoader('anthropic-custom')).toBe(entry.iconLoader)
    expect(getVendorEntry('unknown-vendor')).toEqual({
      vendor: 'unknown-vendor',
      iconLoader: null,
      iconFile: null,
    })

    const StubIcon: VendorIconComponent = ({ className }) =>
      createElement('svg', { className, 'data-stub': '1' })
    let resolveStub!: (mod: { default: VendorIconComponent }) => void
    const spyLoader = vi.fn(
      () =>
        new Promise<{ default: VendorIconComponent }>((resolve) => {
          resolveStub = resolve
        })
    )
    const onStoreChange = vi.fn()
    const unsub = subscribeVendorIcon(spyLoader, onStoreChange)
    const p1 = loadVendorIcon(spyLoader)
    const p2 = loadVendorIcon(spyLoader)
    expect(p1).toBe(p2)
    expect(spyLoader).toHaveBeenCalledTimes(1)
    resolveStub({ default: StubIcon })
    expect(await p1).toBe(StubIcon)
    expect(onStoreChange).toHaveBeenCalledTimes(1)
    expect(getLoadedVendorIcon(spyLoader)).toBe(StubIcon)
    unsub()

    const failingLoader = vi.fn(async () => {
      throw new Error('chunk load failed')
    })
    expect(await loadVendorIcon(failingLoader)).toBeNull()
    expect(getLoadedVendorIcon(failingLoader)).toBeNull()
  })

  it('renders same-sized placeholders before load and loaded icon after load', async () => {
    // 尚未加载时：有静态 SVG 的厂商展示静态 SVG 占位，无静态 SVG 的展示 monogram
    const openaiPlaceholder = renderToStaticMarkup(
      createElement(ModelVendorIcon, { modelId: 'gpt-5', className: 'size-5' })
    )
    expect(openaiPlaceholder).toContain('<img')
    expect(openaiPlaceholder).toContain('openai.svg')
    expect(openaiPlaceholder).toContain('size-5')

    const sparkPlaceholder = renderToStaticMarkup(
      createElement(ModelVendorIcon, {
        modelId: 'sparkdesk-v4',
        className: 'size-5',
      })
    )
    expect(sparkPlaceholder).toContain('<span')
    expect(sparkPlaceholder).toContain('size-5')

    // 加载完成后同步渲染对应的 @lobehub/icons 组件并保持同尺寸类名
    const claudeLoader = getVendorIconLoader('anthropic')
    expect(claudeLoader).not.toBeNull()
    const ClaudeComp = await loadVendorIcon(claudeLoader!)
    expect(ClaudeComp).not.toBeNull()
    expect(getLoadedVendorIcon(claudeLoader)).toBe(ClaudeComp)

    const claudeLoaded = renderToStaticMarkup(
      createElement(ModelVendorIcon, {
        modelId: 'claude-sonnet-4-6',
        className: 'size-5',
      })
    )
    expect(claudeLoaded).toContain('<svg')
    expect(claudeLoaded).toContain('size-5')
  })
})
