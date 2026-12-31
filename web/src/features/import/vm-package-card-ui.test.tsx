import type { ElementType } from 'react'
import type * as JsxDevRuntime from 'react/jsx-dev-runtime'
import type * as JsxRuntime from 'react/jsx-runtime'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { vmCreateOptionsQueryOptions } from '@/features/vm/queries'
import { AccountImportFlow } from './account-import-flow'
import {
  applyAuthExchangeToForm,
  INITIAL_ACCOUNT_IMPORT_FORM,
} from './account-import-model'
import { VmPackageImportCard } from './vm-package-card'

/**
 * 组件级：真实渲染「导入 JSON 包」卡片 → 粘贴包 → 在「模拟计算机系统」里选 → 点创建，
 * 核对发到 /api/panel/vms/package 的请求体。没有 jsdom：SSR 渲染 + 记录 JSX props 调用真实回调。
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

let qc: QueryClient
function render() {
  ui.cursor = 0
  ui.nodes = []
  return renderToStaticMarkup(
    <QueryClientProvider client={qc}>
      <VmPackageImportCard />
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
const osPicker = (p: Record<string, unknown>) =>
  p.label === '导入包模拟计算机系统' && typeof p.onChange === 'function'
const createButton = (p: Record<string, unknown>) =>
  typeof p.onClick === 'function' &&
  /创建槽位|导入并创建/.test(textOf(p.children))

function paste(doc: unknown) {
  render()
  const textarea = find(
    (p) => p.placeholder === '把 vm2api-vm-package 贴在这里'
  )
  ;(textarea.onChange as (e: unknown) => void)({
    target: { value: JSON.stringify(doc) },
  })
  return render()
}
async function submitted() {
  ;(find(createButton).onClick as () => void)()
  await vi.waitFor(() => expect(apiMock).toHaveBeenCalledTimes(1))
  const [url, init] = apiMock.mock.calls[0] as [
    string,
    { method: string; body: string },
  ]
  expect(url).toBe('/api/panel/vms/package')
  expect(init.method).toBe('POST')
  return JSON.parse(init.body)
}

const claudePkg = (vm: Record<string, unknown> = {}, extra = {}) => ({
  type: 'vm2api-vm-package',
  version: 2,
  vm: { platform: 'anthropic', ...vm },
  ...extra,
})

beforeEach(() => {
  apiMock.mockReset()
  apiMock.mockResolvedValue({ vm: { id: 'vm-a-01' } })
  qc = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  qc.setQueryData(vmCreateOptionsQueryOptions().queryKey, {
    vm: {},
    kvm: { ok: true, accel: 'kvm', error: null },
    crag_supported: true,
  } as never)
  ui.active = true
  ui.values = []
})
afterEach(() => {
  ui.active = false
})

describe('导入页组件：3-OS 下线后不渲染模拟计算机系统选择器', () => {
  it('Claude 包：不显示模拟计算机系统选择器，请求体与粘贴的包一致', async () => {
    const doc = claudePkg({ name: '合成槽' })
    const html = paste(doc)
    expect(html).not.toContain('模拟计算机系统')
    expect(ui.nodes.some((n) => osPicker(n.props))).toBe(false)
    expect(await submitted()).toEqual(doc)
  })

  it('带历史 macOS 字段的旧包：不显示选择器，安全提交由后端归一到 Linux', async () => {
    const doc = claudePkg({ computer_os: 'macos', target_computer_os: 'macos' })
    const html = paste(doc)
    expect(html).not.toContain('模拟计算机系统')
    expect(ui.nodes.some((n) => osPicker(n.props))).toBe(false)
    expect(await submitted()).toEqual(doc)
  })

  it('GPT 包：不显示系统选择，请求只带原有运行形态', async () => {
    const doc = {
      type: 'vm2api-vm-package',
      version: 1,
      vm: { id: 'vm-c-01', platform: 'openai', family: 'codex' },
      credential: { platform: 'openai', accounts: [] },
    }
    const html = paste(doc)
    expect(html).not.toContain('导入包模拟计算机系统')
    expect(ui.nodes.some((n) => osPicker(n.props))).toBe(false)
    const body = await submitted()
    expect(body.runtime_type).toBe('host')
    expect('computer_os' in body.vm).toBe(false)
  })

  it('自带指纹的包：不显示系统选择，请求体原样', async () => {
    const doc = claudePkg(
      {},
      { environment: { fingerprint: { hostname: 'synthetic-host' } } }
    )
    paste(doc)
    expect(ui.nodes.some((n) => osPicker(n.props))).toBe(false)
    expect(await submitted()).toEqual(doc)
  })

  it('校验失败：非法 JSON 不发请求', () => {
    render()
    ;(
      find((p) => p.placeholder === '把 vm2api-vm-package 贴在这里')
        .onChange as (e: unknown) => void
    )({ target: { value: '{"type": "vm2api-vm-package",' } })
    const html = render()
    expect(html).toContain('JSON 还不是一份完整的包')
    expect(ui.nodes.some((n) => osPicker(n.props))).toBe(false)
    ;(find(createButton).onClick as () => void)()
    render()
    expect(apiMock).not.toHaveBeenCalled()
  })

  it('账号导入工作台可渲染 OAuth 自动填充与实时预览卡', () => {
    ui.active = false
    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <AccountImportFlow />
      </QueryClientProvider>
    )
    expect(html).toContain('OAuth 认证自动填充')
    expect(html).toContain('手动输入配置')
    expect(html).toContain('账号配置细节')
    expect(html).toContain('即将写入的调度与闸门配置')
    expect(html).toContain('创建并导入账号')
  })

  it.each([{ proxy_id: 'px-old' }, { proxy: { id: 'px-old' } }])(
    'only warns on a changed exit after OAuth exchange (%j)',
    (binding) => {
      qc.setQueryData(['panel', 'vms'], {
        items: [{ id: 'vm-a', name: 'Slot A', ...binding }],
      })
      const form = applyAuthExchangeToForm(
        {
          ...INITIAL_ACCOUNT_IMPORT_FORM,
          targetMode: 'existing',
          targetVmId: 'vm-a',
        },
        {
          platform: 'anthropic',
          credential_kind: 'oauth',
          draft_id: 'draft-a',
          expires_at: Date.now() + 60000,
          profile: { proxy_id: 'px-old' },
        }
      )
      const page = (proxyId: string) => {
        ui.values = [{ ...form, proxyId }]
        ui.cursor = 0
        return renderToStaticMarkup(
          <QueryClientProvider client={qc}>
            <AccountImportFlow />
          </QueryClientProvider>
        )
      }
      expect(form.proxyId).toBe('px-old')
      expect(page(form.proxyId)).not.toContain('提交时会更换')
      expect(page('')).not.toContain('提交时会更换')
      expect(page('px-new')).toContain('提交时会更换 Slot A 的出口代理')
    }
  )
})
