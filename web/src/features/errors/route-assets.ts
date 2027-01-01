import { routeErrorKind } from './error-kind'

const downloads = new Map<string, Promise<void>>()

function assetError() {
  const error = new Error('页面资源加载失败')
  error.name = 'ChunkLoadError'
  return error
}

async function download(url: string) {
  for (const cache of ['default', 'reload'] as const) {
    try {
      const response = await fetch(url, {
        cache,
        mode: 'same-origin',
        signal: AbortSignal.timeout(15_000),
      })
      if (response.ok) {
        await response.arrayBuffer()
        return
      }
      if (response.status === 404 || response.status === 410) break
    } catch {
      if (!navigator.onLine) break
    }
  }
  throw assetError()
}

function prepare(file: string) {
  const url = `${import.meta.env.BASE_URL}${file}`
  const pending = downloads.get(url)
  if (pending) return pending
  const request = download(url).catch((error) => {
    downloads.delete(url)
    throw error
  })
  downloads.set(url, request)
  return request
}

type Preload = <T>(load: () => Promise<T>, deps?: string[]) => Promise<T>

export function withAssetRetry(preload: Preload): Preload {
  return async (load, deps) => {
    if (deps) await Promise.all(deps.map(prepare))
    try {
      return await preload(load, deps)
    } catch (error) {
      if (routeErrorKind(error) === 'asset') throw assetError()
      throw error
    }
  }
}
