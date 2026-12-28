import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { renderToStaticMarkup } from 'react-dom/server'
import { describe, expect, it } from 'vitest'
import { ClientReleasesReference } from './client-releases-reference'
import { clientReleasesQueryOptions } from './queries'
import { findRow } from './registry'

describe('ClientReleasesReference & registry client_version_gate', () => {
  it('renders cached CLI and Desktop release versions, grace window, and floors', () => {
    const qc = new QueryClient()
    qc.setQueryData(clientReleasesQueryOptions().queryKey, {
      config: {},
      claude_cli: {
        latest: '2.1.357',
        previous: '2.1.356',
        effective_required: '2.1.356',
        embedded_floor: '2.1.351',
        in_grace_window: true,
        source: 'gcs',
        fetched_at: '2026-12-24T00:00:00.000Z',
        last_error: null,
      },
      claude_desktop: {
        latest: '19.56994.1',
        previous: null,
        effective_required: '19.56994.1',
        embedded_cli_floor: '2.1.351',
        in_grace_window: false,
        source: 'darwin_releases',
        fetched_at: '2026-12-24T00:00:00.000Z',
        last_error: null,
      },
    })

    const html = renderToStaticMarkup(
      <QueryClientProvider client={qc}>
        <ClientReleasesReference />
      </QueryClientProvider>
    )

    expect(html).toContain('2.1.357')
    expect(html).toContain('宽限期放行 ≥ 2.1.356')
    expect(html).toContain('内嵌下限 ≥ 2.1.351')
    expect(html).toContain('19.56994.1')
    expect(html).toContain('无头内嵌 CLI ≥ 2.1.351')
    expect(html).toContain('立即刷新')
  })

  it('registers client_version_gate rows with semver validation on Anthropic settings', () => {
    const enabled = findRow(
      'anthropic',
      'compatibility.client_version_gate.enabled'
    )
    expect(enabled?.t).toBe('switch')

    const minVer = findRow(
      'anthropic',
      'compatibility.client_version_gate.claude_cli.min_version'
    )
    expect(minVer?.t).toBe('text')
    if (minVer?.t === 'text' && minVer.check) {
      expect(minVer.check('')).toBeNull()
      expect(minVer.check('2.1.357')).toBeNull()
      expect(minVer.check('bad-ver')).toContain('语义版本号')
    }

    const slot = findRow('anthropic', '@client_releases')
    expect(slot?.t).toBe('slot')
  })
})
