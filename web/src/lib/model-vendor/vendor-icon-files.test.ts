import { act, createElement } from 'react'
import { createRoot } from 'react-dom/client'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ModelVendorIcon } from '@/components/model-vendor-icon'
import { allVendorIconFiles, iconFileForVendor } from './vendor-icon-files'
import * as vendorIcons from './vendor-icons'
import {
  getLazyVendorIcon,
  getVendorEntry,
  getVendorIconComponent,
  getVendorIconLoader,
  loadVendorIcon,
  type VendorIconComponent,
  type VendorIconLoader,
} from './vendor-icons'
import * as vendorInference from './vendor-inference'

// Vite glob keeps this check inside the browser tsconfig (no node typings).
const VENDORED = Object.keys(
  import.meta.glob('/public/model-icons/*.svg', { query: '?url' })
).map((key) => key.slice(key.lastIndexOf('/') + 1))

interface FakeDomNode {
  nodeType: number
  tagName: string
  nodeName: string
  childNodes: FakeDomNode[]
  parentNode: FakeDomNode | null
  attributes: Record<string, string>
  style: Record<string, string>
  listeners: Record<string, Array<(ev: unknown) => void>>
  textContent: string
  nodeValue?: string
  namespaceURI: string
  ownerDocument?: unknown
  src?: string
  readonly firstChild: FakeDomNode | null
  readonly nextSibling: FakeDomNode | null
  appendChild: (child: FakeDomNode) => FakeDomNode
  insertBefore: (child: FakeDomNode, ref: FakeDomNode | null) => FakeDomNode
  removeChild: (child: FakeDomNode) => FakeDomNode
  setAttribute: (key: string, value: string) => void
  setAttributeNS: (_ns: string, key: string, value: string) => void
  removeAttribute: (key: string) => void
  addEventListener: (type: string, fn: (ev: unknown) => void) => void
  removeEventListener: (type: string, fn: (ev: unknown) => void) => void
  dispatchEvent: (ev: { type: string }) => boolean
}

function createFakeDomNode(nodeType: number, tagName = ''): FakeDomNode {
  const node: FakeDomNode = {
    nodeType,
    tagName: tagName.toUpperCase(),
    nodeName: tagName.toUpperCase(),
    childNodes: [],
    parentNode: null,
    attributes: {},
    style: {},
    listeners: {},
    textContent: '',
    namespaceURI: 'http://www.w3.org/1999/xhtml',
    get firstChild() {
      return this.childNodes[0] ?? null
    },
    get nextSibling() {
      if (!this.parentNode) return null
      const idx = this.parentNode.childNodes.indexOf(this)
      return this.parentNode.childNodes[idx + 1] ?? null
    },
    appendChild(child) {
      child.parentNode = this
      this.childNodes.push(child)
      return child
    },
    insertBefore(child, ref) {
      child.parentNode = this
      const idx = ref ? this.childNodes.indexOf(ref) : -1
      if (idx >= 0) this.childNodes.splice(idx, 0, child)
      else this.childNodes.push(child)
      return child
    },
    removeChild(child) {
      const idx = this.childNodes.indexOf(child)
      if (idx >= 0) this.childNodes.splice(idx, 1)
      child.parentNode = null
      return child
    },
    setAttribute(key, value) {
      this.attributes[key] = String(value)
    },
    setAttributeNS(_ns, key, value) {
      this.attributes[key] = String(value)
    },
    removeAttribute(key) {
      delete this.attributes[key]
    },
    addEventListener(type, fn) {
      ;(this.listeners[type] ??= []).push(fn)
    },
    removeEventListener(type, fn) {
      this.listeners[type] = (this.listeners[type] ?? []).filter(
        (item) => item !== fn
      )
    },
    dispatchEvent(ev) {
      for (const fn of this.listeners[ev.type] ?? [])
        fn({ ...ev, target: this, currentTarget: this })
      return true
    },
  }
  return node
}

function installFakeDom() {
  const saved = {
    window: globalThis.window,
    document: globalThis.document,
    Node: globalThis.Node,
    Element: globalThis.Element,
    HTMLElement: globalThis.HTMLElement,
    SVGElement: globalThis.SVGElement,
    HTMLIFrameElement: globalThis.HTMLIFrameElement,
    actFlag: (globalThis as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT,
  }
  class FakeDomClass {
    constructor() {
      return createFakeDomNode(1, 'div')
    }
  }
  class FakeIframeClass extends FakeDomClass {}
  const doc = {
    nodeType: 9,
    activeElement: null,
    documentElement: createFakeDomNode(1, 'html'),
    defaultView: globalThis,
    createElement(tag: string) {
      const node = createFakeDomNode(1, tag)
      node.ownerDocument = doc
      return node
    },
    createElementNS(ns: string, tag: string) {
      const node = createFakeDomNode(1, tag)
      node.namespaceURI = ns
      node.ownerDocument = doc
      return node
    },
    createTextNode(text: string) {
      const node = createFakeDomNode(3)
      node.nodeValue = String(text)
      node.textContent = String(text)
      node.ownerDocument = doc
      return node
    },
    createComment(text: string) {
      const node = createFakeDomNode(8)
      node.nodeValue = String(text)
      node.ownerDocument = doc
      return node
    },
    addEventListener() {},
    removeEventListener() {},
  }
  Object.assign(globalThis, {
    window: globalThis,
    document: doc,
    Node: FakeDomClass,
    Element: FakeDomClass,
    HTMLElement: FakeDomClass,
    SVGElement: FakeDomClass,
    HTMLIFrameElement: FakeIframeClass,
    IS_REACT_ACT_ENVIRONMENT: true,
  })
  return {
    doc,
    cleanup: () => {
      Object.assign(globalThis, {
        window: saved.window,
        document: saved.document,
        Node: saved.Node,
        Element: saved.Element,
        HTMLElement: saved.HTMLElement,
        SVGElement: saved.SVGElement,
        HTMLIFrameElement: saved.HTMLIFrameElement,
        IS_REACT_ACT_ENVIRONMENT: saved.actFlag,
      })
    },
  }
}

function findAllNodes(
  root: FakeDomNode,
  predicate: (node: FakeDomNode) => boolean
): FakeDomNode[] {
  const result: FakeDomNode[] = []
  if (predicate(root)) result.push(root)
  for (const child of root.childNodes) {
    result.push(...findAllNodes(child, predicate))
  }
  return result
}

function findNode(
  root: FakeDomNode,
  predicate: (node: FakeDomNode) => boolean
): FakeDomNode | null {
  return findAllNodes(root, predicate)[0] ?? null
}

let cleanupDom: (() => void) | null = null

afterEach(() => {
  vi.restoreAllMocks()
  cleanupDom?.()
  cleanupDom = null
})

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

  it('exposes core sync icons, lazy loaders, and deduplicates imports', async () => {
    const coreEntry = getVendorEntry('anthropic')
    expect(coreEntry.vendor).toBe('anthropic')
    expect(coreEntry.icon).toBe(getVendorIconComponent('anthropic'))
    expect(coreEntry.iconLoader).toBeNull()
    expect(coreEntry.lazyIcon).toBeNull()
    expect(coreEntry.iconFile?.file).toBe('anthropic.svg')

    for (const slug of [
      'zhipuai',
      'zhipuai-coding-plan',
      'moonshotai',
      'moonshotai-cn',
    ]) {
      const entry = getVendorEntry(slug)
      expect(entry.icon).not.toBeNull()
      expect(entry.iconLoader).toBeNull()
      expect(entry.lazyIcon).toBeNull()
    }

    const lazyEntry = getVendorEntry('mistral')
    expect(lazyEntry.vendor).toBe('mistral')
    expect(lazyEntry.icon).toBeNull()
    expect(typeof lazyEntry.iconLoader).toBe('function')
    expect(lazyEntry.lazyIcon).not.toBeNull()
    expect(lazyEntry.iconFile?.file).toBe('mistral-color.svg')
    expect(getVendorIconLoader('mistral-custom')).toBe(lazyEntry.iconLoader)
    expect(getVendorIconLoader('fireworks-ai')).toBe(
      getVendorIconLoader('fireworks')
    )
    expect(getVendorIconLoader('together-ai')).toBe(
      getVendorIconLoader('together')
    )
    expect(getVendorEntry('unknown-vendor')).toEqual({
      vendor: 'unknown-vendor',
      icon: null,
      iconLoader: null,
      lazyIcon: null,
      iconFile: null,
    })

    // 依赖 useFillId 且已有同源静态 SVG 的品牌走静态 SVG 兜底，避免拆出独立 useFillId 块
    const metaEntry = getVendorEntry('meta')
    expect(metaEntry.icon).toBeNull()
    expect(metaEntry.iconLoader).toBeNull()
    expect(metaEntry.iconFile?.file).toBe('meta-color.svg')

    // amazon-bedrock 及其 dash 子项优先命中 bedrock-color.svg，不被短前缀 amazon (Aws/Color) 遮蔽
    for (const bedrockSlug of [
      'amazon-bedrock',
      'amazon-bedrock-us',
      'bedrock',
    ]) {
      const bedrockEntry = getVendorEntry(bedrockSlug)
      expect(bedrockEntry.icon).toBeNull()
      expect(bedrockEntry.iconLoader).toBeNull()
      expect(bedrockEntry.lazyIcon).toBeNull()
      expect(bedrockEntry.iconFile?.file).toBe('bedrock-color.svg')
    }
    const amazonEntry = getVendorEntry('amazon')
    expect(amazonEntry.icon).toBeNull()
    expect(typeof amazonEntry.iconLoader).toBe('function')
    expect(amazonEntry.lazyIcon).not.toBeNull()
    expect(amazonEntry.iconFile?.file).toBe('aws-color.svg')
    expect(getVendorIconLoader('amazon-custom')).toBe(amazonEntry.iconLoader)
    const { default: AwsIcon } = await loadVendorIcon(amazonEntry.iconLoader!)
    expect(renderToStaticMarkup(createElement(AwsIcon))).toContain(
      '<title>AWS</title>'
    )

    vi.spyOn(vendorInference, 'inferVendorFromModelName').mockImplementation(
      (id) => id
    )
    expect(
      renderToStaticMarkup(
        createElement(ModelVendorIcon, { modelId: 'amazon-bedrock' })
      )
    ).toContain('bedrock-color.svg')
    expect(
      renderToStaticMarkup(
        createElement(ModelVendorIcon, { modelId: 'amazon-bedrock-us' })
      )
    ).toContain('bedrock-color.svg')
    // 普通 amazon 走 lazyIcon (Aws/Color)，SSR 阶段先渲染 MonogramIcon 占位而不回退 aws-color.svg
    const amazonMarkup = renderToStaticMarkup(
      createElement(ModelVendorIcon, { modelId: 'amazon' })
    )
    expect(amazonMarkup).toContain('<span')
    expect(amazonMarkup).not.toContain('aws-color.svg')

    const StubIcon: VendorIconComponent = ({ className }) =>
      createElement('svg', { className, 'data-stub': '1' })
    let resolveStub!: (mod: { default: VendorIconComponent }) => void
    const spyLoader = vi.fn(
      () =>
        new Promise<{ default: VendorIconComponent }>((resolve) => {
          resolveStub = resolve
        })
    )
    const p1 = loadVendorIcon(spyLoader)
    const p2 = loadVendorIcon(spyLoader)
    expect(p1).toBe(p2)
    expect(spyLoader).toHaveBeenCalledTimes(1)
    expect(getLazyVendorIcon(spyLoader)).toBe(getLazyVendorIcon(spyLoader))
    resolveStub({ default: StubIcon })
    expect((await p1).default).toBe(StubIcon)

    const failingLoader = vi.fn(async () => {
      throw new Error('chunk load failed')
    })
    await expect(loadVendorIcon(failingLoader)).rejects.toThrow(
      'chunk load failed'
    )
  })

  it('renders core icons synchronously, uses monogram placeholder without SVG requests while lazy loading, and falls back on error', async () => {
    const claudeMarkup = renderToStaticMarkup(
      createElement(ModelVendorIcon, {
        modelId: 'claude-sonnet-4-6',
        className: 'size-5',
      })
    )
    expect(claudeMarkup).toContain('<svg')
    expect(claudeMarkup).toContain('size-5')
    expect(claudeMarkup).not.toContain('<img')

    const sparkPlaceholder = renderToStaticMarkup(
      createElement(ModelVendorIcon, {
        modelId: 'sparkdesk-v4',
        className: 'size-5',
      })
    )
    expect(sparkPlaceholder).toContain('<span')
    expect(sparkPlaceholder).toContain('size-5')

    const dom = installFakeDom()
    cleanupDom = dom.cleanup

    const StubMistral: VendorIconComponent = ({ className }) =>
      createElement('svg', { className, 'data-vendor-svg': 'mistral' })
    const StubSpark: VendorIconComponent = ({ className }) =>
      createElement('svg', { className, 'data-vendor-svg': 'iflytek' })
    const StubGrok: VendorIconComponent = ({ className }) =>
      createElement('svg', { className, 'data-vendor-svg': 'grok' })

    let resolveMistral!: (mod: { default: VendorIconComponent }) => void
    const mistralLoader: VendorIconLoader = vi.fn(
      () =>
        new Promise<{ default: VendorIconComponent }>((resolve) => {
          resolveMistral = resolve
        })
    )
    let resolveSpark!: (mod: { default: VendorIconComponent }) => void
    const sparkLoader: VendorIconLoader = vi.fn(
      () =>
        new Promise<{ default: VendorIconComponent }>((resolve) => {
          resolveSpark = resolve
        })
    )
    const grokLoader: VendorIconLoader = vi.fn(async () => ({
      default: StubGrok,
    }))
    const failingLoader: VendorIconLoader = vi.fn(async () => {
      throw new Error('chunk load failed')
    })

    const realGetVendorEntry = vendorIcons.getVendorEntry
    vi.spyOn(vendorIcons, 'getVendorEntry').mockImplementation((vendor) => {
      if (vendor === 'mistral') {
        return {
          vendor,
          icon: null,
          iconLoader: mistralLoader,
          lazyIcon: getLazyVendorIcon(mistralLoader),
          iconFile: iconFileForVendor(vendor),
        }
      }
      if (vendor === 'iflytek') {
        return {
          vendor,
          icon: null,
          iconLoader: sparkLoader,
          lazyIcon: getLazyVendorIcon(sparkLoader),
          iconFile: iconFileForVendor(vendor),
        }
      }
      if (vendor === 'xai') {
        return {
          vendor,
          icon: null,
          iconLoader: grokLoader,
          lazyIcon: getLazyVendorIcon(grokLoader),
          iconFile: iconFileForVendor(vendor),
        }
      }
      if (vendor === 'cohere') {
        return {
          vendor,
          icon: null,
          iconLoader: failingLoader,
          lazyIcon: getLazyVendorIcon(failingLoader),
          iconFile: iconFileForVendor(vendor),
        }
      }
      return realGetVendorEntry(vendor)
    })

    const container = dom.doc.createElement('div')
    const root = createRoot(container as unknown as HTMLElement)

    // 同一挂载实例从占位切换到最终图标：校验自定义尺寸与最终图标对应关系
    await act(async () => {
      root.render(
        createElement(ModelVendorIcon, {
          modelId: 'sparkdesk-v4',
          className: 'size-8',
        })
      )
    })
    const sparkBefore = findNode(container, (n) => n.tagName === 'SPAN')
    expect(sparkBefore?.textContent).toBe('I')
    expect(sparkBefore?.attributes.class).toContain('size-8')
    expect(findNode(container, (n) => n.tagName === 'SVG')).toBeNull()

    await act(async () => {
      resolveSpark({ default: StubSpark })
    })
    const sparkAfter = findNode(
      container,
      (n) => n.attributes['data-vendor-svg'] === 'iflytek'
    )
    expect(sparkAfter).not.toBeNull()
    expect(sparkAfter?.attributes.class).toContain('size-8')
    expect(findNode(container, (n) => n.tagName === 'SPAN')).toBeNull()

    // 并发渲染多行同一模型：只触发一次动态导入，且加载前使用 monogram 占位（不额外发 SVG 请求）
    await act(async () => {
      root.render(
        createElement(
          'div',
          null,
          createElement(ModelVendorIcon, {
            modelId: 'mistral-large',
            className: 'size-5',
          }),
          createElement(ModelVendorIcon, {
            modelId: 'mistral-small',
            className: 'size-6',
          })
        )
      )
    })
    expect(mistralLoader).toHaveBeenCalledTimes(1)
    expect(findNode(container, (n) => n.tagName === 'IMG')).toBeNull()
    const mistralPlaceholders = findAllNodes(
      container,
      (n) => n.tagName === 'SPAN'
    )
    expect(mistralPlaceholders).toHaveLength(2)
    expect(mistralPlaceholders[0]?.textContent).toBe('M')
    expect(mistralPlaceholders[0]?.attributes.class).toContain('size-5')
    expect(mistralPlaceholders[1]?.attributes.class).toContain('size-6')

    await act(async () => {
      resolveMistral({ default: StubMistral })
    })
    const mistralSvgs = findAllNodes(
      container,
      (n) => n.attributes['data-vendor-svg'] === 'mistral'
    )
    expect(mistralSvgs).toHaveLength(2)
    expect(mistralSvgs[0]?.attributes.class).toContain('size-5')
    expect(mistralSvgs[1]?.attributes.class).toContain('size-6')

    // 失败后回退到 StaticVendorIcon，静态图片也失败时转为固定尺寸 monogram
    await act(async () => {
      root.render(
        createElement(ModelVendorIcon, {
          modelId: 'command-r-plus',
          className: 'size-5',
        })
      )
    })
    expect(failingLoader).toHaveBeenCalledTimes(1)
    const cohereImg = findNode(container, (n) => n.tagName === 'IMG')
    expect(cohereImg).not.toBeNull()
    expect(cohereImg?.attributes.src).toContain('cohere-color.svg')
    expect(cohereImg?.attributes.class).toContain('size-5')

    await act(async () => {
      cohereImg?.dispatchEvent({ type: 'error' })
    })
    const cohereMonogram = findNode(container, (n) => n.tagName === 'SPAN')
    expect(cohereMonogram).not.toBeNull()
    expect(cohereMonogram?.textContent).toBe('C')
    expect(cohereMonogram?.attributes.class).toContain('size-5')

    // 失败的 Cohere 直接切到成功的 Grok：保持同一错误边界挂载，按 resetKey 恢复渲染
    await act(async () => {
      root.render(
        createElement(ModelVendorIcon, {
          modelId: 'grok-3',
          className: 'size-7',
        })
      )
    })
    const grokSvg = findNode(
      container,
      (n) => n.attributes['data-vendor-svg'] === 'grok'
    )
    expect(grokSvg).not.toBeNull()
    expect(grokSvg?.attributes.class).toContain('size-7')

    // 切换到纯静态图标厂商时渲染静态 SVG
    await act(async () => {
      root.render(
        createElement(ModelVendorIcon, {
          modelId: 'mimo-v2-flash',
          className: 'size-5',
        })
      )
    })
    const xiaomiImg = findNode(container, (n) => n.tagName === 'IMG')
    expect(xiaomiImg).not.toBeNull()
    expect(xiaomiImg?.attributes.src).toContain('xiaomi')

    act(() => {
      root.unmount()
    })
  })
})
