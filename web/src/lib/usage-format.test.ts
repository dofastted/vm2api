import { describe, expect, it } from 'vitest'
import { fmtUsd } from './format'
import {
  calculateOutputRate,
  formatCurrency,
  formatDuration,
  formatTokenAmount,
  isNonBillingEndpoint,
} from './usage-format'

describe('formatTokenAmount', () => {
  it('follows hub token.ts thresholds', () => {
    expect(formatTokenAmount(null)).toBe('-')
    expect(formatTokenAmount(undefined)).toBe('-')
    expect(formatTokenAmount(999)).toBe('999')
    expect(formatTokenAmount(1500)).toBe('1.5K')
    expect(formatTokenAmount(12_345)).toBe('12.35K')
    expect(formatTokenAmount(2_500_000)).toBe('2.5M')
  })
})

describe('formatCurrency', () => {
  it.each([
    [77971.41283746, '$77,971.41'],
    [12.3456789, '$12.35'],
    [0.0099999, '$0.01'],
    [0.00185184, '$0.00185'],
    [0.007215, '$0.00722'],
    [0.00000001, '$0.00000001'],
    [0, '$0.00'],
    [-12.3456789, '$-12.35'],
    [-0.00185184, '$-0.00185'],
  ] as const)('formats %s consistently on all summaries', (value, expected) => {
    expect(formatCurrency(value)).toBe(expected)
    expect(fmtUsd(value)).toBe(expected)
    expect(fmtUsd(value, 2)).toBe(expected)
  })

  it('keeps six digits in log rows and eight in settlement details', () => {
    expect(formatCurrency(0.00185184, 6)).toBe('$0.001852')
    expect(formatCurrency(0.00185184, 8)).toBe('$0.00185184')
    expect(formatCurrency(0.00000001, 6)).toBe('$0.00000001')
  })

  it('prefixes $ with fixed digits and treats null as 0', () => {
    expect(formatCurrency(1.5)).toBe('$1.50')
    expect(formatCurrency(0.0123456, 6)).toBe('$0.012346')
    expect(formatCurrency(1234.5)).toBe('$1,234.50')
    expect(formatCurrency(null)).toBe('$0.00')
  })
})

describe('formatDuration', () => {
  it('switches to seconds at 1000ms', () => {
    expect(formatDuration(null)).toBe('-')
    expect(formatDuration(850)).toBe('850ms')
    expect(formatDuration(1234)).toBe('1.23s')
    expect(formatDuration(-5)).toBe('-')
    expect(formatDuration(Number.NaN)).toBe('-')
  })
})

describe('output rate', () => {
  it('divides output tokens by the measured generation window', () => {
    expect(calculateOutputRate(100, 2000)).toBe(50)
    expect(calculateOutputRate(621, 15488)?.toFixed(1)).toBe('40.1')
  })

  it('stays unavailable without a measured positive window', () => {
    expect(calculateOutputRate(621, null)).toBeNull()
    expect(calculateOutputRate(621, 0)).toBeNull()
    expect(calculateOutputRate(621, -8)).toBeNull()
    expect(calculateOutputRate(621, Number.POSITIVE_INFINITY)).toBeNull()
    expect(calculateOutputRate(0, 15488)).toBeNull()
    expect(calculateOutputRate(Number.NaN, 15488)).toBeNull()
  })
})

describe('isNonBillingEndpoint', () => {
  it('matches count_tokens and compact with trailing slash tolerance', () => {
    expect(isNonBillingEndpoint('/v1/messages/count_tokens/')).toBe(true)
    expect(isNonBillingEndpoint('/v1/responses/compact')).toBe(true)
    expect(isNonBillingEndpoint('/v1/messages')).toBe(false)
    expect(isNonBillingEndpoint(null)).toBe(false)
  })
})
