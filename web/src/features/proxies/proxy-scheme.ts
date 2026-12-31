export type ProxyScheme = 'socks5' | 'http'

export function proxySchemeOf(scheme?: string | null): ProxyScheme {
  return String(scheme || '').toLowerCase() === 'http' ? 'http' : 'socks5'
}

export function proxySchemeText(scheme?: string | null): string {
  return proxySchemeOf(scheme) === 'http' ? 'HTTP' : 'SOCKS5'
}
