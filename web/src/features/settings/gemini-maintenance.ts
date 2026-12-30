import { queryOptions } from '@tanstack/react-query'
import { ApiError, api, isApiError } from '@/lib/api'

const ROOT = '/api/panel/gemini/maintenance'
const MAINTENANCE_STATUS_TIMEOUT_MS = 15_000

export const GEMINI_LOCAL_PREPARE_COMMAND =
  'sudo bash /opt/vm2api/deploy/install.sh prepare-gemini --dir /opt/vm2api'

export const GEMINI_INSTALL_COMMAND =
  'curl -fsSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-gemini.sh | sudo bash -s -- --dir /opt/vm2api'

export const geminiCheckLabels: Record<string, string> = {
  platform: '宿主机架构',
  systemd: 'systemd 服务管理',
  runtime_service: 'Gemini 运行服务',
  maintenance: '维护状态完整性',
  host_bundle: '宿主维护组件版本',
  signed_payload: 'CRAGGemini 签名载荷',
  agy_patch: 'Antigravity CLI 资格补丁',
  agy_version: 'Antigravity CLI 版本',
  pinned_egress: '固定出口代理（kin-egress）',
  runtime_tools: '运行工具依赖',
  ipv4_forwarding: 'IPv4 转发',
  sandbox: '非特权沙箱（bwrap / AppArmor）',
  google_qualification: 'Google 账号资格与真实推理',
  runtime: '运行环境',
}

export const geminiPayloadLabels: Record<string, string> = {
  installed: '已安装',
  invalid: '校验失败',
  missing: '未安装',
  not_installed: '未安装',
  not_configured: '未安装',
  awaiting_redemption: '等待兑换',
  unknown: '未知',
  unverified: '正在验证',
}

export const geminiPhaseLabels: Record<string, string> = {
  queued: '等待执行',
  checking: '检查宿主',
  dependencies: '准备宿主依赖',
  diagnosing: '诊断宿主',
  fetching: '下载签名载荷',
  preparing_runtime: '准备运行文件',
  draining: '排空在途请求（宽限等待）',
  interrupting: '超时强制中断在途任务',
  restoring: '恢复未完成的维护',
  downloading: '下载签名载荷',
  verifying: '验证载荷',
  applying: '应用变更',
  starting: '启动 Gemini 服务',
  verifying_health: '验证宿主服务健康',
  installing: '安装运行环境',
  restarting: '重启 Gemini 服务',
  completed: '执行完成',
  failed: '执行失败',
}

const MAINTENANCE_ERROR_LABELS: Record<string, string> = {
  gemini_maintenance_busy:
    '宿主仍有进行中的 Gemini 授权、终端、推理或维护任务，请空闲后重试',
  gemini_maintenance_unavailable:
    '宿主机维护服务未启动或 socket 不存在，请先执行宿主机初始化',
  gemini_maintenance_denied:
    '控制面无权访问 Gemini 维护服务 socket，请检查用户组或挂载权限',
  gemini_maintenance_timeout: '连接宿主机 Gemini 维护服务超时',
  gemini_maintenance_transport_error: '与宿主机 Gemini 维护服务通信失败',
  gemini_maintenance_protocol_error: '维护服务返回了无法解析的响应',
  gemini_maintenance_unsupported_platform:
    '当前宿主机平台不受支持，仅支持 Linux amd64',
  gemini_maintenance_unsupported_host: 'CRAGGemini 仅支持 Linux amd64 宿主机',
  gemini_payload_unsupported_host:
    '当前宿主机架构不受支持（仅支持 Linux amd64）',
  gemini_maintenance_invalid_socket: 'Gemini 维护服务 socket 路径配置无效',
  gemini_maintenance_invalid_request: '维护请求参数无效',
  gemini_maintenance_invalid_action: '不支持的维护操作类型',
  gemini_maintenance_invalid_release: '目标签名版本标识无效',
  gemini_maintenance_forbidden: '维护服务拒绝访问',
  gemini_maintenance_not_found: '维护服务接口不存在',
  gemini_maintenance_method_not_allowed: '维护服务不支持该请求方法',
  gemini_maintenance_request_timeout: '维护请求超时',
  gemini_maintenance_body_too_large: '维护请求体过大',
  gemini_maintenance_headers_too_large: '维护请求头过大',
  gemini_maintenance_unsupported_media_type: '维护请求格式不受支持',
  gemini_maintenance_snapshot_too_large: '维护状态快照超出大小限制',
  gemini_maintenance_failed: '宿主机维护操作失败',
  gemini_purchase_required:
    '请先购买或兑换有效的 CRAGGemini 宿主机订阅后再下载或更新',
  gemini_maintenance_download_unavailable:
    '云端下载授权服务暂不可用，请稍后重试',
  gemini_maintenance_operation_failed: '宿主机执行维护操作时出错',
  gemini_maintenance_systemd_unavailable:
    '宿主机 systemd 不可用，无法管理 Gemini 服务',
  gemini_maintenance_service_inactive:
    'Gemini 运行服务（vm2api-gemini.service）当前未运行',
  gemini_maintenance_service_start_failed:
    'Gemini 服务启动失败，已自动恢复原版本',
  gemini_maintenance_service_health_failed:
    'Gemini 服务重启后健康探针未通过，已自动原子回滚到上一版本',
  gemini_maintenance_rollback_failed:
    'Gemini 服务启动失败且自动回滚未能恢复，请登录宿主机排查服务日志',
  gemini_maintenance_draining: 'Gemini 宿主服务正在维护排空并重启，请稍后重试',
  gemini_maintenance_incomplete:
    '检测到上次未完成的维护事务，请执行「修复安装」或「恢复推理环境」',
  gemini_host_bundle_outdated:
    '宿主机 Gemini 维护与运行脚本低于控制面要求的最低版本，同步前不能安装、修复或更新 CRAGGemini；请到「设置 › Google › 宿主」复制宿主同步命令（更新 install.sh 后执行 prepare-gemini）',
  gemini_host_bundle_update_available:
    '宿主脚本有更新，不影响安装、修复和更新 CRAGGemini，可在方便时同步',
  gemini_host_sync_unsupported:
    '宿主维护组件还不支持自动同步，需要在宿主机最后手动同步一次，以后会随控制面自动更新',
  gemini_host_sync_unofficial_build:
    '当前控制面不是官方正式版本，不会自动同步宿主组件，请手动同步',
  gemini_maintenance_sync_source_install:
    '这台宿主是源码安装，不会自动同步，请更新源码后手动同步',
  gemini_maintenance_sync_fork_install:
    '宿主组件不是从官方仓库安装的，不会自动同步，请手动同步',
  gemini_maintenance_sync_version_unknown:
    '无法确认宿主正在运行的维护组件版本，请手动同步',
  gemini_maintenance_sync_downgrade_blocked:
    '控制面版本低于宿主组件版本，不会自动降级',
  gemini_maintenance_sync_download_failed:
    '宿主组件下载或校验失败，宿主仍在运行旧版本，请检查宿主机能否访问 GitHub',
  gemini_maintenance_sync_download_failed_timeout:
    '下载宿主组件超时，宿主仍在运行旧版本，请检查宿主机能否访问 GitHub',
  gemini_maintenance_sync_start_failed:
    '宿主机没能启动同步任务，宿主仍在运行旧版本',
  gemini_maintenance_sync_start_failed_timeout:
    '宿主机启动同步任务超时，宿主仍在运行旧版本',
  gemini_maintenance_sync_apply_failed: '替换宿主组件失败，已恢复旧版本',
  gemini_maintenance_sync_restore_failed:
    '替换宿主组件失败，旧版本也没能完整恢复，请在宿主机手动同步',
  gemini_maintenance_sync_interrupted: '宿主组件同步中途被打断，没有完成',
  gemini_maintenance_lock_invalid:
    '维护锁文件属主或权限异常，请联系宿主机管理员修复',
  gemini_maintenance_journal_invalid: '维护事务日志损坏，请由宿主机管理员核查',
  gemini_maintenance_egress_unverified: '尚未完成固定出口（kin-egress）校验',
  gemini_maintenance_egress_invalid:
    '固定出口（kin-egress）文件缺失或校验不通过',
  gemini_maintenance_egress_pin_mismatch:
    '宿主 kin-egress 摘要与发行清单不一致，请先更新控制面与宿主维护服务',
  gemini_maintenance_agy_missing:
    '缺少 Antigravity CLI（agy）或不可执行，请执行「修复安装」',
  gemini_maintenance_agy_unsupported:
    '当前 Antigravity CLI（agy）不是已验证的版本，请在宿主机运行 prepare-gemini，将自动换为已验证版本',
  gemini_maintenance_agy_patch_missing:
    '检测到 Antigravity CLI（agy）尚未应用资格补丁，请执行「修复安装」或在宿主机运行 prepare-gemini 自动补丁',
  gemini_maintenance_agy_patch_unknown:
    '无法识别当前 Antigravity CLI（agy）的资格补丁签名（可能版本不匹配），未修改二进制文件',
  gemini_maintenance_agy_patch_unverified:
    '尚未完成 Antigravity CLI（agy）资格补丁检查',
  gemini_maintenance_agy_patch_failed:
    '应用 Antigravity CLI（agy）资格补丁失败，原文件未改动',
  gemini_maintenance_ipv4_forwarding_disabled:
    '宿主机未开启 IPv4 转发（net.ipv4.ip_forward=0）',
  gemini_sandbox_apparmor_restricted:
    '宿主机 AppArmor 限制了非特权 user namespace，导致 Gemini 沙箱无法启动；请执行「修复安装」或在宿主机运行 prepare-gemini',
  gemini_sandbox_unavailable:
    '宿主机非特权沙箱（bwrap）不可用，请检查宿主机 bubblewrap、内核 userns 配置与服务日志',
  gemini_crag_host_dir_permission_denied:
    '宿主机非特权沙箱无法访问 CRAGGemini 公共授权目录（上级目录或目录权限拒绝）；请保持 data/private 为 0700，同步最新 Gemini 宿主脚本并检查宿主挂载日志',
  gemini_crag_host_dir_missing:
    '宿主机 CRAGGemini 公共授权目录缺失或路径无效，请检查 Gemini 宿主配置与订阅存储目录',
  gemini_maintenance_sandbox_unverified: '尚未完成非特权沙箱（bwrap）实测检查',
  gemini_maintenance_apparmor_unavailable:
    '宿主机启用了 AppArmor userns 限制，但缺少 apparmor_parser、ABI 4.0 或 apparmor.service 未加载',
  gemini_maintenance_apparmor_policy_conflict:
    '检测到非 vm2api 托管的 /etc/apparmor.d/vm2api-gemini 策略或符号链接，拒绝覆盖',
  gemini_maintenance_apparmor_load_failed:
    '加载 vm2api-gemini AppArmor 策略失败，请检查宿主机 AppArmor 状态与日志',
  gemini_maintenance_apparmor_load_failed_timeout:
    '加载 vm2api-gemini AppArmor 策略超时，请检查宿主机 AppArmor 状态与日志',
  gemini_maintenance_google_not_tested:
    '本地自检不含 Google 账号资格与真实推理，请在下方手动试聊验证',
  gemini_oauth_tools_missing:
    '宿主机缺少必需运行工具（ip/nft/setpriv/bwrap/curl/openvt 等）',
  gemini_release_redemption_required: '当前签名版本需要完成 CRAG 兑换激活',
  gemini_maintenance_downgrade_blocked:
    '目标版本低于当前已安装版本，不会自动降级；如需退回上一版请使用回滚',
  gemini_maintenance_unknown_release:
    '当前宿主维护服务不支持所选版本，请先在宿主机更新维护服务（prepare-gemini）',
  gemini_maintenance_repair_release_unknown:
    '无法识别当前已安装载荷对应的发行版本',
  gemini_maintenance_fetch_failed:
    '下载 CRAGGemini 签名载荷失败，请检查宿主机网络、分发服务连通性与维护组件完整性后重试',
  gemini_maintenance_payload_invalid:
    'CRAGGemini 签名载荷校验失败，原版本未改动',
  gemini_maintenance_payload_incomplete: 'CRAGGemini 签名载荷文件不完整',
  gemini_maintenance_payload_changed: '检测到签名载荷文件在验证后发生变更',
  gemini_maintenance_payload_unverified: '签名载荷尚未完成验证',
  gemini_maintenance_payload_pin_mismatch:
    '下载内容与宿主机可信公钥或校验摘要不匹配，原版本未改动',
  gemini_maintenance_release_payload_mismatch:
    '发行清单与目标版本号不匹配，原版本未改动',
  gemini_maintenance_update_requires_valid_payload:
    '当前尚未安装有效的 CRAGGemini 载荷，请先执行安装',
  gemini_maintenance_cli_incompatible:
    '所选 CLI 版本与当前已安装原生组件不兼容',
  gemini_cli_incompatible: '所选 CLI 版本与当前已安装原生组件不兼容',
  gemini_maintenance_rollback_invalid: '上一版本备份无效或缺失，无法回滚',
  gemini_maintenance_default_trust_conflict:
    '默认信任配置存在冲突，请检查宿主机维护配置',
  gemini_maintenance_unsupported_service_config:
    '检测到自定义 Gemini systemd 配置，维护服务拒绝覆盖；请先由宿主管理员迁移',
  gemini_maintenance_dependencies_missing:
    '宿主机缺少运行工具，请先补齐依赖后再试',
  gemini_maintenance_dependencies_failed:
    '宿主机依赖安装失败，请检查包管理器与网络',
  gemini_maintenance_manual_source_required:
    '检测到手动信任配置，请通过宿主机命令管理该载荷源',
  gemini_maintenance_manual_source_configured:
    '当前配置了手动载荷源，不能按版本目录覆盖',
  gemini_maintenance_runtime_unreachable:
    '无法联系运行中的 Gemini 宿主服务，请先检查 vm2api-gemini.service',
  gemini_maintenance_atomic_exchange_unavailable:
    '宿主机文件系统不支持原子替换操作',
  gemini_maintenance_atomic_exchange_failed:
    '原子切换运行目录失败，原版本未改动',
  maintenance_endpoint_missing: '控制面未提供 Gemini 维护接口，请先升级控制面',
}

const UNCERTAIN_SUBMIT_CODES = new Set([
  'gemini_maintenance_timeout',
  'gemini_maintenance_transport_error',
  'gemini_maintenance_request_timeout',
])

export function geminiMaintenanceCodeLabel(
  code?: string | null
): string | null {
  if (!code) return null
  return MAINTENANCE_ERROR_LABELS[code] || null
}

export function geminiMaintenanceErrorMessage(code?: string | null) {
  if (!code)
    return '宿主未返回错误代码，请前往「设置 › Google › 宿主」查看诊断结果。'
  const label = geminiMaintenanceCodeLabel(code)
  return label
    ? `${label}。`
    : `操作失败（${code}），请前往「设置 › Google › 宿主」查看诊断结果。`
}

export type MaintenanceSubmitErrorView = {
  kind: 'rejected' | 'uncertain'
  title: string
  detail: string
  code: string
}

export function classifyMaintenanceSubmitError(
  error: unknown
): MaintenanceSubmitErrorView {
  const code = isApiError(error) ? error.code : ''
  const label = geminiMaintenanceCodeLabel(code)
  const uncertain =
    !isApiError(error) ||
    error.status === 0 ||
    error.status === 408 ||
    error.status === 502 ||
    error.status === 504 ||
    UNCERTAIN_SUBMIT_CODES.has(code)
  if (uncertain) {
    return {
      kind: 'uncertain',
      title: '未能确认任务已提交',
      detail: label
        ? `${label}。请先刷新并查看最新任务状态，确认未重复执行后再试。`
        : '网络中断或请求超时，请先刷新并查看最新任务状态，确认未重复执行后再试。',
      code,
    }
  }
  const deterministic =
    (error.status >= 400 && error.status < 500) || error.status === 503
  const reason =
    label ||
    (error.message && error.message !== code
      ? error.message
      : '服务端拒绝了此次操作')
  if (deterministic) {
    return {
      kind: 'rejected',
      title: `任务未提交：${reason}`,
      detail:
        code === 'gemini_maintenance_busy'
          ? '宿主当前有进行中的任务，请等待授权、终端、推理或维护任务结束后重试；如需立即切换，可在确认框中开启「强制更新（5–10s 排空后中断在途请求并无损恢复）」。'
          : '服务端已明确拒绝本次维护请求，不会启动后台任务。',
      code,
    }
  }
  return {
    kind: 'uncertain',
    title: '未能确认任务已提交',
    detail: `${reason}。请先刷新查看最新任务状态。`,
    code,
  }
}

export function geminiReleaseVersionLabel(tag?: string | null) {
  if (!tag) return ''
  const match = /-gemini-(\d+\.\d+\.\d+(?:-rc\.\d+)?)$/.exec(tag)
  return match?.[1] || tag
}

function parseGeminiVersionTuple(
  value?: string | null
): [number, number, number, number, number] | null {
  const match = /^(\d{1,9})\.(\d{1,9})\.(\d{1,9})(?:-rc\.(\d{1,9}))?$/.exec(
    String(value || '').trim()
  )
  if (!match) return null
  return [
    Number(match[1]),
    Number(match[2]),
    Number(match[3]),
    match[4] ? 0 : 1,
    match[4] ? Number(match[4]) : 0,
  ]
}

export function compareGeminiVersions(
  left?: string | null,
  right?: string | null
): number | null {
  const a = parseGeminiVersionTuple(left)
  const b = parseGeminiVersionTuple(right)
  if (!a || !b) return null
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return a[i] < b[i] ? -1 : 1
  }
  return 0
}

export function buildGeminiHostUpgradeCommand(
  controlPlaneVersion?: string | null,
  installDir?: string | null
): string {
  const dir =
    typeof installDir === 'string' &&
    /^\/[A-Za-z0-9._/-]{1,240}$/.test(installDir)
      ? installDir
      : '/opt/vm2api'
  const cleanVer = String(controlPlaneVersion || '')
    .trim()
    .replace(/^v/, '')
  if (/^\d{1,9}\.\d{1,9}\.\d{1,9}(?:-rc\.\d{1,9})?$/.test(cleanVer)) {
    // Source installs copy local scripts and may have fetched the release without tags.
    // Only image installs can safely pin a stale or missing VERSION before prepare-gemini.
    return `sudo bash -c 'set -e
cd ${dir}
if [[ -e .git || -L .git ]]; then
  if ! version=$(git show HEAD:VERSION) || [[ "\${version#v}" != "${cleanVer}" ]] ||
     ! git diff --quiet HEAD -- VERSION deploy/install.sh deploy/payload.json "deploy/gemini*" \\
       "scripts/*gemini*"; then
    echo "无法确认宿主源码与控制面一致，请先同步 v${cleanVer} 源码再重试。" >&2
    exit 1
  fi
else
  curl -fsSL https://raw.githubusercontent.com/dofastted/vm2api/v${cleanVer}/deploy/install.sh -o deploy/install.sh.new
  mv -f deploy/install.sh.new deploy/install.sh
  echo ${cleanVer} > VERSION
fi
bash ${dir}/deploy/install.sh prepare-gemini --dir ${dir}'`
  }
  return `curl -fsSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install-gemini.sh | sudo bash -s -- --dir ${dir}`
}

/**
 * The control plane's verdict on the host bundle; the panel never compares
 * versions itself. `outdated` refuses payload jobs, `update_available` does
 * not, `null` = no verdict.
 */
export function geminiHostBundleState(
  snapshot: Pick<MaintenanceSnapshot, 'checks'>
): 'current' | 'update_available' | 'outdated' | null {
  const check = snapshot.checks.find((item) => item.id === 'host_bundle')
  if (!check) return null
  if (check.code === 'gemini_host_bundle_outdated') return 'outdated'
  return check.code === 'gemini_host_bundle_update_available'
    ? 'update_available'
    : 'current'
}

export type GeminiHostSyncText = {
  title: string
  detail: string
  code: string | null
  /** Nobody has to do anything on the host; the command is only a fallback. */
  automatic: boolean
  active: boolean
  canSync: boolean
  showCommand: boolean
}

const SYNC_PHASE_LABELS: Record<string, string> = {
  checking: '检查宿主',
  fetching: '下载安装脚本',
  installing: '下载、校验并替换维护组件',
}

/** What the panel says about the host component sync; `null` = nothing to say. */
export function geminiHostSyncText(
  snapshot: Pick<MaintenanceSnapshot, 'host_sync'>
): GeminiHostSyncText | null {
  const sync = snapshot.host_sync
  if (!sync) return null
  const text = (
    title: string,
    detail: string,
    rest: Partial<GeminiHostSyncText> = {}
  ): GeminiHostSyncText => ({
    title,
    detail,
    code: null,
    automatic: false,
    active: false,
    canSync: false,
    showCommand: false,
    ...rest,
  })
  const reason = (fallback: string) =>
    geminiMaintenanceCodeLabel(sync.reason) ?? fallback
  const dropped = sync.queue_error
    ? `CRAGGemini 没有更新，仍是原来的版本：${geminiMaintenanceCodeLabel(sync.queue_error) ?? sync.queue_error}。`
    : ''
  switch (sync.state) {
    case 'syncing': {
      const phase = sync.phase
        ? (SYNC_PHASE_LABELS[sync.phase] ?? geminiPhaseLabels[sync.phase])
        : null
      return text(
        '正在同步宿主组件',
        `${phase ? `${phase}。` : ''}不会中断进行中的请求。${
          sync.queued_update ? '同步成功后会接着更新 CRAGGemini。' : ''
        }`,
        { automatic: true, active: true }
      )
    }
    case 'pending':
      return text(
        '宿主组件待同步',
        `${dropped}控制面会自动同步，不会中断进行中的请求。`,
        { automatic: true, canSync: true, showCommand: true }
      )
    case 'waiting_idle':
      return text(
        '宿主运行脚本待同步',
        `${dropped}维护组件已是新版本。宿主空闲时会自动替换运行脚本并重启 Gemini 服务，不会强制中断请求。`,
        { automatic: true, canSync: true }
      )
    case 'failed':
      return text(
        '宿主组件同步失败',
        `${dropped}${reason('宿主没有返回可识别的原因')}。${
          sync.gave_up
            ? '已停止自动重试，可以再试一次，或在宿主机运行手动命令。'
            : '稍后会自动重试，也可以在宿主机运行手动命令。'
        }`,
        { code: sync.reason, canSync: true, showCommand: true }
      )
    case 'manual':
      return text(
        sync.reason === 'gemini_host_sync_unsupported'
          ? '宿主组件需要最后一次手动同步'
          : '宿主组件需要手动同步',
        `${dropped}${reason('这台宿主不能自动同步')}。`,
        { code: sync.reason, showCommand: true }
      )
    default:
      return dropped
        ? text('CRAGGemini 没有更新', dropped, { code: sync.queue_error })
        : null
  }
}

/** A sync is running, or an update waits for one: no other job may start. */
export function geminiHostSyncBusy(
  snapshot?: Pick<MaintenanceSnapshot, 'host_sync'>
) {
  const sync = snapshot?.host_sync
  return sync?.state === 'syncing' || sync?.queued_update === true
}

export type GeminiHostUpgradeHint =
  | {
      kind: 'outdated' | 'update_available'
      hostVersion: string | null
      command: string | null
      sync: GeminiHostSyncText | null
    }
  | { kind: 'syncing'; sync: GeminiHostSyncText | null }
  | { kind: 'unknown'; reason: 'service' | 'status' | 'version' }

/**
 * What the panel upgrade result has to say about the Google host: nothing when
 * it is current or was never installed, and never "run this" on a guess.
 */
export function geminiHostUpgradeHint(
  status: MaintenanceStatus | undefined,
  failed: boolean
): GeminiHostUpgradeHint | null {
  if (!status) return failed ? { kind: 'unknown', reason: 'status' } : null
  if (!status.available) {
    if (status.host_syncing) return { kind: 'syncing', sync: null }
    // No field: an older control plane (rollback), or a failure other than a
    // missing service on a host that does not say whether it was installed.
    if (status.host_installed === undefined) {
      return status.code === 'gemini_maintenance_unavailable' ||
        status.code === 'maintenance_endpoint_missing' ||
        status.code === 'gemini_maintenance_unsupported_platform'
        ? null
        : { kind: 'unknown', reason: 'status' }
    }
    return status.host_installed === false
      ? null
      : { kind: 'unknown', reason: 'service' }
  }
  const { host_bundle_version: host, control_plane_version: control } = status
  if (!status.service.installed && status.payload.state === 'not_configured') {
    return null
  }
  const sync = geminiHostSyncText(status)
  if (sync?.automatic) return { kind: 'syncing', sync }
  const bundle = geminiHostBundleState(status)
  if (bundle === 'outdated' || bundle === 'update_available') {
    return {
      kind: bundle,
      hostVersion: host ?? null,
      // Without the real directory there is no command to copy. With it, an
      // image install downloads the matching installer before running it.
      command: status.install_dir
        ? buildGeminiHostUpgradeCommand(control, status.install_dir)
        : null,
      sync,
    }
  }
  return bundle === null ? { kind: 'unknown', reason: 'version' } : null
}

export const maintenanceActionLabels = {
  diagnose: '诊断宿主',
  install: '安装运行环境',
  repair: '修复安装',
  recover: '恢复推理环境',
  update_cli: '仅更新 CLI',
  update_native: '更新 CRAGGemini',
  rollback: '回滚上一版',
} as const

type MaintenanceAction = keyof typeof maintenanceActionLabels

export type MaintenanceJobRequest =
  | {
      action: 'update_cli' | 'update_native'
      release_id: string
      force?: boolean
    }
  | { action: 'install'; release_id?: string; force?: boolean }
  | {
      action: 'repair' | 'recover' | 'rollback'
      release_id?: never
      force?: boolean
    }
  | {
      action: 'diagnose'
      release_id?: never
      force?: never
    }

export type MaintenanceRequest =
  | MaintenanceJobRequest
  // The control plane fills in the version; the browser never names one.
  | { action: 'sync_host'; release_id?: never; force?: never }

export type MaintenanceRelease = {
  id: string
  version: string
  cli_version: string
  installed: boolean
  compatible: boolean
}

export type MaintenanceSnapshot = {
  available: true
  install_dir: string | null
  service: { installed: boolean; active: boolean }
  payload: {
    state: string
    version: string | null
    cli_version: string | null
    activation_required: boolean
    issue: string | null
  }
  releases: MaintenanceRelease[]
  rollback: { available: boolean; version: string | null }
  checks: {
    id: string
    state: 'pass' | 'fail' | 'warning'
    code: string | null
  }[]
  job: {
    id: string
    action: MaintenanceAction
    status: 'running' | 'completed' | 'failed'
    phase: string
    error_code: string | null
    started_at: string
    finished_at: string | null
  } | null
  supports_remote_releases?: boolean
  host_bundle_version?: string | null
  control_plane_version?: string | null
  host_sync?: {
    state:
      'current' | 'manual' | 'syncing' | 'pending' | 'waiting_idle' | 'failed'
    reason: string | null
    runtime: 'current' | 'pending' | 'not_installed' | 'unknown' | null
    stage: 'maintenance' | 'runtime' | null
    phase: string | null
    gave_up: boolean
    queued_update: boolean
    queue_error: string | null
  }
}

export type MaintenanceStatus =
  | MaintenanceSnapshot
  | {
      available: false
      bootstrap_required: boolean
      code: string
      /** Only with `gemini_maintenance_unavailable`; `null` = unreadable. */
      host_installed?: boolean | null
      /** The service is away because a running sync is replacing it. */
      host_syncing?: boolean
    }

export const maintenanceQueryOptions = queryOptions({
  queryKey: ['panel', 'gemini-maintenance'] as const,
  queryFn: async ({ signal }): Promise<MaintenanceStatus> => {
    // The backend answers within its own 8s socket timeout; never let a
    // stalled request leave the status view loading forever.
    const controller = new AbortController()
    const abort = () => controller.abort()
    const timer = setTimeout(abort, MAINTENANCE_STATUS_TIMEOUT_MS)
    if (signal.aborted) abort()
    else signal.addEventListener('abort', abort, { once: true })
    try {
      const status = await api<MaintenanceStatus>(ROOT, {
        signal: controller.signal,
        cache: 'no-store',
      })
      if (status?.available === true || status?.available === false)
        return status
      throw new ApiError('维护接口返回了无法识别的状态。', 502)
    } catch (error) {
      if (isApiError(error) && error.status === 404) {
        return {
          available: false,
          bootstrap_required: true,
          code: 'maintenance_endpoint_missing',
        }
      }
      if (controller.signal.aborted && !signal.aborted) {
        throw new ApiError(
          '读取宿主维护状态超时',
          0,
          'gemini_maintenance_timeout'
        )
      }
      throw error
    } finally {
      clearTimeout(timer)
      signal.removeEventListener('abort', abort)
    }
  },
  networkMode: 'always',
  retry: false,
  refetchInterval: (query) => {
    const status = query.state.data
    if (!status) return false
    if (!status.available) return status.host_syncing ? 1500 : false
    if (
      status.job?.status === 'running' ||
      status.payload.state === 'unverified' ||
      geminiHostSyncBusy(status)
    )
      return 1500
    // The control plane acts on these by itself, at most once a minute.
    const sync = status.host_sync
    return sync?.state === 'pending' ||
      sync?.state === 'waiting_idle' ||
      (sync?.state === 'failed' && !sync.gave_up)
      ? 30_000
      : false
  },
  refetchIntervalInBackground: false,
})

export async function startMaintenance({
  action,
  release_id,
  force,
}: MaintenanceRequest) {
  const payload: Record<string, unknown> = { action }
  if (release_id) payload.release_id = release_id
  if (force === true) payload.force = true
  const snapshot = await api<MaintenanceSnapshot>(`${ROOT}/jobs`, {
    method: 'POST',
    body: JSON.stringify(payload),
  })
  // Host syncs are not in `job`, and neither is an update that waits for one.
  const synced =
    action === 'sync_host' ||
    (action === 'update_native' && snapshot?.host_sync?.queued_update === true)
  if (
    snapshot?.available !== true ||
    (!synced && snapshot.job?.action !== action)
  ) {
    throw new ApiError('维护接口未返回此操作的任务状态。', 502)
  }
  return snapshot
}
