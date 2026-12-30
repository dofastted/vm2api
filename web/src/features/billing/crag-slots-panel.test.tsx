import type { ButtonHTMLAttributes, ComponentProps, ReactNode } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  ApiError,
  getVmKernelSwitch,
  startVmKernelSwitch,
  type VmKernelSwitchJob,
} from '@/lib/api'
import type { CragHostStatus } from '@/features/vm/queries'
import type { ShopContext } from './crag-shop'
import type { CragShopSlots, SwitchResult } from './crag-shop-slots'
import CragSlotsPanel from './crag-slots-panel'

type ConfirmProps = ComponentProps<
  typeof import('@/components/confirm-dialog').ConfirmDialog
>
type Check = {
  id: string
  checked: boolean
  disabled?: boolean
  onCheckedChange: (checked: boolean) => void
}

const state = vi.hoisted(() => ({
  values: [] as unknown[],
  cursor: 0,
  slots: {} as { data?: unknown; isError?: boolean; error?: unknown },
  nodes: undefined as unknown,
  gemini: undefined as unknown,
  keys: [] as string[],
  results: {} as Record<string, unknown>,
  invalidated: [] as string[],
  buttons: [] as ButtonHTMLAttributes<HTMLButtonElement>[],
  checks: [] as unknown[],
  confirm: undefined as unknown,
}))

vi.mock('react', async (importOriginal) => ({
  ...(await importOriginal<typeof import('react')>()),
  useState: (initial: unknown) => {
    const index = state.cursor++
    if (index >= state.values.length) state.values[index] = initial
    return [
      state.values[index],
      (next: unknown) => {
        state.values[index] =
          typeof next === 'function' ? next(state.values[index]) : next
      },
    ]
  },
}))
vi.mock('@tanstack/react-query', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@tanstack/react-query')>()),
  useQueryClient: () => ({
    setQueryData: (_key: unknown, next: unknown) => {
      state.results = typeof next === 'function' ? next(state.results) : next
    },
    invalidateQueries: async ({ queryKey }: { queryKey: unknown[] }) => {
      state.invalidated.push(queryKey.join('/'))
    },
  }),
  useQuery: ({ queryKey }: { queryKey: unknown[] }) => {
    const key = queryKey.join('/')
    state.keys.push(key)
    if (key.endsWith('switch-results')) return { data: state.results }
    if (key === 'panel/crag-shop/slots')
      return { refetch: vi.fn(), ...state.slots }
    if (key === 'panel/cluster/nodes')
      return { data: state.nodes, refetch: vi.fn() }
    return { data: state.gemini, refetch: vi.fn() }
  },
}))
vi.mock('@tanstack/react-router', () => ({
  Link: ({ children, to }: { children: ReactNode; to: string }) => (
    <a href={to}>{children}</a>
  ),
}))
vi.mock('@/lib/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/api')>()),
  startVmKernelSwitch: vi.fn(),
  getVmKernelSwitch: vi.fn(),
}))
vi.mock('@/components/ui/button', () => ({
  Button: (props: ButtonHTMLAttributes<HTMLButtonElement>) => {
    state.buttons.push(props)
    return <button disabled={props.disabled}>{props.children}</button>
  },
}))
vi.mock('@/components/ui/checkbox', () => ({
  Checkbox: (props: unknown) => {
    state.checks.push(props)
    return null
  },
}))
vi.mock('@/components/confirm-dialog', () => ({
  ConfirmDialog: (props: unknown) => {
    state.confirm = props
    return null
  },
}))

const slots: CragShopSlots = {
  available_seats: 1,
  crag_matched: 1,
  crag_missing: 1,
  cli_node: 2,
  slots: [
    {
      vm_id: 'vm-01',
      name: '主力',
      dataplane: 'crag',
      matched: true,
      license_code: null,
    },
    {
      vm_id: 'vm-02',
      name: null,
      dataplane: 'crag',
      matched: false,
      license_code: null,
    },
    { vm_id: 'vm-05', name: '夜间', dataplane: 'cli-node', switchable: true },
    { vm_id: 'vm-06', name: null, dataplane: 'cli-node', switchable: true },
    { vm_id: 'vm-07', name: null, dataplane: 'cli-node', switchable: false },
  ],
}
const host: CragHostStatus = {
  state: 'active',
  ready: true,
  slot_limit: 2,
  available_seats: 1,
}
const onBuyMore = vi.fn()

function render(
  props: Partial<ComponentProps<typeof CragSlotsPanel>> = {}
): string {
  state.cursor = 0
  state.keys = []
  state.buttons = []
  state.checks = []
  state.confirm = undefined
  return renderToStaticMarkup(
    <CragSlotsPanel
      product='crag-v2'
      isAdmin
      host={host}
      running={2}
      focusSwitch={false}
      ctx={{ orders: [], onBuyMore } as unknown as ShopContext}
      {...props}
    />
  )
}

const confirm = () => state.confirm as ConfirmProps
const checks = () => state.checks as Check[]
const button = (start: string) =>
  state.buttons.find((item) =>
    [item.children].flat().join('').startsWith(start)
  )
function pick(vmId: string, checked = true) {
  checks()
    .find((check) => check.id.endsWith(vmId))
    ?.onCheckedChange(checked)
  return render()
}
const result = (vmId: string) => state.results[vmId] as SwitchResult
const job = (extra: Partial<VmKernelSwitchJob> = {}) =>
  ({ id: 'job-1', status: 'succeeded', ...extra }) as VmKernelSwitchJob

beforeEach(() => {
  state.values = []
  state.slots = { data: slots }
  state.nodes = undefined
  state.gemini = undefined
  state.results = {}
  state.invalidated = []
  onBuyMore.mockReset()
  vi.mocked(startVmKernelSwitch).mockReset()
  vi.mocked(getVmKernelSwitch).mockReset()
})

describe('每个槽的状态', () => {
  it('逐个列出是否匹配，并提示缺几个槽位', () => {
    const html = render()
    expect(html).toContain('主力')
    expect(html.match(/已匹配<\/span>/g)?.length).toBe(1)
    expect(html).toContain('缺槽位')
    expect(html).toContain('不占槽位')
    expect(html).toContain('还有 1 个 CRAG 槽没有槽位')
    button('补 ')?.onClick?.({} as never)
    expect(onBuyMore).toHaveBeenCalledOnce()
  })

  it('显示集群额度分布与本机、各节点在用槽位明细', () => {
    state.nodes = [
      { id: 'n1', label: '东京节点', host: '10.0.1.1' },
      { id: 'n2', label: '新加坡节点', host: '10.0.1.2' },
    ]
    state.slots = {
      data: {
        available_seats: 1,
        crag_matched: 2,
        crag_missing: 1,
        cli_node: 0,
        by_host: [
          {
            host_key: 'local',
            node_id: null,
            crag_matched: 1,
            crag_missing: 0,
            cli_node: 0,
          },
          {
            host_key: 'n1',
            node_id: 'n1',
            crag_matched: 1,
            crag_missing: 1,
            cli_node: 0,
          },
        ],
        slots: [
          {
            vm_id: 'local-1',
            name: '主控槽',
            dataplane: 'crag',
            matched: true,
            license_code: null,
            node_id: null,
            runtime_type: 'docker',
          },
          {
            vm_id: 'remote-kvm-1',
            name: '远端KVM',
            dataplane: 'crag',
            matched: true,
            license_code: null,
            node_id: 'n1',
            runtime_type: 'kvm',
          },
        ],
      },
    }
    const html = render({
      host: { state: 'active', ready: true, slot_limit: 3, available_seats: 1 },
    })
    expect(html).toContain('集群额度分布')
    expect(html).toContain('在主控购买一次')
    expect(html).toContain('本机（主控）')
    expect(html).toContain('东京节点')
    expect(html).toContain('新加坡节点')
    expect(html).toContain('东京节点 · KVM')
    expect(html).toContain('所在机器')
  })

  it.each([
    [403, '只有管理员能查看'],
    [404, '当前后端版本还不能列出'],
    [500, '没有读到每个槽的状态'],
  ])('接口返回 %i 时说明原因，其余内容照常显示', (status, text) => {
    state.slots = { isError: true, error: new ApiError('x', status, 'x') }
    const html = render()
    expect(html).toContain(text)
    expect(html).toContain('槽位到期水位')
    expect(html).toContain('激活记录')
    expect(html).not.toContain('切换到 CRAG')
  })

  it('普通用户只看自己订单的激活记录，不请求管理员接口', () => {
    const html = render({ isAdmin: false, host: undefined })
    expect(html).toContain('由管理员查看')
    expect(html).toContain('激活记录')
    expect(state.keys).toEqual([])
  })

  it('CRAG Gemini 按 OAuth 环境列出，不出现 cli-node 切换', () => {
    state.gemini = {
      environments: [
        { id: 'g-1', auth_method: 'oauth', crag_license: { valid: true } },
        { id: 'g-2', auth_method: 'oauth' },
        { id: 'g-3', auth_method: 'api_key' },
      ],
    }
    const html = render({ product: 'craggemini', host: undefined })
    expect(html).toContain('每个环境的状态')
    expect(html).toContain('已匹配')
    expect(html).toContain('缺槽位')
    expect(html).toContain('API Key')
    expect(html).not.toContain('cli-node')
    expect(state.keys).not.toContain('panel/crag-shop/slots')
  })
})

describe('把 cli-node 槽切换到 CRAG', () => {
  it('默认一个都不选，只列服务端标为可切换的槽', () => {
    render()
    expect(checks().map(({ id }) => id.slice(-5))).toEqual(['vm-05', 'vm-06'])
    expect(checks().every(({ checked }) => !checked)).toBe(true)
    expect(button('先勾选')?.disabled).toBe(true)
  })

  it('勾选后还要确认才会提交，而且只提交勾选的槽', async () => {
    vi.mocked(startVmKernelSwitch).mockResolvedValue(job())
    render()
    pick('vm-05')
    button('切换这 1 个槽')?.onClick?.({} as never)
    render()
    expect(confirm().open).toBe(true)
    expect(renderToStaticMarkup(confirm().desc)).toContain('夜间')
    expect(renderToStaticMarkup(confirm().desc)).not.toContain('vm-06')
    expect(startVmKernelSwitch).not.toHaveBeenCalled()

    confirm().handleConfirm?.()
    await vi.waitFor(() => expect(state.invalidated).toHaveLength(3))
    expect(startVmKernelSwitch).toHaveBeenCalledExactlyOnceWith('vm-05', {
      dataplane: 'crag',
    })
    expect(result('vm-05')).toEqual({ state: 'done', text: '已切换到 CRAG' })
    expect(state.invalidated).toContain('panel/crag-shop/slots')
  })

  it('选得比空闲槽位多时警告，并且不能提交', () => {
    render()
    pick('vm-05')
    const html = pick('vm-06')
    expect(html).toMatch(
      /role="alert"[^>]*>空闲槽位 1 个，已选 2 个。超出 1 个/
    )
    expect(button('切换这 2 个槽')?.disabled).toBe(true)
    expect(confirm().disabled).toBe(true)
    button('补买槽位')?.onClick?.({} as never)
    expect(onBuyMore).toHaveBeenCalledOnce()
    expect(pick('vm-06', false)).not.toContain('role="alert"')
    expect(button('切换这 1 个槽')?.disabled).toBe(false)
  })

  it('空闲数未知时不拦，但说明额度不够会停机', () => {
    state.slots = { data: { ...slots, available_seats: null } }
    render({ host: undefined })
    checks()[0].onCheckedChange(true)
    expect(render({ host: undefined })).toContain('额度不够时，槽切换后会停机')
    expect(button('切换这 1 个槽')?.disabled).toBe(false)
  })

  it('轮询到结束；deferred_start 显示已停机，不当成功', async () => {
    vi.useFakeTimers()
    vi.stubGlobal('window', { setTimeout })
    try {
      vi.mocked(startVmKernelSwitch).mockResolvedValue(
        job({ status: 'running' })
      )
      vi.mocked(getVmKernelSwitch)
        .mockRejectedValueOnce(new TypeError('offline'))
        .mockResolvedValueOnce(job({ status: 'running' }))
        .mockResolvedValueOnce(
          job({ deferred_start: true, deferred_reason: 'slot_limit_reached' })
        )
      render()
      pick('vm-05')
      confirm().handleConfirm?.()
      await vi.advanceTimersByTimeAsync(0)
      expect(result('vm-05').state).toBe('running')
      render()
      // 切换进行中不能再选，也不能再次提交。
      expect(checks().every(({ disabled }) => disabled)).toBe(true)
      await vi.advanceTimersByTimeAsync(6_000)
      expect(getVmKernelSwitch).toHaveBeenCalledTimes(3)
      expect(render()).toContain('已切换但额度不足未启动（槽已停机）')
      expect(startVmKernelSwitch).toHaveBeenCalledOnce()
    } finally {
      vi.unstubAllGlobals()
      vi.useRealTimers()
    }
  })

  it('一个槽撞上 409 不影响下一个', async () => {
    state.slots = { data: { ...slots, available_seats: 2 } }
    vi.mocked(startVmKernelSwitch)
      .mockRejectedValueOnce(
        new ApiError('busy', 409, 'kernel_switch_in_progress')
      )
      .mockResolvedValueOnce(job())
    render()
    pick('vm-05')
    pick('vm-06')
    confirm().handleConfirm?.()
    await vi.waitFor(() => expect(state.invalidated).toHaveLength(3))
    expect(result('vm-05')).toEqual({
      state: 'failed',
      text: '这个槽正在切换内核，请稍后重试。',
    })
    expect(result('vm-06').state).toBe('done')
  })
})
