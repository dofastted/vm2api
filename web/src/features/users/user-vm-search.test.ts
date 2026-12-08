import { describe, expect, it } from 'vitest'
import {
  USER_VM_PAGE_SIZE_DEFAULT,
  userVmPageOf,
  validateUsersSearch,
} from './user-vm-search'

describe('users page search params', () => {
  it('keeps only valid values', () => {
    expect(
      validateUsersSearch({ view: 'vms', page: '3', size: '100', q: ' alice ' })
    ).toEqual({ view: 'vms', page: 3, size: 100, q: 'alice' })
  })

  it('drops unknown views, bad pages and sizes outside 50/100/200', () => {
    expect(
      validateUsersSearch({ view: 'other', page: '0', size: '70', q: '  ' })
    ).toEqual({})
    expect(validateUsersSearch({ page: 'x', size: 'abc' })).toEqual({})
  })

  it('defaults to page 1 and 50 per page', () => {
    expect(USER_VM_PAGE_SIZE_DEFAULT).toBe(50)
    expect(userVmPageOf({})).toEqual({ page: 1, size: 50, q: '' })
    expect(userVmPageOf({ page: 2, size: 200, q: 'vm' })).toEqual({
      page: 2,
      size: 200,
      q: 'vm',
    })
  })
})
