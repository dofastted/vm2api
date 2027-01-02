import { describe, expect, it } from 'vitest'
import { bootOutcome, resetNotice } from './start-and-reset'

describe('bootOutcome', () => {
  it('warns when the container started but the kernel did not', () => {
    const out = bootOutcome({
      vm: { schedulable: true },
      boot: { ok: true, rust_ok: false, rust: { error: 'health timeout' } },
    })
    expect(out.ok).toBe(false)
    expect(out.message).toContain('内核未就绪')
    expect(out.message).toContain('health timeout')
  })

  it('reports success and whether scheduling came back on', () => {
    expect(
      bootOutcome({ vm: { schedulable: true }, boot: { rust_ok: true } })
    ).toEqual({ ok: true, message: '已开机，调度已开启' })
    expect(
      bootOutcome({ vm: { schedulable: false }, boot: { rust_ok: true } })
    ).toEqual({ ok: true, message: '已开机' })
  })

  it('treats a skipped kernel (rust_ok missing) as success', () => {
    expect(bootOutcome({}).ok).toBe(true)
    expect(bootOutcome(undefined).ok).toBe(true)
  })
})

describe('reset start wording', () => {
  it('warns when the rebuilt slot failed to start', () => {
    expect(resetNotice('keep', 'slot-1', { runtime: { ok: false } })).toEqual({
      level: 'warning',
      message: '槽位已重建，但启动失败，当前已停止',
    })
    expect(resetNotice('keep', 'slot-1', { runtime: { ok: true } })).toEqual({
      level: 'success',
      message: '已保留原数据重建 slot-1',
    })
  })
})
