/**
 * 管理员「预览为」客户时的占位策略：只在同一个预览客户（`as`，查询键第 5 位）
 * 内沿用旧数据过渡；换客户时返回 `undefined`，不能把上一个客户的记录挂在新
 * 用户名下（查询键形如 `['panel', 'gv', 'logs' | 'stats', range, as]`）。
 */
export function keepPreviousForSameAs(as: string) {
  return <T>(
    prev: T | undefined,
    prevQuery?: { queryKey: readonly unknown[] }
  ): T | undefined => (prevQuery?.queryKey[4] === as ? prev : undefined)
}
