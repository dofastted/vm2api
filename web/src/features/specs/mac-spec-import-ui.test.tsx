import type { ElementType } from 'react'
import type * as JsxDevRuntime from 'react/jsx-dev-runtime'
import type * as JsxRuntime from 'react/jsx-runtime'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { CustomSpecManager } from './custom-spec-manager'
import { customSpecsQueryOptions } from './queries'

/**
 * 组件级：真实渲染 CustomSpecManager → 新建 → 粘贴 macOS 特征值 → 填入表单 → 保存。
 * 没有 jsdom：用 SSR 渲染 + 记录 JSX props 调用真实事件回调，useState 换成可重入的存储。
 * 全部为合成数据。
 */
const ui = vi.hoisted(() => ({
  active: false,
  values: [] as unknown[],
  cursor: 0,
  nodes: [] as Array<{ type: unknown; props: Record<string, unknown> }>,
}))

function capture<Rest extends unknown[], Result>(
  jsx: (type: ElementType, props: unknown, ...rest: Rest) => Result
) {
  return (type: ElementType, props: unknown, ...rest: Rest) => {
    if (ui.active && props && typeof props === 'object')
      ui.nodes.push({ type, props: props as Record<string, unknown> })
    return jsx(type, props, ...rest)
  }
}

vi.mock('react/jsx-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxRuntime>()
  return { ...actual, jsx: capture(actual.jsx), jsxs: capture(actual.jsxs) }
})
vi.mock('react/jsx-dev-runtime', async (importOriginal) => {
  const actual = await importOriginal<typeof JsxDevRuntime>()
  return { ...actual, jsxDEV: capture(actual.jsxDEV) }
})
vi.mock('react', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react')>()
  return {
    ...actual,
    useState: (initial: unknown) => {
      if (!ui.active) return actual.useState(initial)
      const idx = ui.cursor++
      if (idx >= ui.values.length)
        ui.values[idx] =
          typeof initial === 'function' ? (initial as () => unknown)() : initial
      return [
        ui.values[idx],
        (next: unknown) => {
          ui.values[idx] =
            typeof next === 'function'
              ? (next as (prev: unknown) => unknown)(ui.values[idx])
              : next
        },
      ]
    },
  }
})

const apiMock = vi.hoisted(() => vi.fn())
vi.mock('@/lib/api', async (orig) => ({
  ...(await orig<typeof import('@/lib/api')>()),
  api: apiMock,
}))

const SYNTHETIC_MAC = {
  name: '合成 Pro M3',
  os: 'macos',
  hardware: {
    model_identifier: 'Mac15,3',
    model_name: 'MacBook Pro',
    arch: 'arm64',
    chip_brand: 'Apple M3',
    cores_total: 8,
    cores_perf: 4,
    cores_eff: 4,
    threads: 8,
    ram_gb: 24,
    ssd_model: 'APPLE SSD AP1024Z',
    macos_version: '14.8.4',
    macos_build: '23J319',
    min_macos: '14.1',
    board_id: 'J504AP',
    serial_number: 'SYNTHETIC-SERIAL',
    hardware_uuid: '00000000-0000-4000-8000-000000000000',
  },
  preset: { theme: 'light', locale: 'ja_JP.UTF-8', timezone: 'Asia/Tokyo' },
  mac_oui: '3c:22:fb',
}

let qc: QueryClient
function render() {
  ui.cursor = 0
  ui.nodes = []
  return renderToStaticMarkup(
    <QueryClientProvider client={qc}>
      <CustomSpecManager />
    </QueryClientProvider>
  )
}
function textOf(children: unknown): string {
  if (children == null || typeof children === 'boolean') return ''
  if (Array.isArray(children)) return children.map(textOf).join('')
  if (typeof children === 'object')
    return textOf(
      (children as { props?: { children?: unknown } }).props?.children
    )
  return String(children)
}
function find(pred: (p: Record<string, unknown>) => boolean) {
  const hit = ui.nodes.find((n) => pred(n.props))
  if (!hit) throw new Error('element not found')
  return hit.props
}
const byText = (t: string) => (p: Record<string, unknown>) =>
  typeof p.onClick === 'function' && textOf(p.children).includes(t)
const submit = () =>
  (
    find((p) => typeof p.onSubmit === 'function').onSubmit as (
      e: unknown
    ) => void
  )({
    preventDefault() {},
  })

function openEditorAndImport(doc: unknown) {
  render()
  ;(find(byText('新建自定义规格')).onClick as () => void)()
  render()
  ;(
    find((p) => p.id === 'custom-spec-import').onChange as (e: unknown) => void
  )({
    target: { value: JSON.stringify(doc) },
  })
  render()
  ;(find(byText('填入表单')).onClick as () => void)()
  return render()
}

beforeEach(() => {
  apiMock.mockReset()
  qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  qc.setQueryData(customSpecsQueryOptions().queryKey, [])
  ui.active = true
  ui.values = []
})
afterEach(() => {
  ui.active = false
})

describe('规格页组件：导入 macOS 特征值 → 保存', () => {
  it('填入后表单带上导入值，未导入字段提示可见；保存请求带有效 macOS 值且不含个人标识', async () => {
    apiMock.mockResolvedValue({
      item: { id: 'cs_0000000000000001' },
      report: { stripped_fields: {}, ignored_fields: {} },
    })
    const html = openEditorAndImport(SYNTHETIC_MAC)
    // 表单已带上导入值（含 min_macos）。
    for (const [id, v] of [
      ['custom-spec-hw-model_identifier', 'Mac15,3'],
      ['custom-spec-hw-chip_brand', 'Apple M3'],
      ['custom-spec-hw-min_macos', '14.1'],
      ['custom-spec-hw-macos_build', '23J319'],
    ])
      expect(find((p) => p.id === id).value).toBe(v)
    // 未导入字段的提示可见且列全。
    expect(html).toContain('data-testid="custom-spec-import-ignored"')
    expect(html).toContain('未导入 2 个字段')
    expect(html).toContain('hardware.hardware_uuid')
    expect(html).toContain('hardware.serial_number')
    expect(html).toContain('已填入表单，核对后保存')

    // 用户在导入后再改一个字段：提示仍在，导入值不丢。
    ;(
      find((p) => p.id === 'custom-spec-hw-board_id').onChange as (
        e: unknown
      ) => void
    )({
      target: { value: 'J514sAP' },
    })
    const afterEdit = render()
    expect(afterEdit).toContain('未导入 2 个字段')
    expect(find((p) => p.id === 'custom-spec-hw-min_macos').value).toBe('14.1')

    submit()
    await vi.waitFor(() => expect(apiMock).toHaveBeenCalledTimes(1))
    const [url, init] = apiMock.mock.calls[0] as [
      string,
      { method: string; body: string },
    ]
    expect(url).toBe('/api/panel/computer-specs')
    expect(init.method).toBe('POST')
    const body = JSON.parse(init.body)
    expect(body).toEqual({
      name: '合成 Pro M3',
      os: 'macos',
      hardware: {
        model_identifier: 'Mac15,3',
        model_name: 'MacBook Pro',
        arch: 'arm64',
        chip_brand: 'Apple M3',
        cores_total: 8,
        cores_perf: 4,
        cores_eff: 4,
        threads: 8,
        ram_gb: 24,
        ssd_model: 'APPLE SSD AP1024Z',
        macos_version: '14.8.4',
        macos_build: '23J319',
        min_macos: '14.1',
        board_id: 'J514sAP',
      },
      preset: { theme: 'light', locale: 'ja_JP.UTF-8', timezone: 'Asia/Tokyo' },
      mac_oui: '3c:22:fb',
    })
    expect(init.body).not.toMatch(/SYNTHETIC-SERIAL|00000000-0000-4000/)
  })

  it('校验失败：导入成功但数值不合规时不发保存请求，并在表单上指出字段', () => {
    const html = openEditorAndImport({
      ...SYNTHETIC_MAC,
      hardware: { ...SYNTHETIC_MAC.hardware, cores_perf: 6 },
    })
    expect(html).toContain('未导入 2 个字段')
    submit()
    const after = render()
    expect(apiMock).not.toHaveBeenCalled()
    expect(after).toContain('性能核 + 能效核应等于总核数')
  })

  it('校验失败：非法 JSON / 非 macOS 拒收，不改表单、不显示未导入提示、不回显原文', () => {
    for (const raw of [
      '{"model_identifier": "Mac15,3", SYNTHETIC-TOKEN',
      JSON.stringify({
        os: 'windows',
        hardware: { manufacturer: 'Synthetic' },
      }),
    ]) {
      ui.values = []
      render()
      ;(find(byText('新建自定义规格')).onClick as () => void)()
      render()
      ;(
        find((p) => p.id === 'custom-spec-import').onChange as (
          e: unknown
        ) => void
      )({
        target: { value: raw },
      })
      render()
      ;(find(byText('填入表单')).onClick as () => void)()
      const html = render()
      expect(html).toContain('id="custom-spec-import-error"')
      expect(html).not.toContain('custom-spec-import-ignored')
      expect(html).not.toContain('SYNTHETIC-TOKEN</span>')
      expect(
        find((p) => p.id === 'custom-spec-hw-model_identifier').value
      ).toBe('')
    }
    expect(apiMock).not.toHaveBeenCalled()
  })

  it('非 macOS 回归：切到 Linux 后不显示导入入口，硬件字段换成 PC 字段', () => {
    render()
    ;(find(byText('新建自定义规格')).onClick as () => void)()
    let html = render()
    expect(html).toContain('导入 macOS 特征值')
    ;(
      find((p) => p.label === '自定义规格系统').onChange as (v: string) => void
    )('linux')
    html = render()
    expect(html).not.toContain('导入 macOS 特征值')
    expect(html).not.toContain('custom-spec-import')
    expect(html).toContain('custom-spec-hw-manufacturer')
    expect(html).not.toContain('custom-spec-hw-min_macos')
  })
})
