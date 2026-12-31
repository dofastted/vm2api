import { isApiError } from '@/lib/api'

// Do not map credential_mode_unsupported: reused across incompatible endpoints; pass gateway message through.
const HINTS: Record<string, string> = {
  session_stale_relogin:
    'sessionKey 已失效：请重新登录 claude.ai 取新的 sessionKey 再导入。',
  cloudflare_challenge:
    '被 Cloudflare 拦截：当前实例的 SOCKS5 线路已被风控，换一条代理线后重试。',
  import_failed: '导入失败：请确认粘贴的凭证完整无误。',
  proxy_required: '当前实例未绑定健康的 SOCKS5，请先分配代理再操作。',
  session_expired: '授权会话已过期：请重新生成授权链接。',
  session_vm_mismatch: '授权会话与当前实例不匹配：请重新生成授权链接。',
  code_required: '请填写回调 code。',
  worker_credential_import_failed:
    '凭证已获取，但实例凭证服务写入失败：请检查该实例内核与容器状态后重试。',
  placement_forbidden: '只有管理员可以指定目标节点。',
  node_not_found: '目标节点不存在：可能已被移除，请刷新后重选。',
  placement_preflight_failed: '目标节点预检未通过：按下方检查项修复后重试。',
  remote_unsupported:
    '远端节点暂不支持该操作（官方 Claude Code 初装、客户端修复与推理内核切换仅支持本机节点）。',
  kvm_unavailable: '当前宿主或节点无法创建 KVM 虚拟机。',
}

export function importErrorMessage(error: unknown): string {
  const raw = error instanceof Error ? error.message : String(error)
  const code = isApiError(error) ? error.code : ''
  const hint = code ? HINTS[code] : ''
  if (!hint) return raw
  return raw ? `${hint}（${raw}）` : hint
}
