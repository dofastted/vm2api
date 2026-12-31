export function resyncDraft<D>(
  draft: D | null,
  base: D | null,
  next: D,
  differs: (a: D, b: D) => boolean
): D {
  if (draft === null || base === null) return next
  if (!differs(draft, base)) return next
  return differs(draft, next) ? draft : next
}
