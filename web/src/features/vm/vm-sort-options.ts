/**
 * 列表能选的全部排序：排序键、下拉里的文字、默认方向。工具栏的下拉用它，
 * 列表视图状态（list-view-state）也拿它判断存下来的排序还认不认。
 */
export const VM_SORTS = [
  ['default', '默认排序', 'asc'],
  ['status', '异常优先', 'desc'],
  ['rate', '成功率最低', 'asc'],
  ['requests', '今日请求', 'desc'],
  ['today', '今日花费 · 北京时间', 'desc'],
  ['queue', '排队', 'desc'],
  ['inflight', '在途', 'desc'],
  ['seats', '会话占用', 'desc'],
  ['tokens', '7 天 Token', 'desc'],
  ['perReq', '7 天每请求花费', 'desc'],
  ['slot', '编号顺序', 'asc'],
  ['name', '邮箱 / 名称', 'asc'],
  ['expiry', '订阅到期', 'asc'],
  ['total', '全周期总消耗', 'desc'],
  ['cache', '缓存命中', 'desc'],
  ['remain', '5H 剩余', 'desc'],
  ['7d', '7D 用量', 'desc'],
  ['fable', 'Fable 用量', 'desc'],
  ['models', '可用模型数', 'desc'],
] as const
