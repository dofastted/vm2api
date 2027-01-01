export type RouteErrorKind = 'asset' | 'app'

const ASSET_ERROR =
  /failed to fetch dynamically imported module|error loading dynamically imported module|importing a module script failed|loading chunk \S+ failed|chunkloaderror|unable to preload css for/i

function textOf(error: unknown, key: 'name' | 'message'): string {
  const value = (error as Record<string, unknown> | null | undefined)?.[key]
  return typeof value === 'string' ? value : ''
}

export function routeErrorKind(error: unknown): RouteErrorKind {
  if (error == null) return 'app'
  const probe =
    `${textOf(error, 'name')} ${textOf(error, 'message')}`.trim() ||
    (typeof error === 'string' ? error : '')
  return ASSET_ERROR.test(probe) ? 'asset' : 'app'
}
