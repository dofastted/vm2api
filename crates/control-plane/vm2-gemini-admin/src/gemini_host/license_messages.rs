//! `GEMINI_LICENSE_MESSAGES` of `src/lib/gemini/subscription.mjs` (generated from the golden;
//! `tests/golden_direct.rs` checks it).

pub const LICENSE_MESSAGES: &[(&str, &str)] = &[
    (
        "license_required",
        "当前 Gemini OAuth 环境尚未绑定 CRAGGemini 订阅席位，请先绑定席位或激活许可。",
    ),
    (
        "license_expired",
        "CRAGGemini 宿主机订阅或实例许可已过期，请续费或重新激活。",
    ),
    (
        "license_not_yet_valid",
        "CRAGGemini 许可尚未生效，请检查系统 UTC 时间。",
    ),
    ("license_invalid", "CRAGGemini 订阅许可或签名载荷无效。"),
    (
        "license_binding_mismatch",
        "CRAGGemini 许可与当前环境、设备或宿主机订阅名单不匹配。",
    ),
    (
        "license_payload_key_mismatch",
        "CRAGGemini 席位许可与当前已安装加密载荷密钥不匹配，请重新绑定席位以换签。",
    ),
    (
        "license_unconfigured",
        "CRAGGemini 尚未配置加密载荷或订阅信任根。",
    ),
    (
        "license_format_superseded",
        "当前 CRAGGemini 许可格式已过期，请重新绑定席位以换签新版许可。",
    ),
    (
        "gemini_subscription_sync_pending",
        "CRAGGemini 宿主订阅正在同步上次变更，请稍候自动恢复或点击「继续同步订阅」。",
    ),
    (
        "gemini_subscription_oauth_only",
        "纯 API Key 模式不运行 CRAGGemini，无需绑定 CRAG 订阅席位。",
    ),
    (
        "gemini_subscription_not_active",
        "请先为宿主机兑换 CRAGGemini 订阅凭证。",
    ),
    (
        "gemini_subscription_reclaim_unsupported",
        "当前宿主机订阅版本不支持 CRAGH2 席位回收，请先升级订阅格式。",
    ),
    (
        "gemini_subscription_authority_unavailable",
        "无法连接 CRAGGemini 授权中心，请稍后重试。",
    ),
    (
        "gemini_subscription_invalid_entitlement",
        "CRAGGemini 授权中心返回的宿主权益签名无效。",
    ),
    (
        "gemini_subscription_invalid_voucher",
        "请输入有效的 CRAGR1 兑换码。",
    ),
    (
        "gemini_subscription_package_unready",
        "宿主机尚未安装可信的 CRAGGemini 加密载荷，请前往「设置 → Gemini 维护」安装或修复后再试。",
    ),
    (
        "gemini_subscription_busy",
        "CRAGGemini 订阅操作正在进行中，请稍后重试。",
    ),
    (
        "gemini_subscription_invalid_reclaim",
        "CRAGGemini 待回收席位队列损坏或宿主机标识不匹配，已中止删除以防席位泄露。",
    ),
    (
        "gemini_subscription_reclaim_limit",
        "CRAGGemini 待回收席位队列已达上限，请先同步订阅清理后再删除。",
    ),
    (
        "gemini_subscription_invalid_code",
        "请输入有效的 CRAGS1 / CRAGL1 / CRAGK1 许可码。",
    ),
    (
        "slot_limit_reached",
        "CRAGGemini 宿主机订阅席位已满，请先删除/释放旧环境或扩容订阅。",
    ),
    (
        "host_subscription_inactive",
        "CRAGGemini 宿主机订阅未激活或已过期。",
    ),
    (
        "host_binding_conflict",
        "该 Gemini 环境已绑定到其他设备密钥，无法覆盖。",
    ),
    ("redeem_unavailable", "该 CRAGR1 兑换码不可用或已被兑换。"),
    (
        "host_redeem_conflict",
        "该 CRAGR1 兑换码已绑定到其他宿主机。",
    ),
    (
        "issuer_mismatch",
        "CRAGGemini 授权中心不认可当前宿主载荷的签发公钥，请核对授权地址与 CRAGGemini 载荷版本。",
    ),
    (
        "payload_key_unknown",
        "CRAGGemini 授权中心未登记当前宿主载荷密钥，请更新 CRAGGemini 载荷后重试。",
    ),
    (
        "payload_key_conflict",
        "CRAGGemini 载荷密钥与当前订阅状态冲突，请检查载荷版本后重试。",
    ),
    ("renewal_unavailable", "当前 CRAGGemini 订阅暂不可续期。"),
    (
        "host_transfer_cooldown",
        "宿主机迁移尚在冷却期内，请稍后重试。",
    ),
    (
        "request_conflict",
        "CRAGGemini 授权请求存在冲突，请稍后重试。",
    ),
    (
        "invalid_request",
        "CRAGGemini 授权请求参数无效，请核对版本后重试。",
    ),
    ("auth_forbidden", "CRAGGemini 授权中心拒绝了宿主机凭据。"),
    ("not_found", "授权中心未找到对应的宿主机订阅或载荷密钥。"),
];

pub fn license_message(code: &str) -> Option<&'static str> {
    LICENSE_MESSAGES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, m)| *m)
}
