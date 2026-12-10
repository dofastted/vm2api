import { describe, expect, it } from 'vitest'
import { vmIdOf } from './vm-name'

describe('vmIdOf', () => {
  it('maps numeric names and legacy vm-NN to vm-NN', () => {
    expect(vmIdOf('7')).toBe('vm-07')
    expect(vmIdOf('vm-12')).toBe('vm-12')
  })

  it('keeps slot codes and ascii names, dropping illegal characters', () => {
    expect(vmIdOf('vm-a-03')).toBe('vm-a-03')
    expect(vmIdOf('user@example.com')).toBe('userexamplecom')
    expect(vmIdOf('Lay-01')).toBe('Lay-01')
  })

  it('never yields an id that starts with - or _', () => {
    expect(vmIdOf('张三-ab')).toBe('ab')
    expect(vmIdOf('__x')).toBe('x')
  })

  it('leaves the id to the server when nothing usable is left', () => {
    expect(vmIdOf('张三-1')).toBe('')
    expect(vmIdOf('张三')).toBe('')
  })
})
