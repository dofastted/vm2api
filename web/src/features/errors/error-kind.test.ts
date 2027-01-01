import { claimReload } from '@/panel-navigation'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { routeErrorKind } from './error-kind'
import { withAssetRetry } from './route-assets'

describe('route error kind', () => {
  it('classifies a failed code-split chunk as an asset error, not a server error', () => {
    for (const message of [
      'Failed to fetch dynamically imported module: https://panel.example/assets/risk-DQ8f.js',
      'error loading dynamically imported module',
      'Importing a module script failed.',
      'Loading chunk 42 failed.',
      'Unable to preload CSS for /assets/mobile-abc123.css',
    ]) {
      expect(routeErrorKind(new Error(message))).toBe('asset')
    }
    expect(routeErrorKind({ name: 'ChunkLoadError', message: 'nope' })).toBe(
      'asset'
    )
  })

  it('treats anything else as an application error', () => {
    expect(
      routeErrorKind(
        new Error("Cannot read properties of undefined (reading 'x')")
      )
    ).toBe('app')
    expect(
      routeErrorKind(new Error('Request failed with status code 500'))
    ).toBe('app')
    expect(routeErrorKind(undefined)).toBe('app')
    expect(routeErrorKind(null)).toBe('app')
    expect(routeErrorKind('boom')).toBe('app')
    expect(routeErrorKind({})).toBe('app')
  })

  it('reduces the error to a kind so no asset URL can reach the page', () => {
    const url = 'https://panel.example/assets/chunk-with-a-long-hash.js'
    const kind = routeErrorKind(
      new Error(`Failed to fetch dynamically imported module: ${url}`)
    )
    expect(kind).toBe('asset')
    expect(JSON.stringify(kind)).not.toContain('panel.example')
  })
})

describe('page downloads', () => {
  afterEach(() => vi.unstubAllGlobals())

  const preload = withAssetRetry((load) => load())

  it('shares a single retry before either import can cache a failed dependency', async () => {
    const fetch = vi
      .fn()
      .mockResolvedValueOnce(new Response('', { status: 503 }))
      .mockResolvedValueOnce(new Response('export {}'))
    vi.stubGlobal('fetch', fetch)
    const load = vi.fn(async () => 'ready')
    const open = () => preload(load, ['assets/shared.js'])
    await expect(Promise.all([open(), open()])).resolves.toEqual([
      'ready',
      'ready',
    ])
    expect(fetch).toHaveBeenCalledTimes(2)
    expect(fetch).toHaveBeenLastCalledWith(
      '/assets/shared.js',
      expect.objectContaining({ cache: 'reload' })
    )
    expect(load.mock.invocationCallOrder[0]).toBeGreaterThan(
      fetch.mock.invocationCallOrder[1]
    )
  })

  it('bounds failure and lets a later click retry a failed hover without running the module early', async () => {
    const fetch = vi.fn().mockResolvedValue(new Response('', { status: 503 }))
    vi.stubGlobal('fetch', fetch)
    const load = vi.fn(async () => true)
    const open = () => preload(load, ['assets/page.js'])
    await expect(open()).rejects.toMatchObject({ name: 'ChunkLoadError' })
    expect(fetch).toHaveBeenCalledTimes(2)
    expect(load).not.toHaveBeenCalled()
    fetch.mockResolvedValueOnce(new Response('export {}'))
    await expect(open()).resolves.toBe(true)
    expect(fetch).toHaveBeenCalledTimes(3)
  })

  it('keeps evaluation failures in the application error boundary', async () => {
    const bug = new TypeError('bad props')
    await expect(preload(() => Promise.reject(bug))).rejects.toBe(bug)
  })

  it('limits document replacement across different failing assets, including when storage is unavailable', () => {
    const state = new Map<string, string>()
    vi.stubGlobal('sessionStorage', {
      getItem: state.get.bind(state),
      setItem: state.set.bind(state),
    })
    expect(claimReload(1000)).toBe(true)
    expect(claimReload(1001)).toBe(false)
    expect(claimReload(62000)).toBe(true)
    vi.stubGlobal('sessionStorage', undefined)
    expect(claimReload(125000)).toBe(false)
  })
})
