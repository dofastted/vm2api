import { queryOptions } from '@tanstack/react-query'
import { api, ApiError } from '@/lib/api'
import type { CommitResult } from '@/features/vm/credential-panel'

export const SIWC_AGENT_NAME = 'vm2api'

export type SiwcTermsSection = {
  title: string
  text: string
}

export type SiwcTermsDocument = {
  product: string
  version: string
  title: string
  official_terms_url: string
  lawyer_reviewed: boolean
  sections: SiwcTermsSection[]
  confirmation: string
}

export type SiwcTermsConsent = {
  accepted: boolean
  accepted_version: string | null
  accepted_at: string | null
  accepted_by: string | null
  withdrawn_at: string | null
}

export type SiwcTermsState = {
  enabled: boolean
  terms: SiwcTermsDocument
  consent: SiwcTermsConsent
  usable: boolean
}

export const SIWC_TERMS_QUERY_KEY = ['siwc', 'terms'] as const

export function fetchSiwcTerms() {
  return api<SiwcTermsState>('/api/panel/siwc/terms')
}

export function acceptSiwcTerms(version: string, confirmation: string) {
  return api<SiwcTermsState>('/api/panel/siwc/terms/accept', {
    method: 'POST',
    body: JSON.stringify({ version, confirmation }),
  })
}

export function withdrawSiwcTerms() {
  return api<SiwcTermsState>('/api/panel/siwc/terms/withdraw', {
    method: 'POST',
  })
}

export function siwcTermsQueryOptions() {
  return queryOptions({
    queryKey: SIWC_TERMS_QUERY_KEY,
    queryFn: fetchSiwcTerms,
    staleTime: 60_000,
    retry: false,
  })
}

export function isSiwcTermsRequiredError(error: unknown): boolean {
  return error instanceof ApiError && error.code === 'siwc_terms_required'
}

/** 一台槽的授权链接，10 分钟内有效。 */
export type SiwcLink = {
  vmId: string
  sessionId: string
  state: string
  authUrl: string
  expiresAt: number
}

export async function generateSiwcLink(
  vmId: string,
  agentName: string
): Promise<SiwcLink> {
  const data = await api<{
    auth_url: string
    session_id: string
    state: string
    expires_at: number
  }>(`/api/panel/vms/${encodeURIComponent(vmId)}/oauth/generate-auth-url`, {
    method: 'POST',
    body: JSON.stringify({
      flavor: 'siwc',
      agent_name: agentName.trim() || SIWC_AGENT_NAME,
    }),
  })
  return {
    vmId,
    sessionId: data.session_id,
    state: data.state,
    authUrl: data.auth_url,
    expiresAt: data.expires_at,
  }
}

/** `callbackUrl` 是浏览器地址栏里的完整地址，不能只传授权码。 */
export function exchangeSiwcCallback(link: SiwcLink, callbackUrl: string) {
  return api<CommitResult>(
    `/api/panel/vms/${encodeURIComponent(link.vmId)}/oauth/exchange-code`,
    {
      method: 'POST',
      body: JSON.stringify({
        session_id: link.sessionId,
        code: callbackUrl.trim(),
        flavor: 'siwc',
      }),
    }
  )
}

export type CallbackLine =
  | { text: string; link: SiwcLink; issue?: undefined }
  | { text: string; link?: undefined; issue: string }

/** 把粘贴的回调地址按 `state` 对到各台槽的链接上，每行单独判定，顺序不限。 */
export function matchSiwcCallbacks(
  text: string,
  links: readonly SiwcLink[],
  now: number
): CallbackLine[] {
  const byState = new Map(links.map((link) => [link.state, link]))
  const seen = new Set<string>()
  return text
    .split(/\s+/)
    .filter(Boolean)
    .map((line) => {
      const state = callbackState(line)
      if (!state) return { text: line, issue: '不是完整的回调地址' }
      const link = byState.get(state)
      if (!link) return { text: line, issue: '没有对应的授权链接' }
      if (seen.has(state)) return { text: line, issue: '重复' }
      seen.add(state)
      if (link.expiresAt <= now)
        return { text: line, issue: `${link.vmId} 的链接已过期，请重新生成` }
      return { text: line, link }
    })
}

function callbackState(line: string): string | null {
  if (!URL.canParse(line)) return null
  const url = new URL(line)
  if (url.origin + url.pathname !== 'http://127.0.0.1:1455/auth/callback')
    return null
  return url.searchParams.get('state')
}

/** 批量列表里一台槽的状态。 */
export type SiwcRow = {
  busy?: boolean
  done?: boolean
  link?: SiwcLink
  error?: string
  termsRequired?: boolean
}

export const errorText = (error: unknown) =>
  error instanceof Error ? error.message : String(error)

/** 每台单独提交，一台失败不影响其他台。返回的 `link` 表示同一个回调地址可以再提交。 */
export function submitSiwcCallbacks(
  ready: readonly { text: string; link: SiwcLink }[],
  onRow: (vmId: string, row: SiwcRow) => void
): Promise<(SiwcRow & { text: string })[]> {
  return Promise.all(
    ready.map(async ({ text, link }) => {
      onRow(link.vmId, { link, busy: true })
      let row: SiwcRow
      try {
        await exchangeSiwcCallback(link, text)
        row = { done: true }
      } catch (error) {
        // 登录服务暂时不可用或未同意风险条款时，授权码还没用掉；其他失败要重新生成链接。
        const termsRequired = isSiwcTermsRequiredError(error)
        const reusable =
          termsRequired ||
          (error instanceof ApiError && error.code === 'siwc_unavailable')
        row = {
          link: reusable ? link : undefined,
          error: errorText(error),
          ...(termsRequired ? { termsRequired: true } : {}),
        }
      }
      onRow(link.vmId, row)
      return { ...row, text }
    })
  )
}
