import { describe, expect, it } from 'vitest'
import {
  ccEntrypointFromCompat,
  cchEnabledFromCompat,
  preservePrunedToolResultsFromCompat,
  preserveThinkingSignaturesFromCompat,
  toolResultPruneCacheMibFromCompat,
} from './protocol-authority'

describe('ccEntrypointFromCompat', () => {
  it('defaults to cli when unset', () => {
    expect(ccEntrypointFromCompat(undefined)).toBe('cli')
    expect(ccEntrypointFromCompat({})).toBe('cli')
  })

  it('honors explicit sdk-cli', () => {
    expect(ccEntrypointFromCompat({ cc_entrypoint: 'sdk-cli' })).toBe('sdk-cli')
  })
})

describe('cchEnabledFromCompat', () => {
  it('disables CCH assignment for explicit false', () => {
    expect(cchEnabledFromCompat({ cch_enabled: false })).toBe(false)
    expect(cchEnabledFromCompat(undefined)).toBe(true)
  })
})

describe('tool call history pruning cache settings', () => {
  it('defaults preserve_pruned_tool_results to false and honors explicit true', () => {
    expect(preservePrunedToolResultsFromCompat(undefined)).toBe(false)
    expect(preservePrunedToolResultsFromCompat({})).toBe(false)
    expect(
      preservePrunedToolResultsFromCompat({
        preserve_pruned_tool_results: true,
      })
    ).toBe(true)
  })

  it('defaults preserve_thinking_signatures to false and honors explicit true', () => {
    expect(preserveThinkingSignaturesFromCompat(undefined)).toBe(false)
    expect(preserveThinkingSignaturesFromCompat({})).toBe(false)
    expect(
      preserveThinkingSignaturesFromCompat({
        preserve_thinking_signatures: false,
      })
    ).toBe(false)
    expect(
      preserveThinkingSignaturesFromCompat({
        preserve_thinking_signatures: true,
      })
    ).toBe(true)
  })

  it('defaults tool_result_prune_cache_mib to 32 and accepts 16/32/64/128 only', () => {
    expect(toolResultPruneCacheMibFromCompat(undefined)).toBe(32)
    expect(toolResultPruneCacheMibFromCompat({})).toBe(32)
    for (const mib of [16, 32, 64, 128] as const) {
      expect(
        toolResultPruneCacheMibFromCompat({ tool_result_prune_cache_mib: mib })
      ).toBe(mib)
    }
    for (const bad of [0, 8, 24, 256, '64', true, null]) {
      expect(
        toolResultPruneCacheMibFromCompat({ tool_result_prune_cache_mib: bad })
      ).toBe(32)
    }
  })
})
