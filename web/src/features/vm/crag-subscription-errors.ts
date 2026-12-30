import { isApiError } from '@/lib/api'

/**
 * 宿主订阅（按槽位计）相关错误码的唯一文案表。
 *
 * 单独成文件而不是挂在某个组件上：两个面板都要用它，挂在组件文件里会让那个
 * 文件既导出组件又导出常量（`react-refresh/only-export-components`），而且
 * 「谁先 import 谁」会变成一种隐含的主从关系。
 *
 * 同一个错误码只在这里写一句。授权编辑器展开复用本表，只另写本槽授权与设备
 * 授权独有的码 —— 历史上这两处各写一份，`license_payload_key_mismatch` 就曾
 * 在两边措辞不同。
 *
 * 用户侧只有两个数字：「充值可用槽位」与「使用中的槽位」（真正在运行调度的
 * CRAG 内核数）。文案只引用这两个名字，满了就引导继续充值 —— 不要引入第三个
 * 叫法，也不要提及当前不存在的用户动作。
 */
export const cragSubscriptionErrors: Record<string, string> = {
  slot_limit_reached:
    '使用中的槽位已达到充值可用槽位。请继续充值，或先停止其他正在运行的 CRAG 槽。',
  host_subscription_inactive:
    '本机没有有效订阅。请在「订阅 CRAG」充值并兑换后再绑定。',
  host_binding_conflict: '此槽的设备身份与原绑定不一致，未绑定。',
  crag_subscription_target_unready:
    '此槽暂不能绑定订阅。请确认使用可信 CRAG 包，且未绑定其他有效授权。',
  crag_subscription_target_changed: '目标槽或内核已变化，请核对后重试。',
  crag_subscription_sync_pending:
    '上次订阅变更尚未同步。请先点「继续同步」完成，再进行新的绑定或兑换。',
  crag_subscription_busy: '另一项宿主订阅操作正在处理，请稍后再试。',
  crag_subscription_origin_denied:
    '当前页面来源校验未通过，请刷新面板或检查反向代理 Host / Origin 配置后重试。',
  crag_subscription_host_package_unready:
    '请先在「授权与内核文件」拉取可信 CRAG 发行包后再试。',
  crag_subscription_storage_unavailable:
    '本机订阅数据目录不可读写或权限异常，请检查宿主数据目录权限后重试。',
  crag_subscription_host_identity_unavailable:
    '当前环境无法读取宿主机标识来源，请检查宿主机 machine-id 配置后重试。',
  crag_subscription_authority_unavailable:
    '尚未确认操作结果，请在同一目标槽重试，不必重新购买。',
  payload_key_unknown:
    '授权服务未登记此内核载荷。已到账的槽位会保留，可在兼容槽位使用。',
  payload_key_conflict:
    '内核版本冲突：本槽或此码已绑定另一版 CRAG 内核包，未能换签。请改用原内核版本。',
  license_payload_key_mismatch:
    '注册码对应另一版 CRAG 内核。请复制含载荷 ID 的机器码，向授权方申请匹配当前版本的注册码。',
  redeem_unavailable: '订阅兑换码无效、已过期或已使用，请核对原码。',
  host_redeem_conflict: '此订阅兑换码已在其他宿主机兑换，不能用于本机。',
  not_found: '授权服务找不到当前宿主机的订阅或槽位。',
  auth_forbidden: '授权服务不接受当前宿主机的订阅凭据。',
  host_transfer_cooldown:
    '本机上次注销的时间太近，兑换券还不能再次转移。请等冷却期结束后重试。',
}

/**
 * 「从其他设备迁移」这条路径独有的文案。
 *
 * 和上表分开，是因为同一个码在这里含义不同：`not_found` 在状态刷新时是「找不到
 * 本机订阅」，在这里却是「这个订单号没有登记过兑换券」；`redeem_unavailable` 在
 * 兑换时是「券码无效」，在这里是「这张券与同机其他券共享合并额度、不能单独迁」。
 * 上表按码索引、没有动作维度，装不下这种分歧 —— 覆盖它会让另一条路径说错话。
 *
 * 查不到就回落到上表，所以这里只写确实有分歧的码。
 */
export const cragHostMigrateErrors: Record<string, string> = {
  not_found: '未在原宿主机 ID 下找到可迁移的订阅、兑换券或历史订单。',
  auth_forbidden:
    '归属校验未通过：请核对原宿主机 ID，以及属于该宿主机的历史订单号或原兑换码。',
  crag_subscription_invalid_request:
    '请输入有效的原宿主机 ID（不能与本机相同）及原订单号或兑换码。',
  invalid_request:
    '请输入有效的原宿主机 ID（不能与本机相同）及原订单号或兑换码。',
}

export const cragOrderClaimErrors: Record<string, string> = {
  not_found:
    '没有找到这个订单号对应的兑换券。请核对原订单上的订单号；若这张券是在「按订单号迁移」上线前兑换的，请改用原券码迁移。',
  redeem_unavailable:
    '这张券与原机器上的其他兑换券共享一个合并额度窗口，不能单独迁移。请在原机器上注销整台订阅。',
  request_conflict:
    '这个订单号已登记到另一张兑换券。请保留原订单并联系管理员核对，不要重复兑换。',
}

/**
 * 自助恢复凭据失败后的成因说明（`CragHostStatus.credential_recovery`）。
 *
 * 和上表分开：这些不是某次请求的错误码，而是一个持续存在、只能由运维清除的
 * 状态 —— 授权服务不认本机凭据，而本机又没能自行换回来。不说明的话，面板会
 * 一直显示正常，直到某次兑换莫名失败。
 *
 * 按同一条约定：只陈述事实与可查的线索，不提及当前不存在的用户动作。
 */
export const cragCredentialRecoveryFaults: Record<string, string> = {
  host_id_collision:
    '本机的设备标识与另一台设备相同，授权服务因此不接受本机凭据。常见于从同一镜像克隆、未重置 /etc/machine-id 的 VPS。请点击「重建本机标识」生成新标识，完成后前往「凭订单号取回」输入原订单号恢复订阅。',
  failed: '本机凭据未能自动换回，授权服务仍不接受。已运行的槽不受影响。',
  not_activated:
    '授权服务拒绝了本机凭据，且本机没有本地授权记录（常见于从同一镜像克隆、共用设备标识，或重置数据目录后丢失原凭据）。请点击「重建本机标识」生成新标识，完成后前往「凭订单号取回」输入原订单号恢复订阅。',
}

const AUTHORITY_REQUEST_ID_RE =
  /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i

const RAW_CODE_MESSAGE_RE = /^(?:[a-z0-9_.-]+|HTTP\s+\d{3})$/i

export function extractAuthorityRequestId(error: unknown): string | undefined {
  if (!isApiError(error)) return undefined
  const id = (error.details as { authority_request_id?: unknown } | undefined)
    ?.authority_request_id
  return typeof id === 'string' && AUTHORITY_REQUEST_ID_RE.test(id)
    ? id
    : undefined
}

export function extractCredentialRecovery(
  error: unknown
): CragOrderActivationRecovery | undefined {
  if (!isApiError(error)) return undefined
  const recovery = (error.details as { recovery?: unknown } | undefined)
    ?.recovery
  return recovery === 'host_id_collision' ||
    recovery === 'not_activated' ||
    recovery === 'failed'
    ? recovery
    : undefined
}

export type RecoveryInputKind =
  'empty' | 'legacy_gemini' | 'voucher' | 'order' | 'invalid'

const ORDER_ID_RE = /^[0-9a-zA-Z_-]{1,64}$/

export function classifyRecoveryInput(raw: string): RecoveryInputKind {
  const value = raw.trim()
  if (!value) return 'empty'
  if (value.startsWith('CGG1-')) return 'legacy_gemini'
  if (value.startsWith('CRAGR1.')) return 'voucher'
  if (ORDER_ID_RE.test(value)) return 'order'
  return 'invalid'
}

export type FriendlyErrorDetail = {
  message: string
  code?: string
  recovery?: string
  requestId?: string
  status?: number
  detail?: string
}

export function describeRebuildIdentityFailureDetail(
  error: unknown,
  product: 'crag-v2' | 'craggemini' = 'crag-v2'
): FriendlyErrorDetail {
  const label =
    product === 'craggemini' ? 'CRAG Gemini 设备标识' : '本机设备标识'
  const requestId = extractAuthorityRequestId(error)
  const recovery = extractCredentialRecovery(error)
  if (isApiError(error)) {
    const base = {
      code: error.code || undefined,
      recovery,
      requestId,
      status: error.status || undefined,
    }
    switch (error.code) {
      case 'forbidden':
        return {
          ...base,
          message: `当前账号没有管理员权限，无法重建${label}。请使用管理员账号重新登录后，再打开「高级 → 重建本机标识」重试。`,
        }
      case 'crag_subscription_origin_denied':
        return {
          ...base,
          message: `当前页面来源校验未通过，重建${label}请求被拒绝。请刷新面板页面或检查反向代理 Host / Origin 配置后，重新点击「重建本机标识」。`,
        }
      case 'crag_subscription_busy':
      case 'gemini_subscription_busy':
        return {
          ...base,
          message: `当前有另一项订阅操作正在执行，暂无法重建${label}。请等待几秒后，重新点击「重建本机标识」。`,
        }
      case 'crag_subscription_storage_unavailable':
        return {
          ...base,
          message: `本机订阅数据目录不可写或权限异常，无法保存新的${label}。请检查宿主机订阅数据目录权限后，回到「重建本机标识」重试。`,
        }
      case 'crag_subscription_host_identity_unavailable':
        return {
          ...base,
          message: `当前环境无法读取可用的宿主机标识来源，无法生成新的${label}。请检查宿主机 machine-id 配置后，回到「重建本机标识」重试。`,
        }
      case 'license_invalid':
      case 'license_unconfigured':
        return {
          ...base,
          message: `本机订阅存储目录或授权配置异常，无法写入新的${label}。请检查数据目录权限与宿主配置后，回到「重建本机标识」重试。`,
        }
      case 'crag_subscription_sync_pending':
      case 'gemini_subscription_sync_pending':
        return {
          ...base,
          message: `上一笔订阅变更尚未同步完成。请先前往「高级 → 授权与内核文件」点击「继续同步」，完成后再回到「重建本机标识」重试。`,
        }
      default: {
        const msg = error.message.trim()
        const readable =
          msg.length > 0 && msg !== error.code && !RAW_CODE_MESSAGE_RE.test(msg)
        return {
          ...base,
          detail: readable ? msg : undefined,
          message: readable
            ? `重建${label}未成功（${msg}）。请先前往「高级 → 授权与内核文件」刷新本机订阅，确认状态后再重试。`
            : `重建${label}未成功，服务端暂时未能完成处理。请先前往「高级 → 授权与内核文件」刷新本机订阅，或检查宿主日志后重试。`,
        }
      }
    }
  }
  const reason = error instanceof Error ? error.message.trim() : ''
  return {
    detail: reason || undefined,
    message: reason
      ? `暂时连不上服务，未能完成重建${label}。请检查网络连接或服务状态后，重新点击「重建本机标识」。`
      : `未能收到服务响应，无法确认是否完成重建${label}。请先前往「高级 → 授权与内核文件」刷新本机订阅，确认状态后再重试。`,
  }
}

export function describeRebuildIdentityFailure(
  error: unknown,
  product: 'crag-v2' | 'craggemini' = 'crag-v2'
): string {
  const res = describeRebuildIdentityFailureDetail(error, product)
  if (res.detail && !res.message.includes(res.detail)) {
    return `${res.message}（详情：${res.detail}）`
  }
  return res.message
}

export function describeRecoveryError(
  error: unknown,
  {
    action,
    product,
    hasQuota,
  }: {
    action: 'claim' | 'redeem'
    product: 'crag-v2' | 'craggemini'
    hasQuota: boolean
  }
): FriendlyErrorDetail {
  const productLabel = product === 'craggemini' ? 'CRAG Gemini ' : ''
  const requestId = extractAuthorityRequestId(error)
  const recovery = extractCredentialRecovery(error)
  if (!isApiError(error)) {
    const reason = error instanceof Error ? error.message.trim() : ''
    return {
      detail: reason || undefined,
      message:
        '暂时连不上服务，还没有确认取回结果，你的订单和额度都没有丢。请检查网络后稍等几秒，直接再点一次「取回到本机」。',
    }
  }
  const base = {
    code: error.code || undefined,
    recovery,
    requestId,
    status: error.status || undefined,
  }
  switch (error.code) {
    case 'auth_forbidden':
      if (hasQuota) {
        return {
          ...base,
          message: `授权中心拒绝了本机 ${productLabel}凭据。因为这台机器已有本地授权，系统不会自动更换标识以免影响现有槽位。请先展开下方「高级」→「授权与内核文件」刷新确认；确认需要更换时再点「重建本机标识」。`,
        }
      }
      return {
        ...base,
        message: `授权中心拒绝了本机 ${productLabel}凭据（可能是本机标识与其他机器冲突，自动更换后仍未通过校验）。请展开下方「高级」→「重建本机标识」手动重建一次，完成后再回来输入原订单号或兑换码。`,
      }
    case 'not_found':
      return {
        ...base,
        message:
          action === 'claim'
            ? '没有找到这笔订单对应的订阅记录。请核对付款账单里的订单号后重试；如果是早期使用兑换码激活的订单，请直接在这个输入框里粘贴原兑换码（CRAGR1.…）。'
            : `授权中心未找到对应的 ${productLabel}订阅记录，请核对后重试。`,
      }
    case 'redeem_unavailable':
      return {
        ...base,
        message:
          action === 'claim'
            ? '这笔订单与原机器上的其他订单共享一份合并额度，不能单独挪走。请展开下方「高级」使用「整机迁移」把整台机器一起搬过来，或在原机器上先「整机解绑」。'
            : '这张兑换码无效、已过期或已被使用。请核对原兑换码；如果要把已激活的额度搬到本机，请直接在这里输入付款时的订单号。',
      }
    case 'host_redeem_conflict':
      return {
        ...base,
        message:
          '这张兑换码已经绑定在另一台机器上了。如果要把额度搬到本机，请直接在这个输入框里改填付款时的订单号，或展开下方「高级」使用「整机迁移」。',
      }
    case 'request_conflict':
      return {
        ...base,
        message:
          '这笔订单号已登记到另一份订阅记录，无法自动取回。请保留原订单号并联系管理员核对，不要重复购买。',
      }
    case 'host_transfer_cooldown':
      return {
        ...base,
        message:
          '原机器刚刚解绑，这份额度还在转移冷却期内。请等待冷却结束后，再回来输入订单号取回。',
      }
    case 'crag_subscription_sync_pending':
    case 'gemini_subscription_sync_pending':
      return {
        ...base,
        message:
          '上一笔订阅变更还没有同步完。请先点击「继续同步」完成确认，再继续取回或兑换。',
      }
    case 'crag_subscription_busy':
    case 'gemini_subscription_busy':
      return {
        ...base,
        message:
          '另一项订阅操作正在进行中，请等待几秒后重新点击「取回到本机」。',
      }
    case 'crag_subscription_authority_unavailable':
    case 'gemini_subscription_authority_unavailable':
      return {
        ...base,
        message:
          '暂时连不上授权中心，还没有确认取回结果，你的订单和额度都没有丢。请稍等几秒再点「取回到本机」；如提示待同步，请先点「继续同步」。',
      }
    case 'crag_subscription_host_package_unready':
    case 'gemini_subscription_package_unready':
      return {
        ...base,
        message: `本机还没有安装可用的 ${productLabel}内核发行包。请先展开下方「高级」→「授权与内核文件」下载或修复内核包，完成后再回来取回。`,
      }
    case 'crag_subscription_host_package_changed':
      return {
        ...base,
        message:
          '未完成的兑换对应另一版 CRAG 发行包。请点击下方「使用当前发行包恢复原兑换」继续完成，不需要重新购买。',
      }
    case 'crag_subscription_origin_denied':
      return {
        ...base,
        message:
          '当前页面来源校验未通过，请求被拒绝。请刷新页面或检查反向代理 Host / Origin 配置后重试。',
      }
    case 'crag_subscription_storage_unavailable':
    case 'license_invalid':
    case 'license_unconfigured':
      return {
        ...base,
        message:
          '本机订阅数据目录不可读写或授权配置异常。请检查宿主机数据目录权限后，再回来点击「取回到本机」。',
      }
    case 'crag_subscription_host_identity_unavailable':
      return {
        ...base,
        message:
          '当前环境无法读取宿主机设备标识，请检查宿主机 machine-id 配置后重试。',
      }
    case 'crag_subscription_invalid_request':
    case 'invalid_request':
    case 'gemini_subscription_invalid_voucher':
      return {
        ...base,
        message:
          '输入格式不正确。请粘贴完整的付款订单号，或以 CRAGR1. / CGG1- 开头的兑换码后重试。',
      }
    case 'issuer_mismatch':
      return {
        ...base,
        message: `本机安装的 ${productLabel}发行包签发者与授权中心不一致。请展开下方「高级」→「授权与内核文件」更新匹配版本后重试。`,
      }
    case 'payload_key_unknown':
    case 'payload_key_conflict':
      return {
        ...base,
        message: `当前 ${productLabel}内核载荷版本与授权中心记录不匹配。请展开下方「高级」→「授权与内核文件」核对内核版本后重试。`,
      }
    case 'crag_subscription_recovery_unverified':
    case 'crag_subscription_invalid_redemption_receipt':
      return {
        ...base,
        message:
          '本机已有未核对的兑换记录，暂无法自动覆盖。请保留原订单号并展开下方「高级」→「授权与内核文件」查看状态，或联系管理员核对。',
      }
    default:
      return {
        ...base,
        message:
          '暂时未能确认取回结果，你的订单和额度都没有丢。请展开下方「高级」→「授权与内核文件」刷新本机订阅核对状态，再决定是否重试。',
      }
  }
}

export function describeClaimOrRedeemAuthForbidden(
  error: unknown,
  action: 'claim' | 'redeem',
  product: 'crag-v2' | 'craggemini' = 'crag-v2'
): string {
  const productLabel = product === 'craggemini' ? 'CRAG Gemini ' : ''
  const recovery = extractCredentialRecovery(error)
  const requestId = extractAuthorityRequestId(error)
  const reqSuffix = requestId ? `（请求 ID：${requestId}）` : ''
  const nextStep =
    action === 'claim'
      ? '请先前往高级工具中的「重建本机标识」生成新标识，完成后再回到「取回或恢复订阅」输入原订单号重试。'
      : '请先前往高级工具中的「重建本机标识」生成新标识，完成后再回到「取回或恢复订阅」重新提交原兑换码或原订单号。'
  if (recovery === 'host_id_collision') {
    return `授权服务拒绝了本机 ${productLabel}凭据：检测到本机设备标识与另一台主机冲突（常见于克隆镜像未重置 /etc/machine-id）。${nextStep}${reqSuffix}`
  }
  if (recovery === 'not_activated') {
    return `授权服务拒绝了本机 ${productLabel}凭据（本机尚无本地授权记录，常见于克隆镜像共用设备标识或重置数据目录后丢失原凭据）。${nextStep}${reqSuffix}`
  }
  return `授权服务拒绝了本机 ${productLabel}凭据。${nextStep}${reqSuffix}`
}

export type CragOrderActivationRecovery =
  'not_activated' | 'host_id_collision' | 'failed'

const cragOrderActivationAdminErrors: Record<string, string> = {
  host_subscription_inactive:
    '本机宿主订阅未生效或已到期，未能完成目标槽位绑定。请核对本机订阅状态后点「重试自动激活」；请保留 order_id 与 crag-shop-private/receipt.key，不要重复下单。',
  crag_subscription_target_changed:
    '目标槽位、所属用户或已安装的 CRAG 内核包与下单时不一致，自动激活已停止。恢复原目标槽位配置后可点「重试自动激活」，不要重复购买。',
  slot_limit_reached:
    '使用中的槽位已达到充值可用槽位，目标槽位暂未完成绑定。停止其他正在运行的 CRAG 槽或补充额度后，可点「重试自动激活」。',
  host_redeem_conflict:
    '原订单对应的兑换券已绑定其他宿主机，无法应用到本机。请保留 order_id、device_uuid 与 crag-shop-private/receipt.key 核对原订单，不要重复购买。',
  redeem_unavailable:
    '授权服务未接受原订单的兑换券。请保留 order_id 与 crag-shop-private/receipt.key 核对原订单，不要重复购买。',
  host_binding_conflict:
    '目标槽位的设备身份与原绑定记录不一致，自动绑定已停止。请核对目标槽位状态后重试，不要重复购买。',
  payload_key_unknown:
    '授权服务未登记目标槽位当前使用的 CRAG 内核载荷密钥。切换为兼容的受信发行包后可重试原订单，不要重复购买。',
  payload_key_conflict:
    '目标槽位或原兑换记录已绑定另一版 CRAG 内核包。请恢复原内核版本后点「重试自动激活」，不要重复购买。',
  issuer_mismatch:
    '本地 CRAG 发行包签发者与授权服务不一致。恢复匹配的受信发行包后可点「重试自动激活」，不要重复购买。',
  not_found:
    '授权服务未找到对应的宿主订阅或目标记录。请保留 order_id、device_uuid 与 crag-shop-private/receipt.key 核对本机订阅状态，不要重复购买。',
  request_conflict:
    '该订单号在授权服务的登记记录存在冲突，自动激活已停止。请保留 order_id 与 crag-shop-private/receipt.key 核对原订单，不要重复购买。',
  invalid_request:
    '授权服务拒绝了本次自动激活请求参数。确认控制面已升级后可点「重试自动激活」，不要重复购买。',
  shop_admin_required:
    '下单账号当前的管理员权限已变更，自动激活已暂停。恢复管理员权限后可重试原订单，不要重复购买。',
}

/**
 * 直充订单同步失败的说明。和指定槽的自动激活分开：直充订单由下单人自己就能
 * 重试，后台也会继续重试，所以不写「已停止」，也不要求联系管理员。
 */
export function describeCragCreditSyncFailure({
  errorCode,
  recovery,
}: {
  errorCode?: string
  recovery?: CragOrderActivationRecovery
}): string {
  const saved = '付款和订单都已保留，可以直接重试，不要重复购买。'
  const reason =
    errorCode === 'crag_subscription_authority_unavailable'
      ? '授权服务暂时没有回应，额度还没有同步到本机。'
      : errorCode === 'crag_subscription_sync_pending'
        ? '上一次订阅变更还没有同步完，额度还没有同步到本机。'
        : errorCode === 'auth_forbidden'
          ? (cragCredentialRecoveryFaults[recovery ?? 'failed'] ??
            cragSubscriptionErrors.auth_forbidden)
          : errorCode &&
              Object.prototype.hasOwnProperty.call(
                cragSubscriptionErrors,
                errorCode
              )
            ? cragSubscriptionErrors[errorCode]
            : '额度还没有同步到本机。'
  return `${reason}${saved}`
}

export function describeCragOrderActivationFailure({
  errorCode,
  recovery,
  isAdmin,
}: {
  errorCode?: string
  recovery?: CragOrderActivationRecovery
  isAdmin: boolean
}): string {
  if (!errorCode) {
    return isAdmin
      ? '自动激活已暂停。确认原目标可用后，可重试原订单；无需重新购买或兑换。'
      : '自动激活尚未完成，请联系管理员核查原订单；不要重复购买或另行兑换。'
  }
  if (errorCode === 'auth_forbidden') {
    if (!isAdmin) {
      return '授权服务拒绝了宿主机身份与凭据，自动激活已停止。请保留此订单号（order_id）并联系管理员，附上错误码与请求 ID 核对恢复；不要重复下单。'
    }
    if (recovery === 'host_id_collision') {
      return '授权服务拒绝了本机宿主凭据：检测到本机设备标识与另一台机器冲突（常见于克隆镜像未重置 /etc/machine-id）。请妥善保留此订单的 order_id、本机 device_uuid 与数据目录中的 crag-shop-private/receipt.key；不要重复下单，也不要盲目删除 crag-shop-private/receipt.key 或 credential。请附上 order_id、device_uuid 与请求 ID 联系支持核对恢复。'
    }
    if (recovery === 'not_activated') {
      return '授权服务拒绝了本机宿主身份与凭据（本机尚无已签名的宿主授权记录，可能因克隆镜像共用 /etc/machine-id 与其他机器冲突，或重建数据目录后丢失了原宿主凭据）。请妥善保留此订单的 order_id、本机 device_uuid 与数据目录中的 crag-shop-private/receipt.key；不要重复下单，也不要盲目删除 crag-shop-private/receipt.key 或 credential。若有本机原 credential 备份，恢复匹配的宿主凭据后可点「重试自动激活」；否则请附上 order_id、device_uuid 与请求 ID 联系支持核对恢复。'
    }
    return '授权服务拒绝了本机宿主凭据，且自动换回凭据未成功。请妥善保留此订单的 order_id、本机 device_uuid 与数据目录中的 crag-shop-private/receipt.key；不要重复下单，也不要盲目删除 crag-shop-private/receipt.key 或 credential。恢复匹配的宿主凭据后可点「重试自动激活」，或附上 order_id、device_uuid 与请求 ID 联系支持处理。'
  }
  if (!isAdmin) {
    return '自动激活遇到故障已停止，请保留此订单号并联系管理员附上错误码核查原订单；不要重复购买或另行兑换。'
  }
  if (
    Object.prototype.hasOwnProperty.call(
      cragOrderActivationAdminErrors,
      errorCode
    )
  ) {
    return cragOrderActivationAdminErrors[errorCode]
  }
  const known = Object.prototype.hasOwnProperty.call(
    cragSubscriptionErrors,
    errorCode
  )
    ? cragSubscriptionErrors[errorCode]
    : undefined
  return known
    ? `${known} 请保留原订单（order_id 与 crag-shop-private/receipt.key），核对后可点「重试自动激活」，不要重复购买。`
    : '自动激活未完成并已暂停。请保留原订单（order_id 与 crag-shop-private/receipt.key），确认目标与本机订阅正常后可点「重试自动激活」，不要重复购买。'
}
