import type { ProxyAnthropicProbe, VmProxySnap } from '@/types/panel-vm'
import { fmtAgo } from '@/lib/format'
import { proxyIsLocal, proxyLocalNodeId } from './proxy-sort'
import { PROXY_LATENCY_WARN_MS } from './proxy-tone'

/**
 * 经代理到 `api.anthropic.com:443` 做 TLS 握手的检测（纯信息，不参与代理健康判定）。
 * 后端错误码是稳定枚举，文案只在这里翻译一次：徽章提示与批量汇总共用。
 */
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
  'node_unsupported',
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
  node_unsupported: '节点本机出口暂不支持检测',
}

/** 控制面本机行没有代理，直连失败时这两个码说的是控制面主机，不是代理。 */
const DIRECT_CODE_TEXT: Partial<Record<AnthropicProbeCode, string>> = {
  target_unreachable: '控制面本机连不上 api.anthropic.com',
  timeout: '控制面本机连接 api.anthropic.com 超时',
}

const GENERIC_FAILURE = '检测失败'

/** 节点本机出口（`px-local-<节点>`）：控制面没法替节点出口发起连接，批量与单条都不检测。 */
export function isNodeLocalProxy(proxy: VmProxySnap): boolean {
  return proxyIsLocal(proxy) && Boolean(proxyLocalNodeId(proxy))
}

export const ANTHROPIC_NODE_LOCAL_REASON = '节点本机出口暂不支持检测'

/** 失败原因（中文）。错误码已知时翻译；服务端的原文只在比错误码多说了点什么时才附上。 */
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
  /** 徽章上的可见文字。 */
  text: string
  /** 延迟高于代理告警阈值：徽章上另加形状标记，不只靠颜色。 */
  slow: boolean
  /** 悬停提示。 */
  title: string
  /** 读屏文案，包含可见文字之外的全部信息。 */
  aria: string
}

function blockedText(proxy: VmProxySnap): string {
  return proxy.blocked_reason === 'ipv6_disabled'
    ? 'IPv6 出口已关闭'
    : '受策略限制'
}

/**
 * 一条代理的 Anthropic 徽章该显示什么。策略屏蔽与节点本机行即使有旧结果也按「不支持」
 * 显示：这些行已经无法再检测，旧延迟只会误导。
 */
export function anthropicBadgeView(proxy: VmProxySnap): AnthropicBadgeView {
  const prefix = 'Anthropic 连通性：'
  if (proxy.blocked_reason || isNodeLocalProxy(proxy)) {
    const reason = proxy.blocked_reason
      ? blockedText(proxy)
      : ANTHROPIC_NODE_LOCAL_REASON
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
  const slow = ms != null && ms > PROXY_LATENCY_WARN_MS
  return {
    kind: 'ok',
    text: ms != null ? `${ms}ms` : '可达',
    slow,
    title: `api.anthropic.com 可达${ms != null ? ` · TLS 握手 ${ms}ms` : ''}${
      direct ? ' · 控制面本机直连，未经代理' : ''
    }${when}`,
    aria: `${prefix}可达${ms != null ? `，TLS 握手 ${ms} 毫秒` : ''}${
      slow ? `，高于 ${PROXY_LATENCY_WARN_MS} 毫秒，偏慢` : ''
    }${direct ? '，控制面本机直连' : ''}`,
  }
}
