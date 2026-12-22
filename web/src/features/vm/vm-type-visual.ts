export function schedulingPriorityTextClass(level: number): string {
  if (!Number.isInteger(level) || level < 1 || level > 10)
    return 'text-muted-foreground'
  if (level >= 8) return 'text-blue-800 dark:text-blue-200'
  if (level >= 4) return 'text-sky-800 dark:text-sky-300'
  return 'text-slate-600 dark:text-slate-300'
}
