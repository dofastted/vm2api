import type { ProxyAnthropicProbe, VmProxySnap } from '@/types/panel-vm'
import { fmtAgo } from '@/lib/format'

export const ANTHROPIC_LATENCY_WARN_MS = 1000

export const ANTHROPIC_PROBE_CODES = [
  'proxy_connect_failed',
  'proxy_auth_required',
  'proxy_auth_failed',
  'not_socks5',
  'not_http_proxy',
  'target_unreachable',
  'tls_timeout',
  'tls_cert_invalid',
  'tls_failed',
  'timeout',
  'node_egress_unavailable',
] as const

export type AnthropicProbeCode = (typeof ANTHROPIC_PROBE_CODES)[number]

const CODE_TEXT: Record<AnthropicProbeCode, string> = {
  proxy_connect_failed: '连不上代理，或代理中途断开',
  proxy_auth_required: '代理要求账密，但这条代理没配',
  proxy_auth_failed: '代理拒绝了账密',
  not_socks5: '该端口不是 SOCKS5 代理',
  not_http_proxy: '该端口不是 HTTP 代理',
  target_unreachable: '代理无法连到 api.anthropic.com',
  tls_timeout: 'TLS 握手超时',
  tls_cert_invalid: '证书校验未通过，出口可能被中间设备拦截',
  tls_failed: 'TLS 握手失败',
  timeout: '连接代理超时',
  node_egress_unavailable: '节点出口转发未就绪，暂时连不上',
}

const DIRECT_CODE_TEXT: Partial<Record<AnthropicProbeCode, string>> = {
  target_unreachable: '控制面本机连不上 api.anthropic.com',
  timeout: '控制面本机连接 api.anthropic.com 超时',
}

const GENERIC_FAILURE = '检测失败'

export function anthropicFailureText(a: ProxyAnthropicProbe): string {
  const code = a.code as AnthropicProbeCode | null
  const known =
    (a.mode === 'direct' && code ? DIRECT_CODE_TEXT[code] : undefined) ??
    (code ? CODE_TEXT[code] : undefined)
  const base = known ?? GENERIC_FAILURE
  const detail =
    a.error && a.error !== a.code ? a.error : known ? '' : (a.code ?? '')
  return detail ? `${base}（${detail}）` : base
}

export type AnthropicBadgeKind = 'idle' | 'ok' | 'failed' | 'unsupported'

export type AnthropicBadgeView = {
  kind: AnthropicBadgeKind
  text: string
  slow: boolean
  title: string
  aria: string
}

function blockedText(proxy: VmProxySnap): string {
  return proxy.blocked_reason === 'ipv6_disabled'
    ? 'IPv6 出口已关闭'
    : '受策略限制'
}

export function anthropicBadgeView(proxy: VmProxySnap): AnthropicBadgeView {
  const prefix = 'Anthropic 连通性：'
  if (proxy.blocked_reason) {
    const reason = blockedText(proxy)
    return {
      kind: 'unsupported',
      text: '—',
      slow: false,
      title: `暂不支持检测：${reason}`,
      aria: `${prefix}暂不支持，${reason}`,
    }
  }

  const a = proxy.anthropic
  if (!a) {
    return {
      kind: 'idle',
      text: '—',
      slow: false,
      title: '尚未检测 api.anthropic.com',
      aria: `${prefix}尚未检测`,
    }
  }

  const ago = fmtAgo(a.checked_at)
  const when = ago ? ` · ${ago}检测` : ''
  const direct = a.mode === 'direct'

  if (!a.ok) {
    const reason = anthropicFailureText(a)
    return {
      kind: 'failed',
      text: '失败',
      slow: false,
      title: `Anthropic 检测失败：${reason}${a.code ? `（${a.code}）` : ''}${
        direct ? ' · 控制面本机直连' : ''
      }${when}`,
      aria: `${prefix}检测失败，${reason}${direct ? '，控制面本机直连' : ''}`,
    }
  }

  const ms = a.latency_ms
  const slow = ms != null && ms > ANTHROPIC_LATENCY_WARN_MS
  return {
    kind: 'ok',
    text: ms != null ? `${ms}ms` : '可达',
    slow,
    title: `api.anthropic.com 可达${ms != null ? ` · TLS 握手 ${ms}ms` : ''}${
      slow ? ` · 偏慢（高于 ${ANTHROPIC_LATENCY_WARN_MS}ms）` : ''
    }${direct ? ' · 控制面本机直连，未经代理' : ''}${when}`,
    aria: `${prefix}可达${ms != null ? `，TLS 握手 ${ms} 毫秒` : ''}${
      slow ? `，高于 ${ANTHROPIC_LATENCY_WARN_MS} 毫秒，偏慢` : ''
    }${direct ? '，控制面本机直连' : ''}`,
  }
}
