const hasOwn = Object.prototype.hasOwnProperty

export function resolveByDashPrefix<T>(
  slug: string,
  map: Record<string, T>
): T | null {
  const key = slug.trim().toLowerCase()
  if (!key) return null
  if (hasOwn.call(map, key)) return map[key] ?? null
  let probe = key
  while (probe.includes('-')) {
    probe = probe.slice(0, probe.lastIndexOf('-'))
    if (hasOwn.call(map, probe)) return map[probe] ?? null
  }
  return null
}
