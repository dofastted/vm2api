import {
  DEFAULT_COUNT_TOKENS_MODE,
  SESSION_IDLE_TTL_SECONDS_DEFAULT,
  SESSION_IDLE_TTL_SECONDS_MAX,
  SESSION_IDLE_TTL_SECONDS_MIN,
  TOOL_RESULT_PRUNE_CACHE_MIB_DEFAULT,
  TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS,
  type CountTokensMode,
  type ToolResultPruneCacheMib,
} from '@/types/panel-routing'

/** `routing.compatibility.count_tokens`：缺省开，只有显式 false 才关。 */
export function countTokensEnabledFromCompat(
  compat: Record<string, unknown> | undefined
): boolean {
  return compat?.count_tokens !== false
}

/** `routing.compatibility.count_tokens_mode`：固定 local，兼容旧值 calibrated / passthrough 并保存归一化。 */
export function countTokensModeFromCompat(
  _compat: Record<string, unknown> | undefined
): CountTokensMode {
  return DEFAULT_COUNT_TOKENS_MODE
}

/** `routing.compatibility.cch_enabled`：缺省开，只有显式 false 才关。 */
export function cchEnabledFromCompat(
  compat: Record<string, unknown> | undefined
): boolean {
  return compat?.cch_enabled !== false
}
/** `routing.compatibility.cc_entrypoint`：只有显式 sdk-cli 离开 cli 缺省。 */
export function ccEntrypointFromCompat(
  compat: Record<string, unknown> | undefined
): 'sdk-cli' | 'cli' {
  return compat?.cc_entrypoint === 'sdk-cli' ? 'sdk-cli' : 'cli'
}

/** `routing.compatibility.thinking_display`：缺省 summarized，显式 passthrough 才关。 */
export function thinkingDisplayFromCompat(
  compat: Record<string, unknown> | undefined
): 'summarized' | 'passthrough' {
  return compat?.thinking_display === 'passthrough'
    ? 'passthrough'
    : 'summarized'
}

/** `routing.compatibility.preserve_pruned_tool_results`：缺省关，显式 true 才开。 */
export function preservePrunedToolResultsFromCompat(
  compat: Record<string, unknown> | undefined
): boolean {
  return compat?.preserve_pruned_tool_results === true
}

/** `routing.compatibility.tool_result_prune_cache_mib`：16 / 32 / 64 / 128，缺省 32。 */
export function toolResultPruneCacheMibFromCompat(
  compat: Record<string, unknown> | undefined
): ToolResultPruneCacheMib {
  const value = compat?.tool_result_prune_cache_mib
  if (
    typeof value === 'number' &&
    (TOOL_RESULT_PRUNE_CACHE_MIB_OPTIONS as readonly number[]).includes(value)
  ) {
    return value as ToolResultPruneCacheMib
  }
  return TOOL_RESULT_PRUNE_CACHE_MIB_DEFAULT
}

/** `routing.inference.session_idle_ttl_seconds`：kernel 原生 sticky 槽空闲，默认 600。 */
export function sessionIdleTtlFromInference(
  inference: Record<string, unknown> | undefined
): number {
  const n = Number(inference?.session_idle_ttl_seconds)
  if (
    !Number.isInteger(n) ||
    n < SESSION_IDLE_TTL_SECONDS_MIN ||
    n > SESSION_IDLE_TTL_SECONDS_MAX
  ) {
    return SESSION_IDLE_TTL_SECONDS_DEFAULT
  }
  return n
}
