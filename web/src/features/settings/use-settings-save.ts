import { useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { ApiError, api } from '@/lib/api'
import { dashboardQueryOptions } from '@/features/overview/queries'
import { proxiesQueryOptions } from '@/features/proxies/queries'
import { vmsListQueryOptions } from '@/features/vm/queries'
import {
  ACCOUNT_KEYS,
  GEMINI_CONFIG_KEY,
  GOOGLE_AI_PLAN_STATUS_KEY,
  backupConfigQueryOptions,
  clientReleasesQueryOptions,
  geminiDaemonStatusQueryOptions,
  healthProbeQueryOptions,
  notifyQueryOptions,
  outboundProfileQueryOptions,
  patchGeminiConfig,
  routingQueryOptions,
  updatePanelRouting,
} from './queries'
import type { ScopeId } from './registry'
import type { SaveFailure } from './settings-bar'
import type { ScopeResult } from './settings-context'
import {
  requestKind,
  saveOutcome,
  type Obj,
  type OwnSource,
  type RoutingReceipt,
  type SaveRequests,
  type SavedPart,
} from './settings-model'

/** 单独接口的保存。返回要让用户知道的话。 */
const SAVE_OWN: Record<OwnSource, (body: Obj) => Promise<string[]>> = {
  gemini: async (body) => {
    const wanted = body.telemetry_enabled === true
    const data = await patchGeminiConfig(wanted)
    return data.telemetry_enabled === wanted
      ? []
      : ['遥测开关没有变成你选的值，请刷新后查看。']
  },
  forward: async (body) => {
    await api('/api/panel/gemini/google-ai-plan/config', {
      method: 'PUT',
      body: JSON.stringify(body),
    })
    return []
  },
  proxies: async (body) => {
    const data = await api<{
      egress?: { ok: boolean; proxy_id: string; vm_id?: string }[]
    }>('/api/panel/proxies/config', {
      method: 'PUT',
      body: JSON.stringify(body),
    })
    const failed = (data.egress ?? []).filter((exit) => !exit.ok)
    return failed.length
      ? [
          `${failed.length} 个出口没有同步：${failed
            .map((exit) => exit.vm_id || exit.proxy_id)
            .join('、')}。恢复节点连接后再保存一次。`,
        ]
      : []
  },
  backup: async (body) => {
    await api('/api/panel/backups/config', {
      method: 'PUT',
      body: JSON.stringify(body),
    })
    return []
  },
}

/** 按前缀刷新：遥测开关和转发设置也显示在 Google 账号列表里。 */
const OWN_KEYS: Record<OwnSource, readonly (readonly unknown[])[]> = {
  gemini: [GEMINI_CONFIG_KEY, ['panel', 'gemini-environments']],
  forward: [GOOGLE_AI_PLAN_STATUS_KEY],
  proxies: [
    proxiesQueryOptions().queryKey,
    vmsListQueryOptions().queryKey,
    ['panel', 'vm'],
  ],
  backup: [backupConfigQueryOptions().queryKey],
}

function failureText(error: unknown): string {
  if (!(error instanceof ApiError) || error.status === 0) {
    return '服务器没有响应，改动还在，可以重试。'
  }
  if (
    /config_missing|kernel_start_failed|wrap_cli_missing/i.test(error.message)
  ) {
    return '内核文件缺失，先到内核页拉取后再保存。'
  }
  return `${error.message}。改动还在。`.replace('。。', '。')
}

export type SavedResult = ScopeResult & {
  parts: SavedPart[]
  ownNotes: string[]
  requests: Pick<SaveRequests, 'routing' | 'capacity'>
}

export function useSettingsSave({
  onSaved,
  onCapacitySaved,
}: {
  /** 每存成一部分就调用一次，后面的失败不影响已存下的。 */
  onSaved: (scope: ScopeId, saved: Record<string, unknown>) => void
  onCapacitySaved: (scope: ScopeId) => void
}) {
  const qc = useQueryClient()
  const [saving, setSaving] = useState<ScopeId | null>(null)
  const [results, setResults] = useState<Partial<Record<ScopeId, SavedResult>>>(
    {}
  )
  const [failures, setFailures] = useState<
    Partial<Record<ScopeId, SaveFailure>>
  >({})

  const put = async (body: Obj): Promise<RoutingReceipt> => {
    const receipt = await updatePanelRouting(body)
    const { queryKey } = routingQueryOptions()
    // 正在路上的旧读取不能盖掉刚保存的值。
    await qc.cancelQueries({ queryKey })
    const {
      // 回执的 applied 含这一家的宿主同步结果，不代表其他厂牌。
      applied: _applied,
      ws_warm_reload: _warm,
      gemini_sync: _sync,
      kernel_persona: _persona,
      telemetry_sync: _telemetry,
      capacity_stats: _stats,
      ...doc
    } = receipt
    qc.setQueryData<Obj>(queryKey, (old) => ({ ...old, ...doc }))
    return receipt
  }

  const refresh = (paths: string[]) => {
    const has = (prefix: string) =>
      paths.some((path) => path.startsWith(prefix))
    const keys: (readonly unknown[])[] = [
      routingQueryOptions().queryKey,
      dashboardQueryOptions().queryKey,
    ]
    if (has('compatibility.')) {
      keys.push(
        outboundProfileQueryOptions().queryKey,
        clientReleasesQueryOptions().queryKey
      )
    }
    if (has('notify.')) keys.push(notifyQueryOptions().queryKey)
    if (has('health_probe.')) keys.push(healthProbeQueryOptions().queryKey)
    if (has('gemini.') || has('vendors.google.')) {
      keys.push(geminiDaemonStatusQueryOptions().queryKey)
    }
    for (const path of paths) {
      const kind = requestKind(path)
      keys.push(
        ...(kind === 'routing' || kind === 'capacity'
          ? ACCOUNT_KEYS
          : OWN_KEYS[kind])
      )
    }
    return Promise.all(
      keys.map((queryKey) => qc.invalidateQueries({ queryKey }))
    )
  }

  const save = async (
    scope: ScopeId,
    requests: SaveRequests,
    submitted: Record<string, unknown>
  ) => {
    const pick = (kind: ReturnType<typeof requestKind>) =>
      Object.fromEntries(
        Object.entries(submitted).filter(([path]) => requestKind(path) === kind)
      )
    const parts: SavedPart[] = []
    const ownNotes: string[] = []
    const done: string[] = []
    const accept = (saved: Record<string, unknown>) => {
      done.push(...Object.keys(saved))
      onSaved(scope, saved)
    }
    setSaving(scope)
    setFailures((all) => ({ ...all, [scope]: undefined }))
    setResults((all) => ({ ...all, [scope]: undefined }))
    let failure: SaveFailure | undefined
    try {
      // 一项一项来：回执各自对应自己的请求。
      for (const kind of ['routing', 'capacity'] as const) {
        const body = requests[kind]
        if (!body) continue
        const saved = pick(kind)
        parts.push({ submitted: saved, receipt: await put(body) })
        accept(saved)
      }
      for (const [source, body] of Object.entries(requests.own)) {
        ownNotes.push(...(await SAVE_OWN[source as OwnSource](body)))
        accept(pick(source as OwnSource))
      }
    } catch (error) {
      failure = { message: failureText(error), savedCount: done.length }
    }
    // 先读回服务器的值再报结果；容量冲突（409）时也要换成最新的。
    await refresh(done)
    setSaving(null)
    if (failure) {
      setFailures((all) => ({ ...all, [scope]: failure }))
      return
    }
    const outcome = saveOutcome(scope, parts, ownNotes)
    setResults((all) => ({
      ...all,
      [scope]: { outcome, submitted, parts, ownNotes, requests },
    }))
    if (requests.capacity && outcome.kind === 'applied') onCapacitySaved(scope)
  }

  /**
   * 没生效时重新读一次网关。Google 宿主有没有同步，读取接口不说，
   * 只能把同样的值再交一次，看新的回执。
   */
  const recheck = async (scope: ScopeId) => {
    const result = results[scope]
    if (!result) return
    if (scope === 'google' && result.outcome.kind === 'partial') {
      const { routing, capacity } = result.requests
      await save(
        scope,
        {
          routing,
          capacity: capacity && {
            ...capacity,
            expected_defaults: capacity.capacity_defaults,
          },
          own: {},
        },
        Object.fromEntries(
          Object.entries(result.submitted).filter(
            ([path]) => !path.startsWith('@')
          )
        )
      )
      return
    }
    setSaving(scope)
    try {
      const receipt =
        scope === 'openai' &&
        (result.outcome.kind === 'partial' ||
          result.parts.some((part) => part.receipt.ws_warm_reload))
          ? await put({
              ws_warm_sync: true,
              ...(result.requests.capacity ? { accounts: true } : {}),
            })
          : await qc.fetchQuery({
              ...routingQueryOptions(),
              staleTime: 0,
            })
      const parts = result.parts.map((part) => ({
        ...part,
        // 读取接口不返回账号统计，沿用保存时的。
        receipt: {
          ...receipt,
          capacity_stats:
            part.receipt.capacity_stats &&
            scope === 'openai' &&
            'ws_warm_reload' in receipt
              ? {
                  ...part.receipt.capacity_stats,
                  ws_warm_status:
                    (receipt as RoutingReceipt).ws_warm_reload?.status ??
                    'failed',
                }
              : part.receipt.capacity_stats,
        },
      }))
      const outcome = saveOutcome(scope, parts, result.ownNotes)
      setResults((all) => ({ ...all, [scope]: { ...result, parts, outcome } }))
      if (result.requests.capacity && outcome.kind === 'applied') {
        onCapacitySaved(scope)
      }
    } catch (error) {
      setResults((all) => ({
        ...all,
        [scope]: {
          ...result,
          outcome: {
            ...result.outcome,
            notes: [`没有读到最新状态：${(error as Error).message}`],
          },
        },
      }))
    } finally {
      setSaving(null)
    }
  }

  const clear = (scope: ScopeId) => {
    setFailures((all) => (all[scope] ? { ...all, [scope]: undefined } : all))
    setResults((all) => (all[scope] ? { ...all, [scope]: undefined } : all))
  }

  return { saving, results, failures, save, recheck, clear }
}
