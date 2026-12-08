import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import { api } from '@/lib/api'
import type {
  AnthropicBrandPreviewRequest,
  AnthropicBrandPreviewResponse,
} from './anthropic-brand'
import type {
  GeminiWafPreviewRequest,
  GeminiWafPreviewResponse,
} from './google-prompt'

/** gateway 真实 2.1.321 模板常量（按槽位时区与模型渲染），不含 billing。 */
export function personaPreviewVarsQueryOptions(
  timezone: string,
  model = 'claude-sonnet-5-5'
) {
  const normalizedModel = model.trim() || 'claude-sonnet-5-5'
  return queryOptions({
    queryKey: [
      'panel',
      'persona',
      'preview-vars',
      timezone,
      normalizedModel,
    ] as const,
    queryFn: () =>
      api<{ vars: Record<string, string> }>(
        `/api/panel/persona/preview-vars?timezone=${encodeURIComponent(timezone)}&model=${encodeURIComponent(normalizedModel)}`
      ),
    staleTime: Infinity,
    placeholderData: keepPreviousData,
  })
}

/** 只读 Dry-Run 预览：使用当前草稿或已保存 WAF 配置模拟清洗结果，不改动线上配置。 */
export function previewGeminiWafSanitizer(body: GeminiWafPreviewRequest) {
  return api<GeminiWafPreviewResponse>(
    '/api/panel/gemini/waf-sanitizer/preview',
    {
      method: 'POST',
      body: JSON.stringify(body),
    }
  )
}

/** 只读 Dry-Run 预览：使用当前草稿或已保存 Anthropic 厂牌与开源模型清洗配置模拟清洗结果，不改动线上配置。 */
export function previewAnthropicBrandSanitizer(
  body: AnthropicBrandPreviewRequest
) {
  return api<AnthropicBrandPreviewResponse>(
    '/api/panel/anthropic/brand-sanitizer/preview',
    {
      method: 'POST',
      body: JSON.stringify(body),
    }
  )
}
