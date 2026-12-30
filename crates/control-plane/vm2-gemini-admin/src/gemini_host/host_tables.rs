//! Host error / stage tables of `src/lib/gemini/routes.mjs` (RUN_ERRORS + HOST_ERRORS,
//! AUTH_STAGE_MESSAGES, AUTH_STAGE_CODES), generated from tests/golden/host_tables.json which
//! the recorder evaluates out of the Node source. `tests/golden_host.rs` checks they still match.
//! The Chinese messages are what the panel shows (G4); the host client only needs the codes.

/// `HOST_ERRORS`: code -> (panel status, panel message).
pub const HOST_ERRORS: &[(&str, u16, &str)] = &[
    (
        "gemini_oauth_required",
        409,
        "Google OAuth 凭据已失效或被吊销（401 / invalid_grant），请在「账号」页重新完成官方 Google 授权，并确保授权浏览器与绑定代理出口地区一致",
    ),
    (
        "gemini_location_unsupported",
        403,
        "Google 返回 403 拒绝当前 Antigravity 请求：可能因代理出口地区不受支持（UNSUPPORTED_REGION），也可能因账号已停用；资格查询或模型列表有时仍显示正常，请以实际对话测试为准。若为地区限制，请在「代理」页更换支持地区（如美国住宅）的代理后刷新或重测；若账号已停用，请提交申诉或更换账号",
    ),
    (
        "gemini_account_verification_required",
        403,
        "Google 要求先完成账号身份验证（403 VALIDATION_REQUIRED）；能拉取模型不代表可直接对话，请在对应 Google 账号已登录的浏览器中打开「账号」页的验证链接完成核验，随后刷新账号并重新测试",
    ),
    (
        "gemini_client_unsupported",
        403,
        "Google 拒绝当前 Antigravity 客户端版本或指纹标识（403 UNSUPPORTED_CLIENT），并非账号订阅失效；请前往「设置 → Gemini 维护」更新 CRAGGemini 与官方 CLI 基准，再刷新账号或重新测试",
    ),
    (
        "gemini_account_ineligible",
        403,
        "Google 判定该账号不符合 Antigravity 资格或可能已被停用（403）；资格查询不一定及时反映停用状态，请以实际对话测试为准。若上游提示 TOS_VIOLATION，请在 Google 侧提交申诉或更换账号",
    ),
    (
        "gemini_account_suspended",
        403,
        "Google 已停用或封禁该账号的 Antigravity 服务（403），请在 Google 侧提交申诉或更换其他健康账号",
    ),
    (
        "gemini_auth_failed",
        403,
        "Google 拒绝了该账号的认证凭据（403），请在「账号」页重新授权或更换账号",
    ),
    (
        "gemini_proxy_error",
        502,
        "无法通过绑定代理连接 Google 上游，请在「代理」页测通检查 SOCKS5 / HTTP 节点连通性与出口稳定性，或更换代理后重试",
    ),
    (
        "gemini_model_unavailable",
        409,
        "上游暂不支持或未对该账号开放所选模型（404），请先点击「拉取模型」刷新可用目录后再选",
    ),
    (
        "gemini_models_empty",
        502,
        "上游未返回可调用模型，请检查代理连通性、账号资格或重新授权后再拉取模型",
    ),
    (
        "gemini_api_key_invalid",
        400,
        "Google 未接受当前 Gemini API Key（400/401/403），请在 Google AI Studio 核对密钥有效性、计费状态与项目权限后重新填写",
    ),
    (
        "gemini_quota_exhausted",
        429,
        "上游模型配额已耗尽（429 RESOURCE_EXHAUSTED），请等待配额窗口重置、切换其他模型，或交由调度器自动切换可用账号",
    ),
    (
        "gemini_pool_overloaded",
        429,
        "当前没有可调度的健康 Gemini 账号（可能全部处于冷却、限流或未就绪状态），请检查账号状态与额度或稍后重试",
    ),
    (
        "gemini_upstream_unavailable",
        503,
        "Google 上游返回 503 临时不可用，调度器已自动热切至其他候选账号重试，无需手动重启",
    ),
    (
        "gemini_content_rejected",
        429,
        "请求内容触发 Google 上游安全过滤（429），账号配额与健康度未受影响，请精简或调整提示词后重试",
    ),
    (
        "gemini_inference_timeout",
        503,
        "Google 上游响应超时（504），可能是代理延迟过高或模型负载波动，请检查代理节点延迟后重试",
    ),
    (
        "gemini_inference_invalid_output",
        502,
        "上游返回空回复或流式传输中途中断，请稍后重试或切换其他模型确认",
    ),
    (
        "gemini_inference_start_failed",
        503,
        "无法启动本地 Gemini 运行进程，请前往「设置 → Gemini 维护」检查宿主服务与载荷状态",
    ),
    (
        "gemini_inference_cancelled",
        409,
        "Gemini 连通性测试已手动取消",
    ),
    (
        "gemini_session_conflict",
        409,
        "当前出站会话发生冲突：工具调用仍在挂起等待结果，而请求又追加了新的用户输入。网关已清除该会话与工具续接绑定；请重新发起请求。在部分路由下可能在首字节输出前、同一账号内自动换会话重试一次；若仍失败，请使用新的 X-Session-Id，或先仅回传工具结果再发送后续文本。",
    ),
    (
        "gemini_inference_output_limit",
        502,
        "模型回复超出本次测试输出长度上限，请精简提示词或要求简短回答后重试",
    ),
    (
        "gemini_inference_tool_blocked",
        502,
        "连通性测试通道仅支持文本对话验证，请改用纯文本提示词重试",
    ),
    (
        "gemini_inference_failed",
        502,
        "上游返回瞬态错误，调度器会自动热切号重试；若持续失败请检查绑定代理连通性与宿主日志",
    ),
    (
        "gemini_native_tty_unavailable",
        503,
        "宿主机可用虚拟终端资源耗尽，请检查宿主机状态并重启 vm2api-gemini 服务",
    ),
    (
        "gemini_native_worker_unavailable",
        503,
        "CRAGGemini 常驻内核正在预热或异常退出，请稍候重试，或前往「设置 → Gemini 维护」检查载荷与宿主服务",
    ),
    (
        "gemini_native_config_invalid",
        503,
        "CRAGGemini 拒绝了当前运行配置（版本或字段不兼容），请前往「设置 → Gemini 维护」对齐宿主脚本与签名载荷版本后重试",
    ),
    (
        "license_required",
        403,
        "当前 Gemini OAuth 环境尚未绑定 CRAGGemini 订阅席位，请先绑定席位或激活许可。",
    ),
    (
        "license_expired",
        403,
        "CRAGGemini 宿主机订阅或实例许可已过期，请续费或重新激活。",
    ),
    (
        "license_not_yet_valid",
        403,
        "CRAGGemini 许可尚未生效，请检查系统 UTC 时间。",
    ),
    (
        "license_invalid",
        403,
        "CRAGGemini 订阅许可或签名载荷无效。",
    ),
    (
        "license_binding_mismatch",
        403,
        "CRAGGemini 许可与当前环境、设备或宿主机订阅名单不匹配。",
    ),
    (
        "license_payload_key_mismatch",
        403,
        "CRAGGemini 席位许可与当前已安装加密载荷密钥不匹配，请重新绑定席位以换签。",
    ),
    (
        "license_unconfigured",
        403,
        "CRAGGemini 尚未配置加密载荷或订阅信任根。",
    ),
    (
        "license_format_superseded",
        403,
        "当前 CRAGGemini 许可格式已过期，请重新绑定席位以换签新版许可。",
    ),
    (
        "gemini_subscription_sync_pending",
        503,
        "CRAGGemini 宿主订阅正在同步上次变更，请稍候自动恢复或点击「继续同步订阅」。",
    ),
    (
        "gemini_operation_busy",
        409,
        "此 Gemini 环境正在执行其他操作，请稍后重试",
    ),
    (
        "gemini_computer_unavailable",
        503,
        "原生电脑指纹服务不可用（缺少 bin/kin-computer）",
    ),
    (
        "gemini_computer_create_failed",
        503,
        "原生电脑指纹创建失败，请检查 kin-computer 依赖与目录权限",
    ),
    (
        "gemini_invalid_concurrency",
        400,
        "并发数必须为 1 到 64 的整数",
    ),
    (
        "gemini_proxy_calibration_mismatch",
        409,
        "绑定代理校验摘要不匹配，请重新校准代理",
    ),
    (
        "gemini_proxy_seat_taken",
        409,
        "这条代理的 Gemini 席位已满，请换一条有空位的代理",
    ),
    (
        "gemini_proxy_slash24_conflict",
        409,
        "该代理所在的 /24 网段已被其他活跃 Gemini 账号占用，请更换不同网段的代理",
    ),
    ("gemini_run_not_found", 404, "测试会话不存在或已过期"),
    (
        "gemini_loopback_unavailable",
        503,
        "网关回环测试通道未就绪，禁止绕过系统直连宿主测试",
    ),
    (
        "gemini_proxy_probe_failed",
        502,
        "无法通过绑定代理连接 Gemini",
    ),
    (
        "gemini_usage_probe_timeout",
        504,
        "Gemini 额度探测超时，请检查代理或稍后重试",
    ),
    ("gemini_usage_probe_failed", 502, "Gemini 额度探测失败"),
    (
        "gemini_host_socket_missing",
        503,
        "找不到 Gemini 控制 socket，请检查宿主服务和容器挂载",
    ),
    (
        "gemini_host_socket_refused",
        503,
        "Gemini 控制 socket 拒绝连接，请检查宿主服务状态",
    ),
    (
        "gemini_host_socket_denied",
        503,
        "控制面无权访问 Gemini 控制 socket，请检查 vm2api 组和目录权限",
    ),
    (
        "gemini_host_timeout",
        503,
        "Gemini 宿主服务响应超时，请检查宿主服务日志",
    ),
    (
        "gemini_host_unsupported_platform",
        503,
        "Gemini 宿主服务只支持 Linux amd64",
    ),
    (
        "gemini_host_invalid_socket",
        503,
        "Gemini 控制 socket 必须使用绝对路径",
    ),
    (
        "gemini_host_protocol_error",
        503,
        "Gemini 宿主服务响应格式不兼容，请对齐控制面和宿主服务版本",
    ),
    (
        "gemini_payload_not_configured",
        503,
        "未找到 Gemini 签名载荷或发行公钥，请先配置宿主安装源",
    ),
    (
        "gemini_public_key_missing",
        503,
        "缺少 Gemini 发行公钥，请从可信渠道安装",
    ),
    (
        "gemini_payload_source_missing",
        503,
        "尚未安装 CRAGGemini 内核，订阅后请前往「设置 → Gemini 维护」下载安装",
    ),
    (
        "gemini_payload_incomplete",
        503,
        "Gemini 签名载荷不完整，请检查 agy、CRAGGemini 和清单文件",
    ),
    (
        "gemini_payload_invalid",
        503,
        "Gemini 载荷安装或校验失败，请检查宿主服务日志",
    ),
    (
        "gemini_payload_not_installed",
        503,
        "请先在宿主机安装 Gemini 签名载荷，再兑换内核",
    ),
    (
        "gemini_release_not_configured",
        503,
        "此宿主机尚未配置当前版本的 CRAGGemini 授权",
    ),
    (
        "gemini_release_invalid",
        503,
        "宿主机的 CRAGGemini 授权配置无效，请联系部署管理员",
    ),
    (
        "gemini_release_code_invalid",
        400,
        "兑换码无效，或不适用于当前版本",
    ),
    (
        "gemini_release_payload_mismatch",
        409,
        "宿主机的 CRAGGemini 授权配置与签名载荷不匹配",
    ),
    (
        "gemini_release_redemption_required",
        403,
        "请先兑换 CRAGGemini 内核",
    ),
    (
        "gemini_egress_unavailable",
        503,
        "缺少可用的 Gemini 出口组件，请检查宿主 kin-egress 安装",
    ),
    (
        "gemini_oauth_tools_missing",
        503,
        "缺少 Gemini OAuth/TUI 所需工具，请检查宿主 ip、nft、setpriv、bwrap、openvt 和 curl",
    ),
    (
        "gemini_ipv4_forwarding_unavailable",
        503,
        "宿主 IPv4 转发未就绪，无法经绑定代理启动 Google 授权",
    ),
    (
        "gemini_sandbox_apparmor_restricted",
        503,
        "宿主机 AppArmor 限制了非特权 user namespace，导致 Gemini 沙箱无法启动；请在宿主机执行 prepare-gemini 或前往「设置 → Gemini 维护」执行修复安装",
    ),
    (
        "gemini_sandbox_unavailable",
        503,
        "宿主机非特权沙箱（bwrap）不可用，无法启动 Gemini 隔离进程；请前往「设置 → Gemini 维护」诊断宿主并检查宿主服务日志",
    ),
    (
        "gemini_crag_host_dir_permission_denied",
        503,
        "宿主机 Gemini 沙箱无法访问 CRAGGemini 公共授权目录（权限不足或上级目录不可遍历）；请保持 data 与 private 目录私有权限，同步新版 Gemini 宿主脚本或前往「设置 → Gemini 维护」诊断修复",
    ),
    (
        "gemini_crag_host_dir_missing",
        503,
        "宿主机 CRAGGemini 公共授权目录缺失或路径无效；请检查 Gemini 宿主配置与订阅存储目录，或前往「设置 → Gemini 维护」诊断修复",
    ),
    (
        "gemini_host_resource_exhausted",
        503,
        "宿主机文件描述符耗尽（EMFILE/ENFILE），Gemini 许可进程无法启动；请重启 vm2api-gemini 服务并检查 Unix 控制连接池是否泄漏。",
    ),
    (
        "gemini_authorization_unavailable",
        503,
        "Gemini 宿主服务在线，但 Google 授权流程未能启动，请检查宿主服务日志与绑定代理的出口连通性",
    ),
    (
        "gemini_egress_setup_failed",
        503,
        "Gemini 宿主服务在线，但隔离网络或绑定代理出口初始化失败，请检查绑定代理可用性与宿主服务日志",
    ),
    (
        "gemini_native_bridge_timeout",
        503,
        "CRAGGemini 本地通信通道握手超时，请稍候重试或检查宿主机 vm2api-gemini 服务日志",
    ),
    (
        "gemini_account_read_failed",
        502,
        "无法通过绑定代理读取 Google 账号信息，请检查代理连通性",
    ),
    (
        "gemini_api_key_retired",
        400,
        "Gemini API Key 环境已下线，请改用 API 渠道（协议选 Gemini）",
    ),
    (
        "gemini_api_key_rejected",
        400,
        "Google 未接受当前 Gemini API Key，请在 Google AI Studio 核对密钥有效性、计费状态与项目权限后重新填写",
    ),
    (
        "gemini_terminal_unavailable",
        503,
        "无法启动 Gemini 终端，请检查宿主服务、Antigravity 安装和绑定代理",
    ),
    (
        "gemini_terminal_conflict",
        409,
        "此 Gemini 环境已有终端会话或正在执行其他操作，请稍后重试",
    ),
    (
        "gemini_terminal_requires_oauth",
        409,
        "Antigravity CLI 需要有效的 Google OAuth 凭据，请重新授权后再启动",
    ),
    (
        "gemini_terminal_limit",
        429,
        "终端会话或连接票据已达上限，请关闭现有终端或稍后重试",
    ),
    (
        "gemini_oauth_import_invalid",
        400,
        "Google 账号文件中的凭据格式无效",
    ),
    (
        "gemini_oauth_import_rejected",
        400,
        "Google 凭据已过期或未获授权，请导出新文件或进行 Google 授权",
    ),
    (
        "gemini_credential_json_oauth_only",
        409,
        "仅 OAuth 类型的 Gemini 环境支持下载原始凭据 JSON",
    ),
    (
        "gemini_credential_not_found",
        404,
        "未找到该 Gemini 环境的本地原始凭据文件",
    ),
    (
        "gemini_oauth_client_not_configured",
        503,
        "宿主机未配置可用的 Google OAuth 客户端凭据，请检查 /etc/vm2api/gemini-oauth.env 或重新安装 Gemini 签名载荷",
    ),
    (
        "gemini_test_oauth_unsupported",
        503,
        "当前签名载荷不支持 Google OAuth 推理测试",
    ),
    (
        "gemini_test_auth_required",
        409,
        "请先为 Gemini 环境完成授权",
    ),
    (
        "gemini_test_invalid_input",
        400,
        "请选择此环境的 Gemini 模型并输入有效的测试内容",
    ),
    (
        "gemini_maintenance_lock_invalid",
        503,
        "Gemini 维护锁不受信，请联系宿主管理员修复属主和权限",
    ),
    (
        "gemini_subscription_oauth_only",
        409,
        "纯 API Key 模式不运行 CRAGGemini，无需绑定 CRAG 订阅席位。",
    ),
    (
        "gemini_subscription_not_active",
        409,
        "请先为宿主机兑换 CRAGGemini 订阅凭证。",
    ),
    (
        "gemini_subscription_reclaim_unsupported",
        409,
        "当前宿主机订阅版本不支持 CRAGH2 席位回收，请先升级订阅格式。",
    ),
    (
        "gemini_subscription_authority_unavailable",
        502,
        "无法连接 CRAGGemini 授权中心，请稍后重试。",
    ),
    (
        "gemini_subscription_invalid_entitlement",
        502,
        "CRAGGemini 授权中心返回的宿主权益签名无效。",
    ),
    (
        "gemini_subscription_invalid_voucher",
        400,
        "请输入有效的 CRAGR1 兑换码。",
    ),
    (
        "gemini_subscription_package_unready",
        409,
        "CRAGGemini 加密载荷或发行公钥未通过校验，请前往「设置 → Gemini 维护」修复后再试。",
    ),
    (
        "gemini_subscription_busy",
        409,
        "CRAGGemini 订阅操作正在进行中，请稍后重试。",
    ),
    (
        "gemini_subscription_invalid_reclaim",
        409,
        "CRAGGemini 待回收席位队列损坏或宿主机标识不匹配，已中止删除以防席位泄露。",
    ),
    (
        "gemini_subscription_reclaim_limit",
        409,
        "CRAGGemini 待回收席位队列已达上限，请先同步订阅清理后再删除。",
    ),
    (
        "gemini_subscription_invalid_code",
        400,
        "请输入有效的 CRAGS1 / CRAGL1 / CRAGK1 许可码。",
    ),
    (
        "slot_limit_reached",
        409,
        "CRAGGemini 宿主机订阅席位已满，请先删除/释放旧环境或扩容订阅。",
    ),
    (
        "host_subscription_inactive",
        403,
        "CRAGGemini 宿主机订阅未激活或已过期。",
    ),
    (
        "host_binding_conflict",
        409,
        "该 Gemini 环境已绑定到其他设备密钥，无法覆盖。",
    ),
    (
        "redeem_unavailable",
        404,
        "该 CRAGR1 兑换码不可用或已被兑换。",
    ),
    (
        "host_redeem_conflict",
        409,
        "该 CRAGR1 兑换码已绑定到其他宿主机。",
    ),
    (
        "issuer_mismatch",
        409,
        "CRAGGemini 授权中心不认可当前宿主载荷的签发公钥，请核对授权地址与 CRAGGemini 载荷版本。",
    ),
    (
        "payload_key_unknown",
        400,
        "CRAGGemini 授权中心未登记当前宿主载荷密钥，请更新 CRAGGemini 载荷后重试。",
    ),
    (
        "payload_key_conflict",
        409,
        "CRAGGemini 载荷密钥与当前订阅状态冲突，请检查载荷版本后重试。",
    ),
    (
        "renewal_unavailable",
        409,
        "当前 CRAGGemini 订阅暂不可续期。",
    ),
    (
        "host_transfer_cooldown",
        409,
        "宿主机迁移尚在冷却期内，请稍后重试。",
    ),
    (
        "request_conflict",
        409,
        "CRAGGemini 授权请求存在冲突，请稍后重试。",
    ),
    (
        "invalid_request",
        400,
        "CRAGGemini 授权请求参数无效，请核对版本后重试。",
    ),
    (
        "not_found",
        404,
        "授权中心未找到对应的宿主机订阅或载荷密钥。",
    ),
    (
        "auth_forbidden",
        403,
        "CRAGGemini 授权中心拒绝了宿主机凭据。",
    ),
];

/// `AUTH_STAGE_MESSAGES`: authorization/egress stage -> panel message.
pub const AUTH_STAGE_MESSAGES: &[(&str, &str)] = &[
    (
        "network_prepare",
        "Gemini 宿主服务在线，但隔离网络初始化失败，请检查宿主服务日志与 ip/nft/iptables 环境",
    ),
    (
        "relay_start",
        "Gemini 宿主服务在线，但宿主侧代理中继未能启动，请检查宿主服务日志",
    ),
    (
        "proxy_probe",
        "Gemini 宿主服务在线，但隔离出口无法连通绑定代理，请检查绑定代理可用性、宿主前置代理路径，或确认宿主机防火墙放行 vm2agy* 隔离网卡访问宿主中继端口",
    ),
    (
        "egress_start",
        "Gemini 宿主服务在线，但隔离出口转发组件（kin-egress）未能就绪，请检查宿主服务日志",
    ),
    (
        "sandbox_denied",
        "Gemini 宿主服务在线，但宿主机沙箱策略（AppArmor / bwrap）拒绝启动隔离进程，请前往「设置 → Gemini 维护」诊断并修复宿主",
    ),
    (
        "cli_launch",
        "Gemini 宿主服务在线，但 Antigravity CLI 授权进程未能拉起，请检查宿主服务日志与签名载荷",
    ),
    (
        "cli_early_exit",
        "Gemini 宿主服务在线，但 Antigravity CLI 授权进程在输出授权链接前异常退出，请检查宿主服务日志、签名载荷与沙箱状态",
    ),
    (
        "challenge_wait",
        "Gemini 宿主服务在线，但未能在时限内获取 Google 授权链接，请检查绑定代理连通性与宿主服务日志",
    ),
];

/// `AUTH_STAGE_CODES`: host codes whose `stage` the panel client keeps.
pub const AUTH_STAGE_CODES: &[&str] = &[
    "gemini_authorization_unavailable",
    "gemini_egress_setup_failed",
    "gemini_sandbox_apparmor_restricted",
    "gemini_sandbox_unavailable",
    "gemini_crag_host_dir_permission_denied",
    "gemini_crag_host_dir_missing",
];

pub fn host_error(code: &str) -> Option<(u16, &'static str)> {
    HOST_ERRORS
        .iter()
        .find(|(c, _, _)| *c == code)
        .map(|(_, s, m)| (*s, *m))
}

pub fn is_host_error(code: &str) -> bool {
    host_error(code).is_some()
}

pub fn is_auth_stage(stage: &str) -> bool {
    AUTH_STAGE_MESSAGES.iter().any(|(s, _)| *s == stage)
}

pub fn is_auth_stage_code(code: &str) -> bool {
    AUTH_STAGE_CODES.contains(&code)
}
