export type KernelDataplane = 'wrap' | 'cc' | 'crag'

export function kernelRouteLabel(
  dataplane: unknown,
  cragVersion?: unknown
): string {
  if (dataplane === 'crag' && cragVersion === 'v2') return 'CRAG v2 原生内核'
  if (dataplane === 'crag') return 'CRAG（旧配置已退役）'
  if (dataplane === 'cc') return 'wrap kernel（旧 cc 配置已退役）'
  return 'cli-node + wrap kernel'
}

export function kernelRouteHint(
  dataplane: unknown,
  cragVersion?: unknown
): string {
  if (dataplane === 'crag' && cragVersion === 'v2') {
    return '使用 CRAG v2 原生内核直接运行，不经过 cli-node 与 cli-hop 转发。'
  }
  if (dataplane === 'crag') {
    return '该槽保留旧版 CRAG 配置；当前版本已退役 legacy 兼容内核，请在「内核」页重装 CRAG。'
  }
  if (dataplane === 'cc') {
    return '该槽保留旧 cc 配置；cc-node 已退役，建议在「内核」页切换至 CRAG 或 cli-node + wrap kernel。'
  }
  return 'cli-node 兼容路线：使用 cli-node 托管会话，经 wrap 内核与 cli-hop 转发调用。'
}
