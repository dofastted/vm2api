import { describe, expect, it, vi } from 'vitest'
import {
  resolveAccountProxy,
  vmProxySelection,
  PROXY_RANDOM,
} from './account-proxy'
import { matchingProxies, orderedProxies } from './proxy-choices'
import {
  localProxyExitText,
  localProxyFitsNode,
  normalizeProxySearchTerms,
  proxyIsControlLocal,
  proxyIsLocal,
  proxyLabel,
  proxyMatchesQuery,
  proxySearchEndpoint,
  sortedProxies,
} from './proxy-sort'

const base = { id: 'px-1', host: '1.2.3.4', port: 1080 }

describe('proxy picker', () => {
  const rows = [
    { id: 'full', status: 'ok', bound_vm_ids: ['a', 'b'] },
    { id: 'untried' },
    { id: 'one', status: 'ok', bound_vm_ids: ['a'] },
    { id: 'failed', status: 'fail' },
    { id: 'off', enabled: false },
    { id: 'current', status: 'ok', bound_vm_ids: ['me', 'b'] },
    { id: 'private', owner_user_id: 'other' },
    { id: 'px-local-remote', node_id: 'remote' },
    { id: 'px-local' },
    {
      id: 'two',
      label: 'East',
      status: 'ok',
      host: 'exit.example.org',
      port: 1080,
      geo: {
        country: 'Japan',
        country_code: 'JP',
        city: '东京',
        ip: 'out.example.org',
      },
      geo_v6: { ip: 'v6.example.org' },
    },
  ]
  const { choices, options } = vmProxySelection(rows, 2, {
    vmId: 'me',
    nodeId: null,
    excludeId: 'current',
    dedicated: new Set(['two']),
  })
  it('keeps the bound exit first and unavailable reasons visible without making them bindable', () => {
    const sorted = orderedProxies(choices, 'current')
    expect(sorted.slice(0, 4).map((p) => p.id)).toEqual([
      'current',
      'two',
      'one',
      'untried',
    ])
    expect(
      sorted
        .slice(4)
        .map((p) => p.id)
        .sort()
    ).toEqual(['failed', 'full', 'off'])
    for (const p of sorted.filter((p) => p.reason)) {
      expect(() => resolveAccountProxy(p.id, options)).toThrow('已满或不可用')
    }
    expect(options.map((p) => p.id).sort()).toEqual([
      'one',
      'px-local',
      'two',
      'untried',
    ])
    expect(choices.find((p) => p.id === 'full')?.reason).toBe('名额已满')
    expect(resolveAccountProxy('two', options)).toBe('two')
    expect(() =>
      resolveAccountProxy(
        PROXY_RANDOM,
        options.filter((p) => p.id === 'two' || p.local)
      )
    ).toThrow('不会自动直连')
  })
  it('matches every word across endpoint, region and either exit address, including disabled rows', () => {
    const list = orderedProxies(choices)
    expect(
      matchingProxies(
        list,
        ' EAST exit.example 1080  Japan 东京 OUT.example V6.example '
      ).map((p) => p.id)
    ).toEqual(['two'])
    expect(matchingProxies(list, 'east 1081')).toHaveLength(0)
    expect(matchingProxies(list, 'full')[0].reason).toBe('名额已满')
  })

  const endpoint = '203.0.113.47:1080'
  const target = {
    id: 'px-shared',
    host: '203.0.113.47',
    port: 1080,
    label: '  ',
    status: 'ok',
    bound_vm_ids: ['claude-slot'],
  }
  const pool = vmProxySelection(
    [
      target,
      { ...target, id: 'px-longer', port: 10808 },
      {
        ...target,
        id: 'px-label',
        label: endpoint,
        host: '203.0.113.48',
        geo: { ip: target.host },
      },
      { ...target, id: 'px-v6', host: '2001:0db8:0::47' },
      {
        ...target,
        id: 'px-http',
        host: 'relay.example.org',
        port: 80,
        enabled: false,
      },
    ],
    8,
    { platform: 'codex' }
  )
  const entries = orderedProxies(pool.choices)
  const ids = (text: string, source: 'typed' | 'paste' = 'typed') =>
    matchingProxies(entries, text, source).map((p) => p.id)
  const fields = ['sample', 'example'].join(':')

  it.each(['socks5', 'socks5h', 'http'])(
    'uses only the exact endpoint from a pasted %s URL',
    (scheme) => {
      expect(ids(`${scheme}://${endpoint}`, 'paste')).toEqual([target.id])
      expect(ids(`${scheme}://${fields}@${endpoint}`, 'paste')).toEqual([
        target.id,
      ])
      expect(proxySearchEndpoint(`${scheme}://${fields}@${endpoint}`)).toBe(
        endpoint
      )
      expect(
        ids(` ${scheme.toUpperCase()}://${fields}%40x@${endpoint}/ `, 'paste')
      ).toEqual([target.id])
    }
  )

  it('keeps the host visible before the first port digit of a typed URL', () => {
    expect(ids(`socks5://${fields}@203.0.113.47:`)).toContain(target.id)
    expect(ids('http://[2001:db8::47]:')).toEqual(['px-v6'])
  })

  it('keeps typed port prefixes on the same host and ranks an exact match first', () => {
    for (const prefix of ['', 'socks5://', `socks5h://${fields}@`, 'http://']) {
      for (const port of ['1', '10', '108']) {
        expect(ids(`${prefix}203.0.113.47:${port}`)).toEqual([
          'px-longer',
          target.id,
        ])
      }
      expect(ids(`${prefix}${endpoint}`)).toEqual([target.id, 'px-longer'])
      expect(ids(`${prefix}203.0.113.47:1081`)).toEqual([])
    }
  })

  it('never expands a pasted port to a longer port, label or exit IP', () => {
    expect(ids(`${endpoint}:${fields}`, 'paste')).toEqual([target.id])
    expect(proxySearchEndpoint(`${endpoint}:${fields}`)).toBe(endpoint)
    expect(
      ids(`${endpoint}:${fields}@other.example.org:8080`, 'paste')
    ).toEqual([target.id])
    expect(ids(endpoint, 'paste')).toEqual([target.id])
    expect(ids('203.0.113.47:108', 'paste')).toEqual([])
    expect(ids(`socks5://${fields}@203.0.113.47:108`, 'paste')).toEqual([])
    expect(ids('203.0.113.99:1080', 'paste')).toEqual([])
    expect(
      matchingProxies(entries, 'http://RELAY.example.org:80/')[0]?.reason
    ).toBe('已停用')
  })

  it('matches canonical bracketed IPv6 endpoints in URLs and import lines', () => {
    const v6 = '[2001:db8::47]:1080'
    expect(ids(v6)).toEqual(['px-v6'])
    expect(ids(`socks5h://${fields}@${v6}`)).toEqual(['px-v6'])
    expect(ids(`${v6}:${fields}`)).toEqual(['px-v6'])
    expect(ids('[2001:db8::47]:108', 'paste')).toEqual([])
    expect(ids('[2001:db8::47]:108')).toEqual(['px-v6'])
    expect(ids(`socks5://${fields}@[2001:db8::47]:1`)).toEqual(['px-v6'])
  })

  it('leads with the unnamed address and keeps its searchable id and shared seats', () => {
    const [entry] = matchingProxies(entries, 'px-shared 1080')
    expect(entry).toMatchObject({
      name: endpoint,
      remaining: 7,
      reason: undefined,
    })
    expect(resolveAccountProxy(entry.id, pool.options)).toBe(target.id)
  })
})

it('sorts numbered names naturally and leaves blank labels last', () => {
  const rows = ['Tokyo-10', ' ', 'tokyo-2', 'Tokyo-1'].map((label, i) => ({
    ...base,
    id: String(i),
    label,
  }))
  const ids = (dir: 'asc' | 'desc') =>
    sortedProxies(rows, 'label', dir).map((row) => row.id)
  expect(ids('asc')).toEqual(['3', '2', '0', '1'])
  expect(ids('desc')).toEqual(['0', '2', '3', '1'])
})

describe('proxyLabel', () => {
  it('puts the proxy name before the endpoint', () => {
    expect(proxyLabel({ ...base, label: '东京-2' })).toBe(
      '东京-2 · 1.2.3.4:1080'
    )
  })

  it('falls back to the bare endpoint when unnamed or blank', () => {
    expect(proxyLabel(base)).toBe('1.2.3.4:1080')
    expect(proxyLabel({ ...base, label: '   ' })).toBe('1.2.3.4:1080')
    expect(proxyLabel({ ...base, label: null })).toBe('1.2.3.4:1080')
  })
})

describe('local proxy', () => {
  const local = {
    id: 'px-local',
    host: 'local',
    port: 0,
    scheme: 'local',
    kind: 'local',
    enabled: true,
    status: 'fail',
    latency_ms: 900,
    bound_vm_ids: ['vm-1', 'vm-2', 'vm-3', 'vm-4', 'vm-5'],
  }
  const socks = [
    { ...base, id: 'px-a', status: 'ok', latency_ms: 10, enabled: true },
    {
      ...base,
      id: 'px-b',
      host: '5.6.7.8',
      status: 'ok',
      latency_ms: 5,
      enabled: true,
    },
  ]

  it('is labelled by placement, not the control-plane IP', () => {
    expect(proxyLabel(local)).toBe('local代理')
    expect(proxyLabel(local, { revealNode: true, nodeName: '东京-01' })).toBe(
      '东京-01local代理'
    )
    expect(proxyLabel({ ...local, node_name: null })).toBe('当前VPS local代理')
    expect(proxyLabel({ ...local, node_name: '东京-01' })).toBe(
      '东京-01local代理'
    )
    const { actions } = vmProxySelection([local], 5, {
      labelOpts: { revealNode: true, nodeName: '东京-01' },
    })
    expect(actions[1].label).toContain('东京-01local代理（直连）')
    expect(actions[1].label).not.toContain('所有节点共用')
    expect(
      localProxyExitText({ ...local, id: 'px-local-node-a', node_id: 'node-a' })
    ).toBe('出口为该节点本机')
  })

  it('stays first in every ordering', () => {
    const list = [...socks, local]
    expect(
      vmProxySelection(list, 5, { vmId: 'vm-9' }).actions.map((a) => a.id)
    ).toEqual([PROXY_RANDOM, 'px-local'])
    for (const key of ['status', 'latency', 'seats', 'geo', 'host'] as const) {
      for (const dir of ['asc', 'desc'] as const) {
        expect(sortedProxies(list, key, dir)[0].id).toBe('px-local')
      }
    }
  })
})

describe('vmProxySelection', () => {
  const local = {
    id: 'px-local',
    host: 'local',
    port: 0,
    scheme: 'local' as const,
    kind: 'local' as const,
    enabled: true,
    status: 'ok' as const,
    bind_limit: 8,
    bound_vm_ids: ['vm-14', 'vm-16'],
  }
  const socks = {
    ...base,
    enabled: true,
    status: 'ok' as const,
    bind_limit: 8,
    bound_vm_ids: [] as string[],
  }

  it('keeps the local proxy when this slot already uses it', () => {
    const { actions, options } = vmProxySelection([socks, local], 5, {
      vmId: 'vm-14',
    })
    expect(actions[1]).toMatchObject({ id: 'px-local', reason: undefined })
    expect(resolveAccountProxy('px-local', options)).toBe('px-local')
    expect(resolveAccountProxy('px-1', options)).toBe('px-1')
  })

  it('drops a full proxy that belongs to other slots', () => {
    const full = {
      ...socks,
      id: 'px-full',
      bind_limit: 1,
      bound_vm_ids: ['vm-01'],
    }
    const { choices, options } = vmProxySelection([full, local], 5, {
      vmId: 'vm-03',
    })
    expect(choices[0]).toMatchObject({ id: 'px-full', reason: '名额已满' })
    expect(options.map((p) => p.id)).toEqual(['px-local'])
  })

  it('offers only the local proxy of the slot’s own VPS', () => {
    const nodeA = {
      ...local,
      id: 'px-local-node-a',
      node_id: 'node-a',
      bound_vm_ids: [] as string[],
    }
    const list = [socks, local, nodeA]
    const ids = (vmId: string, nodeId: string | null) =>
      vmProxySelection(list, 5, { vmId, nodeId }).options.map((p) => p.id)
    expect(ids('vm-a', 'node-a')).toEqual(['px-1', 'px-local-node-a'])
    expect(ids('vm-c', null)).toEqual(['px-1', 'px-local'])
    expect(localProxyFitsNode(nodeA, undefined)).toBe(true)
    expect(localProxyFitsNode(socks, 'node-a')).toBe(true)
  })
})

describe('proxyMatchesQuery', () => {
  it('finds a proxy by its name', () => {
    const prx = { ...base, label: 'Tokyo Box' }
    expect(proxyMatchesQuery(prx, 'tokyo', () => '')).toBe(true)
    expect(proxyMatchesQuery(prx, 'osaka', () => '')).toBe(false)
  })

  it('finds proxies by host IPv4, IPv6, exit IPv4/IPv6, and proxy ID', () => {
    const v4 = {
      ...base,
      id: 'px-26c98007',
      host: '198.51.100.22',
      port: 1080,
      geo: { ip: '203.0.113.45', country: 'Japan' },
      geo_v6: { ip: '2001:db8:cafe::88', country: 'Japan' },
    }
    const v6 = {
      id: 'px-v6',
      host: '2001:db8::1',
      port: 10808,
    }
    expect(proxyMatchesQuery(v4, '198.51.100.22', () => '')).toBe(true)
    expect(proxyMatchesQuery(v4, '198.51.100.22:1080', () => '')).toBe(true)
    expect(proxyMatchesQuery(v4, '198.51.100.22:1081', () => '')).toBe(false)
    expect(proxyMatchesQuery(v4, '203.0.113.45', () => '')).toBe(true)
    expect(proxyMatchesQuery(v4, '2001:db8:cafe::88', () => '')).toBe(true)
    expect(proxyMatchesQuery(v4, 'px-26c98007', () => '')).toBe(true)
    expect(proxyMatchesQuery(v6, '2001:db8::1', () => '')).toBe(true)
    expect(proxyMatchesQuery(v6, '[2001:db8::1]', () => '')).toBe(true)
    expect(proxyMatchesQuery(v6, '[2001:db8::1]:10808', () => '')).toBe(true)
    for (const query of [
      '[2001:db8::1]:9999',
      '[2001:db8::1]:1080',
      'socks5://user:pass@[2001:db8::1]:9999',
    ]) {
      expect(proxyMatchesQuery(v6, query, () => '')).toBe(false)
    }
  })

  it('keeps only the endpoint from pasted import lines', () => {
    for (const [query, endpoint] of [
      ['[2001:db8::1]:10808:user:pass', '[2001:db8::1]:10808'],
      ['user:pass@[2001:db8::1]:10808', '[2001:db8::1]:10808'],
      ['user:pass@198.51.100.22:1080', '198.51.100.22:1080'],
      ['user:pass:198.51.100.22:1080', '198.51.100.22:1080'],
    ]) {
      expect(normalizeProxySearchTerms(query)).toEqual([endpoint])
    }
  })

  it.each<[string, string[]]>([
    ['[2001:db8::1]', ['2001:db8::1']],
    ['socks5://alice:secret@[2001:db8::1]', ['2001:db8::1']],
    ['2001:0db8::1', ['2001:0db8::1', '2001:db8::1']],
    ['[2001:0db8::1]', ['2001:0db8::1', '2001:db8::1']],
    ['socks5://alice:secret@[2001:0db8::1]', ['2001:0db8::1', '2001:db8::1']],
    ['alice:secret@198.51.100.11', ['198.51.100.11']],
    ['alice:secret@[2001:0db8::1]', ['2001:0db8::1', '2001:db8::1']],
    ['"198.51.100.11"', ['198.51.100.11']],
    ['[2001:db8::1]:10808', ['[2001:db8::1]:10808']],
    ['[2001:0db8::1]:10808', ['[2001:db8::1]:10808']],
    ['socks5://alice:secret@[2001:db8::1]:9999', ['[2001:db8::1]:9999']],
    ['socks5://alice:secret@[2001:0db8::1]:10808', ['[2001:db8::1]:10808']],
    ['[2001:db8::1]:10808:alice:secret', ['[2001:db8::1]:10808']],
    ['[2001:0DB8:0::1]:10808:alice:secret', ['[2001:db8::1]:10808']],
    ['alice:secret@[2001:db8::1]:10808', ['[2001:db8::1]:10808']],
    ['alice:secret@[2001:0db8::1]:10808', ['[2001:db8::1]:10808']],
    ['alice:secret@198.51.100.11:1080', ['198.51.100.11:1080']],
    ['alice:se@cr:et@proxy.example:1080', ['proxy.example:1080']],
    ['alice:secret:198.51.100.11:1080', ['198.51.100.11:1080']],
    ['alice:se:cret:198.51.100.11:1080', ['198.51.100.11:1080']],
    ['198.51.100.11:1080:alice:secret', ['198.51.100.11:1080']],
    ['198.51.100.11:01080:alice:secret', ['198.51.100.11:1080']],
    ["'198.51.100.11:1080:alice:secret'", ['198.51.100.11:1080']],
    ['"alice:secret@198.51.100.11:1080"', ['198.51.100.11:1080']],
    ['"[2001:0db8::1]:10808:alice:secret"', ['[2001:db8::1]:10808']],
    ['198.51.100.11:1080:relay:9999', ['198.51.100.11:1080']],
    ['alice:1234:198.51.100.11:1080', ['alice:1234']],
    ['[2001:db8::1]:0:alice:secret', ['[2001:db8::1]:0:alice:secret']],
    ['alice:secret@198.51.100.11:65536', ['alice:secret@198.51.100.11:65536']],
    ['alice:secret:198.51.100.11:0', ['alice:secret:198.51.100.11:0']],
    ['alice:secret@2001:db8::1', ['alice:secret@2001:db8::1']],
    ['alice:secret@198.51.100.256', ['alice:secret@198.51.100.256']],
    ['alice:secret:[2001:db8::1]:10808', ['alice:secret:[2001:db8::1]:10808']],
    ['2001:db8:1:2:3:4:5:cafe:1080', ['2001:db8:1:2:3:4:5:cafe:1080']],
    ['2001:db8:cafe:1234', ['2001:db8:cafe:1234']],
    ['jp:01', ['jp:01']],
    ['jp:01:a:b', ['jp:01:a:b']],
    ['[jp] tokyo', ['[jp] tokyo']],
    ['ops@tokyo', ['ops@tokyo']],
    ['tom@example.com', ['tom@example.com']],
    ['alice:secret@', ['alice:secret@']],
    ['socks5://', ['socks5://']],
    ['socks5://alice:secret@', ['socks5://alice:secret@']],
    ['ftp:///a@proxy.example:80', ['ftp:///a@proxy.example:80']],
    ['""', ['""']],
    ['  ', []],
  ])('reads %s as %j', (query, terms) => {
    expect(normalizeProxySearchTerms(query)).toEqual(terms)
  })

  it.each<[string, string | null]>([
    ['2001:0db8::1', 'px-2'],
    ['[2001:db8::1]', 'px-2'],
    ['[2001:0db8::1]', 'px-2'],
    ['[2001:db8::1]:10808', 'px-2'],
    ['[2001:db8::1]:1080', null],
    ['[2001:db8::1]:9999', null],
    ['[2001:0db8::1]:1080', null],
    ['socks5://alice:secret@[2001:0db8::1]:10808', 'px-2'],
    ['socks5://alice:secret@[2001:0db8::1]:9999', null],
    ['[2001:0db8::1]:10808:alice:secret', 'px-2'],
    ['[2001:0db8::1]:1080:alice:secret', null],
    ['alice:secret@[2001:0db8::1]:10808', 'px-2'],
    ['alice:secret@[2001:0db8::1]:9999', null],
    ['alice:secret@198.51.100.11:1080', 'px-1'],
    ['alice:secret@198.51.100.11:9999', null],
    ['alice:secret:198.51.100.11:1080', 'px-1'],
    ['alice:secret:198.51.100.11:9999', null],
    ["'198.51.100.11:1080:alice:secret'", 'px-1'],
    ['"alice:secret@198.51.100.11:1080"', 'px-1'],
    ['alice:secret@', null],
    ['socks5://', null],
    ['ftp:///a@proxy.example:80', null],
    ['tom@example.com', 'px-1'],
    ['bob@example.com', 'px-3'],
  ])('search %s finds %s', (query, id) => {
    const rows = [
      {
        id: 'px-1',
        host: '198.51.100.11',
        port: 1080,
        label: 'tom@example.com',
      },
      { id: 'px-2', host: '2001:db8::1', port: 10808, label: 'Osaka' },
      {
        id: 'px-3',
        host: '203.0.113.33',
        port: 3128,
        label: 'bob@example.com',
      },
    ]
    expect(
      rows.filter((p) => proxyMatchesQuery(p, query, () => '')).map((p) => p.id)
    ).toEqual(id ? [id] : [])
  })

  it('reads an IPv6 address in browsers without URL.canParse', () => {
    const canParse = vi.spyOn(URL, 'canParse').mockImplementation(() => {
      throw new TypeError('URL.canParse is not a function')
    })
    try {
      expect(normalizeProxySearchTerms('2001:db8::1')).toEqual(['2001:db8::1'])
    } finally {
      canParse.mockRestore()
    }
  })

  it('matches pasted proxy URIs and import lines without requiring credentials', () => {
    const prx = { ...base, host: '198.51.100.22', port: 1080 }
    expect(
      proxyMatchesQuery(
        prx,
        'socks5://alice:secret@198.51.100.22:1080',
        () => ''
      )
    ).toBe(true)
    expect(proxyMatchesQuery(prx, 'http://198.51.100.22:1080/', () => '')).toBe(
      true
    )
    expect(
      proxyMatchesQuery(prx, '198.51.100.22:1080:alice:secret', () => '')
    ).toBe(true)
    expect(
      proxyMatchesQuery(
        prx,
        'socks5://alice:secret@198.51.100.22:9999',
        () => ''
      )
    ).toBe(false)
  })
})

describe('local proxy per VPS', () => {
  it('finds a node row by its node name', () => {
    const proxy = {
      id: 'px-local-node-a',
      kind: 'local' as const,
      node_id: 'node-a',
      node_name: '东京-01',
      bound_vm_ids: ['vm-tokyo'],
    }
    expect(proxyMatchesQuery(proxy, '东京-01', () => '')).toBe(true)
    expect(proxyIsControlLocal(proxy)).toBe(false)
    expect(
      proxyIsControlLocal({ ...proxy, id: 'px-local', node_id: null })
    ).toBe(true)
    expect(proxyIsLocal({ id: 'px-localish' })).toBe(false)
  })
})
