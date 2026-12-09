import { beforeEach, describe, expect, it, vi } from 'vitest'
import { api } from '@/lib/api'
import { copyableProxies, copyProxyAddresses } from './proxy-batch-copy'

vi.mock('@/lib/api', () => ({ api: vi.fn() }))
const writeText = vi.fn()
const proxies = [
  { id: 'px-local' },
  { id: 'proxy/a' },
  { id: 'proxy-b', enabled: false },
]

beforeEach(() => {
  vi.resetAllMocks()
  vi.stubGlobal('navigator', { clipboard: { writeText } })
})

describe('batch proxy address copy', () => {
  it('skips local and missing IDs, preserving external proxy order', () => {
    expect(copyableProxies([...proxies, {}, { id: 'px-local-node' }])).toEqual(
      proxies.slice(1)
    )
  })
  it('reveals even disabled proxies and writes importable URI lines once', async () => {
    vi.mocked(api)
      .mockResolvedValueOnce({ uri: 'socks5://demo:p%40ss@192.0.2.1:1080' })
      .mockResolvedValueOnce({ uri: 'http://[2001:db8::1]:8080' })
    await expect(copyProxyAddresses(proxies)).resolves.toBe(2)
    expect(api).toHaveBeenNthCalledWith(
      1,
      '/api/panel/proxies/proxy%2Fa/reveal',
      { method: 'POST' }
    )
    expect(writeText).toHaveBeenCalledExactlyOnceWith(
      'socks5://demo:p%40ss@192.0.2.1:1080\nhttp://[2001:db8::1]:8080'
    )
  })
  it('does not replace the clipboard with a partial export on a request failure', async () => {
    vi.mocked(api)
      .mockResolvedValueOnce({ uri: 'socks5://192.0.2.1:1080' })
      .mockRejectedValueOnce(new Error('Forbidden'))
    await expect(copyProxyAddresses(proxies)).rejects.toThrow('Forbidden')
    expect(writeText).not.toHaveBeenCalled()
  })
  it('rejects empty selection and empty URI without writing', async () => {
    await expect(copyProxyAddresses([{ id: 'px-local' }])).rejects.toThrow(
      '请先选择外部代理'
    )
    expect(api).not.toHaveBeenCalled()
    vi.mocked(api).mockResolvedValue({ uri: '' })
    await expect(copyProxyAddresses(proxies)).rejects.toThrow('未取到完整地址')
    expect(writeText).not.toHaveBeenCalled()
  })
  it('reports clipboard permission failure', async () => {
    vi.mocked(api).mockResolvedValue({ uri: 'socks5://192.0.2.1:1080' })
    writeText.mockRejectedValue(new Error('NotAllowedError'))
    await expect(copyProxyAddresses(proxies)).rejects.toThrow('剪贴板权限')
  })
})
