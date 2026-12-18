import type { Vm } from '@/types/panel-vm'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { FleetPulse } from './fleet-pulse'

describe('fleet today cost wording', () => {
  it('names the Shanghai-calendar spend as Beijing time', () => {
    const html = renderToStaticMarkup(
      <FleetPulse
        vms={[
          {
            id: 'vm-01',
            account_uuid: 'same',
            today_cost: 1.25,
            window_7d_cost: 4.5,
            lifetime_usage: { cost: 18.75, tokens: 200 },
          },
          {
            id: 'vm-02',
            account_uuid: 'same',
            lifetime_usage: { cost: 18.75, tokens: 200 },
          },
        ]}
        filter='all'
        onFilter={() => undefined}
      />
    )

    expect(html).toContain('今日消耗 · 北京时间')
    expect(html).toContain('$1.25')
    expect(html).not.toContain('>今日消耗<')
    expect(html).toContain('7 天窗口余量')
    expect(html).toContain('全周期总消耗 $18.75')
    expect(html).not.toContain('$4.50')
    expect(html).toContain('7 天窗口成败')
    expect(html).not.toContain('7d 余量分布')
    expect(html).not.toContain('7D 成败')
  })

  it('renders only two top-level zones (可用 / 不可用) with inline restricted count inside 可用', () => {
    const html = renderToStaticMarkup(
      <FleetPulse
        vms={[
          {
            id: 'vm-ok',
            has_token: true,
            availability_state: 'available',
            restricted: false,
          } as Vm,
          {
            id: 'vm-res',
            has_token: true,
            availability_state: 'available',
            restricted: true,
            restrict_reasons: ['rate_limited_429'],
          } as Vm,
          {
            id: 'vm-off',
            has_token: true,
            availability_state: 'unavailable',
            schedule_state: 'off',
            schedulable: false,
          } as Vm,
        ]}
        filter='all'
        onFilter={() => undefined}
      />
    )
    expect(html).toContain('可用（含受限 1）')
    expect(html).toContain('>不可用</span>')
    expect(html).not.toContain('>受限</span>')
    expect(html).not.toContain('>额度耗尽</span>')
  })

  it('uses a compact 2-column grid on mobile while keeping the xl 10-column layout', () => {
    const html = renderToStaticMarkup(
      <FleetPulse
        vms={[{ id: 'vm-01', today_cost: 1.25 } as Vm]}
        filter='all'
        onFilter={() => undefined}
      />
    )
    expect(html).toContain('grid-cols-2')
    expect(html).toContain('xl:grid-cols-10')
    expect(html).toContain('p-2.5')
    expect(html).toContain('sm:p-3.5')
  })
})
