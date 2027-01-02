import { queryOptions } from '@tanstack/react-query'
import type {
  ClaudeTranslationConfig,
  ClaudeTranslationPlugin,
  OpenAiDegradedConfig,
  PluginDetail,
  PluginDetailResponse,
  PluginListResponse,
  DubiasRunResponse,
  PluginRunResponse,
  ProbeAudioKind,
  ThinkingSignaturePlugin,
  ThinkingSignatureSelfTestReport,
} from '@/types/panel-plugins'
import { api } from '@/lib/api'

export const PLUGINS_REFETCH_MS = 15_000

export function pluginsListQueryOptions() {
  return queryOptions({
    queryKey: ['panel', 'plugins'],
    queryFn: () => api<PluginListResponse>('/api/panel/plugins'),
    refetchInterval: PLUGINS_REFETCH_MS,
  })
}

export function pluginDetailQueryOptions(id: string, runsLimit = 50) {
  return queryOptions({
    queryKey: ['panel', 'plugins', id, runsLimit],
    queryFn: () =>
      api<PluginDetailResponse>(
        `/api/panel/plugins/${encodeURIComponent(id)}?runs_limit=${runsLimit}`
      ),
    enabled: Boolean(id),
    refetchInterval: PLUGINS_REFETCH_MS,
  })
}

export function updatePlugin(
  id: string,
  payload: { enabled?: boolean; config?: Partial<OpenAiDegradedConfig> }
) {
  return api<PluginDetail>(`/api/panel/plugins/${encodeURIComponent(id)}`, {
    method: 'PUT',
    body: JSON.stringify(payload),
  })
}

export type ClaudeTranslationPatch = Partial<
  Omit<
    ClaudeTranslationConfig,
    'has_key' | 'key_source' | 'key_locked' | 'can_store'
  >
> & {
  api_key?: string
  clear_key?: boolean
}

export function updateClaudeTranslation(
  id: string,
  payload: ClaudeTranslationPatch
) {
  return api<ClaudeTranslationPlugin>(
    `/api/panel/plugins/${encodeURIComponent(id)}`,
    {
      method: 'PUT',
      body: JSON.stringify(payload),
    }
  )
}

export type ClaudeTranslationPreview = ClaudeTranslationPatch &
  ({ action: 'connect' } | { action: 'preview'; text: string })

export type ClaudeTranslationPreviewReply = {
  plugin_id: string
  text: string
  skipped: boolean
}

export function previewClaudeTranslation(
  id: string,
  body: ClaudeTranslationPreview
) {
  return api<ClaudeTranslationPreviewReply>(
    `/api/panel/plugins/${encodeURIComponent(id)}/run`,
    {
      method: 'POST',
      body: JSON.stringify(body),
    }
  )
}

export function runPlugin(id: string, vmId?: string) {
  return api<PluginRunResponse>(
    `/api/panel/plugins/${encodeURIComponent(id)}/run`,
    {
      method: 'POST',
      body: JSON.stringify(vmId ? { vm_id: vmId } : {}),
    }
  )
}

export function recoverPluginSlot(id: string, vmId: string) {
  return api<{
    plugin_id: string
    vm_id: string
    recovered: boolean
    was_restricted: boolean
  }>(`/api/panel/plugins/${encodeURIComponent(id)}/recover`, {
    method: 'POST',
    body: JSON.stringify({ vm_id: vmId }),
  })
}

const audioPath = (id: string) =>
  `/api/panel/plugins/${encodeURIComponent(id)}/audio`

export function pluginAudioQueryOptions(
  id: string,
  kind: ProbeAudioKind,
  version: string
) {
  return queryOptions({
    queryKey: ['panel', 'plugin-audio', id, kind, version],
    queryFn: () => api<{ data_url: string }>(`${audioPath(id)}?kind=${kind}`),
    staleTime: Infinity,
  })
}

export function uploadPluginAudio(
  id: string,
  body: {
    answer: string
    prompt: string
    data?: string
    filename?: string
  }
) {
  return api<PluginDetail>(audioPath(id), {
    method: 'PUT',
    body: JSON.stringify(body),
  })
}

export function deletePluginAudio(id: string) {
  return api<PluginDetail>(audioPath(id), { method: 'DELETE' })
}

export function setPelicanManualVerdict(
  vmId: string,
  verdict: 'normal' | 'degraded' | 'clear',
  syncOpenAiDegraded: boolean
) {
  return api<PluginDetail>('/api/panel/plugins/pelican-bicycle', {
    method: 'PUT',
    body: JSON.stringify({
      manual_verdict: {
        vm_id: vmId,
        verdict,
        sync_openai_degraded: syncOpenAiDegraded,
      },
    }),
  })
}

export function runDubiasPlugin(vmId?: string, onlyUntested = false) {
  return api<DubiasRunResponse>('/api/panel/plugins/dubias-fingerprint/run', {
    method: 'POST',
    body: JSON.stringify(
      vmId ? { vm_id: vmId } : onlyUntested ? { only_untested: true } : {}
    ),
  })
}

export type ThinkingSignatureUpdatePayload = {
  enabled?: boolean
  strip_unencrypted_inbound?: boolean
  config?: { strip_unencrypted_inbound?: boolean }
  action?: 'generate_key' | 'rotate_key' | 'prune_retired_keys'
}

export function updateThinkingSignaturePlugin(
  payload: ThinkingSignatureUpdatePayload
) {
  return api<ThinkingSignaturePlugin>(
    '/api/panel/plugins/anthropic-thinking-signature',
    {
      method: 'PUT',
      body: JSON.stringify(payload),
    }
  )
}

export function runThinkingSignatureSelfTest() {
  return api<{
    plugin_id: string
    report: ThinkingSignatureSelfTestReport
  }>('/api/panel/plugins/anthropic-thinking-signature/run', {
    method: 'POST',
    body: JSON.stringify({}),
  })
}

export function setDubiasManualVerdict(
  vmId: string,
  verdict: 'normal' | 'degraded' | 'clear',
  syncOpenAiDegraded = true
) {
  return api<PluginDetail>('/api/panel/plugins/dubias-fingerprint', {
    method: 'PUT',
    body: JSON.stringify({
      manual_verdict: {
        vm_id: vmId,
        verdict,
        sync_openai_degraded: syncOpenAiDegraded,
      },
    }),
  })
}
