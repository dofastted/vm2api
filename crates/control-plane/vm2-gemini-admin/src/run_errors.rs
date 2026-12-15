//! `RUN_ERRORS` of src/lib/gemini/routes.mjs:193-283 (code -> panel status, panel message),
//! generated from the Node source; `tests/golden_views.rs` checks it against the recorder output.

pub const RUN_ERRORS: &[(&str, u16, &str)] = &[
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
];
