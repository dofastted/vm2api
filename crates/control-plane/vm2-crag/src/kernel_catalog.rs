//! Kernel package catalogue (P8): `describeKernelCatalog` (admin/kernel-catalog.mjs:661-739) with
//! `publicProduct` (:613), `selectedReleaseInfo` (:645), `releaseInfo` (:606), `elfFile` (:595),
//! `verifiedPackage` (:571), `releasePayload` (:1208), `cragReleasePin` (:1220), `geminiReleasePin`
//! (:1234), and the wrap-cli payload locations it reads (`wrapCliTemplateDir` :1732,
//! `describeKernelPayload` :1816, `configuredKernelPath` :1783, `hasCustomKernelOverride` :1776).
//! The table of pinned CRAG releases (`CRAG_PINNED_RELEASES`) is generated from the Node array.
//!
//! Read-only: this module never writes the cache (pull / select / install stay with the installer).

use crate::package::{DigestCache, PackageEnv, VerifyOpts, verify_crag_v2_tree};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// One entry of `CRAG_PINNED_RELEASES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedRelease {
    pub tag: &'static str,
    pub label: Option<&'static str>,
    pub size: u64,
    pub manifest_sha256: &'static str,
    pub sha256: &'static str,
}

/// `CRAG_PINNED_RELEASES` (admin/kernel-catalog.mjs:72-446), generated from the Node array.
pub const CRAG_PINNED_RELEASES: &[PinnedRelease] = &[
    PinnedRelease {
        tag: "payload-2026.12.28-crag-6.0.48",
        label: Some(
            "6.0.48（推荐）对齐交互式 1P 遥测与一方副端点放行、修复 tools/sandy-plover 与统一 OAuth 传输栈（需配套升级网关，绑定 CC 2.1.354）",
        ),
        size: 174679119,
        manifest_sha256: "8301f456db98b67f46be9723ff1ab9cc870c8396a5a62d7c029f34e33d14308e",
        sha256: "915d43679d57c3acb662797bbf3b5e736d8d3a715cafa2896c12c8b2e6a92404",
    },
    PinnedRelease {
        tag: "payload-2026.12.26-crag-6.0.47",
        label: Some(
            "6.0.47 全内存零 PTY 单进程 SHM 遥测与多租户隔离加固（需配套升级网关，绑定 CC 2.1.354）",
        ),
        size: 174600383,
        manifest_sha256: "6c3da1620b83fb3c297a3ac9b2909d288baa5adf7ee6c2fd91c9ce5e50214a2c",
        sha256: "a1826b0d129b8065871867077fc3a30301dad05305baf25f989ad46637f243c5",
    },
    PinnedRelease {
        tag: "payload-2026.12.25-crag-6.0.46",
        label: Some(
            "6.0.46 续接对话少写盘，损坏的续接记录自动隔离（需网关 v2.0.243 或更高，绑定 CC 2.1.354）",
        ),
        size: 175210283,
        manifest_sha256: "7df2f8514fe2d001ad6fd2c571c98bd2251513392bc16ae32738638d44c96cad",
        sha256: "7134fdc625ed5c05f9c5d7b013b0015c603ebe27825db32e901fec97a67a1de4",
    },
    PinnedRelease {
        tag: "payload-2026.12.24-crag-6.0.45",
        label: Some("6.0.45 请求体上限跟随网页设置，最高 128M（需配套升级网关，绑定 CC 2.1.354）"),
        size: 175210361,
        manifest_sha256: "49a34263b3169a135dedd9e4a36286575b702d48c680c7559a37238712873719",
        sha256: "7cfff92b8ba30c40774d8b34c38da5d7f42afbd85d3e0f0d43ef1f5fe7b75a1c",
    },
    PinnedRelease {
        tag: "payload-2026.12.24-crag-6.0.44",
        label: Some(
            "6.0.44 修复 Opus 5.6 和 Sonnet 5.6 的系统提示与工具定义（需网关 v2.0.243 或更高，绑定 CC 2.1.354）",
        ),
        size: 175210140,
        manifest_sha256: "7fa1d3d209255f4d694fe9a4aa0c2d61530fdf63c0e5f8436765c2ac21c6cc2c",
        sha256: "b24216d137814bb763aa7cdd7d5cfd5bcd405198ee37b131464883f8328be3be",
    },
    PinnedRelease {
        tag: "payload-2026.12.22-crag-6.0.43",
        label: Some(
            "6.0.43 模拟 macOS 时保留客户端工作目录和 memory 目录（需网关 v2.0.243 或更高，绑定 CC 2.1.354）",
        ),
        size: 174866490,
        manifest_sha256: "c4f58f7d31d3a4b41675022f402e8faea1b2dbe240176502cc7817b5a2fd3a0d",
        sha256: "f661834307f91a7548ee21fbcbcd5ecd369790c9e4b4aa06aacdf473774ee92a",
    },
    PinnedRelease {
        tag: "payload-2026.12.22-crag-6.0.42",
        label: Some(
            "6.0.42 对齐官方 Claude Code 2.1.354 线协议并新增 Opus 5.6 / Sonnet 5.6 模型支持（密钥零轮换）",
        ),
        size: 174818367,
        manifest_sha256: "84235e4314f0ff6b852a5c2208c0cd2fd06f4538d3b6a66866fdfbe24de2b78f",
        sha256: "739531228cad5979baf1eef464530c102a79aebb7f234febff0ae21f98422323",
    },
    PinnedRelease {
        tag: "payload-2026.12.21-crag-6.0.41",
        label: Some(
            "6.0.41 压缩分叉沿用父会话系统提示词和 1 小时缓存时长（绑定 CC 2.1.348，密钥零轮换）",
        ),
        size: 169108223,
        manifest_sha256: "fb4c0da4ae23d5d41140a7e389b3a8b25a2236bf540802736f16345ac08dd0ef",
        sha256: "e800c2cf29e0be0913382daa8a5a4de818f721dd48c94f1df700b05ce39d8e98",
    },
    PinnedRelease {
        tag: "payload-2026.12.20-crag-6.0.40",
        label: Some(
            "6.0.40 修复 SHM 零注入完整剥离原生 CC 提示词/环境并原样透传入站 system，恢复最简 official 与完整 official_full 三档兼容（绑定 CC 2.1.348，密钥零轮换）",
        ),
        size: 169132150,
        manifest_sha256: "e25f91c1e9780b2a7fe9891798bcd5bf53eb9f15e47fe447fc54b675db3e19a3",
        sha256: "0d1713690fd23a4e9fd023ceac97f8e2357f1537852f752c399319b79df1a38e",
    },
    PinnedRelease {
        tag: "payload-2026.12.19-crag-6.0.39",
        label: Some(
            "6.0.39 绑定 CC 2.1.348、内置版本锚定 Repair-First 门禁与 vm2api 协议全对齐（crag#131），密钥零轮换",
        ),
        size: 169089093,
        manifest_sha256: "85368a96ec373584706f92dd898e0ac6cd25592d74843a84f13f7448c5315197",
        sha256: "b4f9573ce558b351375fcfe58f0d0af30f73b41c3a43f9625c9a4d318cfbb689",
    },
    PinnedRelease {
        tag: "payload-2026.12.19-crag-6.0.36",
        label: Some(
            "6.0.36 自举 AOT SHM 内存全接管、16MiB Bulk Arena 与 SHM count_tokens 辅助契约对齐（crag#127），密钥零轮换",
        ),
        size: 205151325,
        manifest_sha256: "dbc935bc5860751c27f61535d26fca72ce9fd3ca1461bb3f6574787676b21931",
        sha256: "39f81745affccadd68d681e3cd04e2fbc5ba565a318b0f00805b9aa3849eaa7e",
    },
    PinnedRelease {
        tag: "payload-2026.12.19-crag-6.0.35",
        label: Some("6.0.35 同步 manifest caller_cwd 能力并对齐 # Memory 目录路径"),
        size: 204594252,
        manifest_sha256: "5f7f3adfc3ac59c397fca4a3aece84d40e55233a8bac4a15d7456655c38d791d",
        sha256: "5f12583319da4f11287836f2ea6f2d85168d3c2bc6b33965387bac5f7ee789b7",
    },
    PinnedRelease {
        tag: "payload-2026.12.18-crag-6.0.34",
        label: Some("6.0.34 macOS 槽位对 Claude Code 和遥测按 macOS 呈现，修复语言环境告警"),
        size: 204591824,
        manifest_sha256: "5d627c7f4bdae520bbdcd65e3cee118c99c2bcd9fadfc0108fd4380393c0fdc7",
        sha256: "ff2c2a64d6166eacd11c9a4b81ae64075331b656b9114b037a7afd8ff3a4fa85",
    },
    PinnedRelease {
        tag: "payload-2026.12.18-crag-6.0.33",
        label: Some(
            "6.0.33 保留记忆与槽位一致的环境信息，加强 Claude Code 环境隔离，支持不缓存请求",
        ),
        size: 204534772,
        manifest_sha256: "c7b59918717498d10ca7b107b0c37fd223133e068f308a163d9b8b9b4db07ba9",
        sha256: "82469721640508cfd05b06bc4fbe4a4df376efdc22bd0f9d3f6ec5a42c788249",
    },
    PinnedRelease {
        tag: "payload-2026.12.17-crag-6.0.32",
        label: Some("6.0.32 提示词时区和语言优先使用当前 VM 配置"),
        size: 204488799,
        manifest_sha256: "f2dfe07ffa2f6b5a587fec9659ee009c0b46f0047d07dfdc97715d22367b0029",
        sha256: "cd5ad217fb2d00029e1e6bfa80b6bf7d23cbd0b78c9b95ea5ccce6d962e652c5",
    },
    PinnedRelease {
        tag: "payload-2026.12.17-crag-6.0.31",
        label: Some("6.0.31 工作目录仅取自调用方，缺失的系统环境字段由当前槽位补齐"),
        size: 204487071,
        manifest_sha256: "753cd438c59dbf23372f6daa32bb3ebc5774d0cc801f36d925ddaa2c4e33cd09",
        sha256: "4d34986146fb3e9ebddfbc3032dafdf564493f1902110ff3f64a1e2aa5756bec",
    },
    PinnedRelease {
        tag: "payload-2026.12.17-crag-6.0.30",
        label: Some(
            "6.0.30 CRAG 普通请求只使用调用方提供的工作目录和环境，避免注入 VM 环境与记忆路径",
        ),
        size: 204485881,
        manifest_sha256: "be627a14373acf4e2ce02ef3f37ede85308ba7ed8236d0860b1d5a4f5e525419",
        sha256: "1ae6955087a866f24299d0b70465c23546aecdc2430dd82ef0f42963d1fd4985",
    },
    PinnedRelease {
        tag: "payload-2026.12.17-crag-6.0.29",
        label: Some(
            "6.0.29 伴生 PTY 遥测独立配置/OAuth 隔离、DSR 转义边界修复、冷启动遥测回执门控（12s）与空闲脏内存自动轮转守卫（crag#111），密钥零轮换",
        ),
        size: 204309855,
        manifest_sha256: "1b1bdbdffdefb4482fe121d264ecb24c7f4f4ab1a855341123b1d21a3c15e1af",
        sha256: "b1438b0b03bd2821fa06ec795b42126232f1c3477a30f5905c7a8a5a4d3960ae",
    },
    PinnedRelease {
        tag: "payload-2026.12.17-crag-6.0.28",
        label: Some(
            "6.0.28 对齐 CC 2.1.337 1:1 线协议、上下文压缩与伴生 PTY 原生 TUI 遥测（crag#109，联动 #4377/#4378），密钥零轮换",
        ),
        size: 204283760,
        manifest_sha256: "b26cc5bff45309af9088ec7c856314d329e17217a6ef8a7d41574bc466ad9d10",
        sha256: "f2c0efe1b08d9a0f6080b569b2036113c1ec4480ff4d75d4d029b5f342893532",
    },
    PinnedRelease {
        tag: "payload-2026.12.16-crag-6.0.27",
        label: Some(
            "6.0.27 修复 # Environment 型号句带点版本号截断（#4153）与 count_tokens 剥离 tool-provenance beta（#4056，crag#108），密钥零轮换",
        ),
        size: 204074693,
        manifest_sha256: "23adada8ffff388fad10cd059a808a1741311cf7d9867b5714916566c3bd7a0f",
        sha256: "90c95ad027778b19fd44a222540e13731cbb7feba5c6ecd6d92f755cca9f8e0f",
    },
    PinnedRelease {
        tag: "payload-2026.12.16-crag-6.0.26",
        label: Some(
            "6.0.26 支持入站真实工作目录（pwd）透传到 # Environment，无 pwd 时回退 KVM 实际路径（crag#106，联动 #4327），密钥零轮换",
        ),
        size: 204072927,
        manifest_sha256: "dbb70a2ea576db44ba8c9bde233ed8e69a112966c1af0b8ab377fa1fcc1b953a",
        sha256: "79a159017b4879c33947fb18c17b515947836b290ba12a01b5e054b9d2fff850",
    },
    PinnedRelease {
        tag: "payload-2026.12.16-crag-6.0.25",
        label: Some(
            "6.0.25 对齐 CC 2.1.337 出站线协议（[1m] 剥离与 context-1m 顺序、非 main 类路由、haiku-4-5 thinking、零工具与 sandy-plover，crag#105），密钥零轮换",
        ),
        size: 204057431,
        manifest_sha256: "68781c331dc6921329beb003565a6827ec3961ec57205f56ca802c93aedb9e59",
        sha256: "f7fc3f2bec74e8fb3f4e97de8a26b6e1e10079467657859a8006dcd3d9537767",
    },
    PinnedRelease {
        tag: "payload-2026.12.14-crag-6.0.24",
        label: Some(
            "6.0.24 修复 messages.1 400（#3924）与 cc_prev_req 状态问题（crag#103），密钥零轮换",
        ),
        size: 204050447,
        manifest_sha256: "a3b21b1aeffc57d249ef750908721705e4022a2bb70e4e4110790d0d3adbbf25",
        sha256: "e53161c62e9748df438c1a20394689698929186b93382fb7f29c198d158bdaca",
    },
    PinnedRelease {
        tag: "payload-2026.12.13-crag-6.0.23",
        label: Some(
            "6.0.23 修复 count_tokens 因 tool-provenance 被拒返回 400，保留正常推理的 beta 顺序（crag#98 / #4056）",
        ),
        size: 204047981,
        manifest_sha256: "b91e4ace59b1e77f08d724157ef99a9f1bb67bfabb864689e95b79c06d9a325b",
        sha256: "9b9f001bf1b559867c45021156b4b16dbe06fe468e57af7203d375134c193386",
    },
    PinnedRelease {
        tag: "payload-2026.12.12-crag-6.0.22",
        label: Some(
            "6.0.22 修复 Anthropic 长对话压缩后工具续接误报 409，保留真正断流时的重放保护（crag#96）",
        ),
        size: 204047372,
        manifest_sha256: "c36bab592975768b1d74073753ac6235fba2ac443f245d085e3971dd6fa908c2",
        sha256: "a5f2b01226f987e5d956253ce1bcb277c6f14b21c967919efe1f35f14038ac51",
    },
    PinnedRelease {
        tag: "payload-2026.12.12-crag-6.0.21",
        label: Some(
            "6.0.21 官方最简提示词下，短请求不再自动添加缓存断点，保留显式缓存和长前缀行为（crag#95），密钥零轮换",
        ),
        size: 204047980,
        manifest_sha256: "af144d75a193e2fff1e00d3d45d85817889299f7c6533885b00853ce1fb49859",
        sha256: "d5ad167d50df0bb1a5408700fedef38993104825b139c55ddde01594e365f7d5",
    },
    PinnedRelease {
        tag: "payload-2026.12.11-crag-6.0.20",
        label: Some(
            "6.0.20 支持 --resume 续接 diagnostics.previous_message_id 透传（crag#93）并修复 compaction/sideQuery 省略 tools 时残留 tool_reference 触发 400（crag#94 / #3880），密钥零轮换",
        ),
        size: 204042582,
        manifest_sha256: "73b675f4bf7757ed67a0826868dbf5754d221061528992c272244aed3e1cda92",
        sha256: "55ed1456ecea6f9ef537b50848bc6a8d588b6cc8d7fb8ec175ba2ffa75a9b5a5",
    },
    PinnedRelease {
        tag: "payload-2026.12.11-crag-6.0.18",
        label: Some(
            "6.0.18 锁定 CC 2.1.337 出站与遥测对齐基线（#89）并修复 auth-service 回环 X-Real-IP 限流（#90），继承独立 KVM 客体实时 SSOT，密钥零轮换",
        ),
        size: 204038253,
        manifest_sha256: "e55bc843d6a824caf9bbafba0901db4bc11e15ef8fa760691064bed34f59368b",
        sha256: "8d0eb8bc8d987ff3b4a259316f533302070a01695fe867a03831b82ce5418046",
    },
    PinnedRelease {
        tag: "payload-2026.12.10-crag-6.0.17",
        label: Some(
            "6.0.17 独立 KVM 客体实时采集真实 OS/Kernel/Distro/Hostname 作为 SSOT（消除 ubuntu/6.1.0-31-amd64/apt 伪造并免疫陈旧 credentials machineProfile），暴露 env_projection 遥测状态，密钥零轮换",
        ),
        size: 204040764,
        manifest_sha256: "b47750568ced7fb39d45f1d6b21dafd74db69f2bc346e1ec5bddd6852f298eb5",
        sha256: "2e562ab0724281289bd6e55925702aafb352ad7cb9bc02570d53e6498b45f237",
    },
    PinnedRelease {
        tag: "payload-2026.12.10-crag-6.0.16",
        label: Some(
            "6.0.16 默认 caller 模式下 0 工具轮次出站 tools: []（不再注入 14 个未声明 CC 内置工具），配合直传扁平工具契约消除 0 工具越界调用，含 2.1.337 CLI 1:1 全流量重建，密钥零轮换",
        ),
        size: 204051410,
        manifest_sha256: "25d51a10ce2a397a5290354aca9d5f97c044ebe8399c9e29848c875076ca518e",
        sha256: "72abf9c95523623d740db3b91bd8973a3375cc1d6906d1ea8d472e0ec5dc190f",
    },
    PinnedRelease {
        tag: "payload-2026.12.10-crag-6.0.15",
        label: Some(
            "6.0.15 隔离调用方工具契约（有自定义工具时不再强拼未声明 CC 内置工具，根治 rawName=\"Bash\" 契约越界），含 2.1.337 CLI 1:1 全流量重建，密钥零轮换",
        ),
        size: 204052409,
        manifest_sha256: "af6b2551bd55a93ac58d0f19bf6cdde1f27c6bc21825ffdcbf8a5e55b88102b2",
        sha256: "cb84cb6a4f67058f6d97704dec8e2084f636107121b19f4c72bd84ba97280f42",
    },
    PinnedRelease {
        tag: "payload-2026.12.10-crag-6.0.13",
        label: Some(
            "6.0.13（历史）修复 Bun SEA 遥测 env.node_version 残留 v24.3.0 与 X-Stainless-Runtime-Version (v26.12.1) 不一致 + 裸 ephemeral cache_control 继承 1h 纵深防护，含 2.1.337 CLI 1:1 全流量重建，密钥零轮换",
        ),
        size: 204050029,
        manifest_sha256: "e0351a1627780dad8cddacb16b89d1ba616077c05b9be94164fd87ecd74eb0e5",
        sha256: "c20f92058229b2b4971ebc256324b2308349a21338464030dd89b1ac729072d1",
    },
    PinnedRelease {
        tag: "payload-2026.12.10-crag-6.0.12",
        label: Some(
            "6.0.12（历史）修复 Claude 4.x messages[1] per-turn-control 400 + 修复超长首条 user prompt 致 first_user_prefix 撑爆 128 KiB SHM RequestHead 并隔离 DataTxWriterActor 协议错误，含全流量 2.1.337 CLI 流式 1:1 重建，密钥零轮换",
        ),
        size: 204016268,
        manifest_sha256: "4f7eaf6d79af5643f7c785f779a02dd83894623ac15af8253b26062e8f33adae",
        sha256: "291e41aeded8c9c6b641c9286efb17aad35360272e52d147b16ac7b76e215cfd",
    },
    PinnedRelease {
        tag: "payload-2026.12.10-crag-6.0.10",
        label: Some(
            "6.0.10（历史）CRAGSHM6 零 DOM 热路径 + 全流量 2.1.337 CLI 流式 1:1 重建（preserve_order、规范 beta/块键序、fp3/计费状态机与空 profile device_id 兜底），密钥零轮换",
        ),
        size: 204016459,
        manifest_sha256: "c99ecf63e11bf304c3a6d1a12cf6821b0ba2e95f6e0fc89aca49615c6f56af1b",
        sha256: "2dcad9526b71067e6c00793050e8d56aec856ef5ae8a6cc7a798ca324aef1f2f",
    },
    PinnedRelease {
        tag: "payload-2026.12.08-crag-6.0.7",
        label: Some(
            "6.0.7（历史）补齐 CC 2.1.337 全链路对齐（Config 1/2 提示词分段与锁、Haiku 4.5 11-beta、结构化输出/Compaction/Advisor/Subagent 透传与零双重前缀），密钥零轮换",
        ),
        size: 203419742,
        manifest_sha256: "5f26e23d000c60325020b11f464f29a8ad1417f7de909909a91973263b48ad9f",
        sha256: "f305926b177d2bcbf9126c64a29077caf0a60a3757faa1a7408315933b40ea64",
    },
    PinnedRelease {
        tag: "payload-2026.12.07-crag-6.0.6",
        label: Some(
            "6.0.6（历史）内置 Claude Code 2.1.337、三层动态 protocol-spec 热重载与 x-claude-1p-* 线序对齐，密钥零轮换",
        ),
        size: 203360673,
        manifest_sha256: "293038cd3a1d49fcb96c7cb1c620ad18146c45ed02670707b292dc4ecbdcf937",
        sha256: "aa419e79131eabc706c0fd9795dc46e7b12c890ff50c97534a3513c1b7b4cd16",
    },
    PinnedRelease {
        tag: "payload-2026.12.06-crag-6.0.5",
        label: Some(
            "6.0.5（历史）修复全模型中段 role:system 误提升篡改 system 致缓存止步 ~27.2K、修复 Haiku 4.5/5m 超 4 断点误裁 system[2] 静态前缀、修复 total_tokens 递减重复注入 sys[3] 与中段消息误抓 Environment，密钥零轮换",
        ),
        size: 166601955,
        manifest_sha256: "d31b106b2410247e58a0b7ac9ed3db655a6714ed9af0223173e8e1e5aff678fc",
        sha256: "639dd54a2f1f5a0475b8df6e3ded3adee48396aa3ab04f2e18da5a36b917c6b5",
    },
    PinnedRelease {
        tag: "payload-2026.12.06-crag-6.0.4",
        label: Some(
            "6.0.4（历史）移除 V6 工具名 mcp__crag__ 强行改名恢复与 V5/vm2api 透传对齐，修复 ToolSearch tool_reference 与第三方工具双重前缀 400，密钥零轮换",
        ),
        size: 166615933,
        manifest_sha256: "c47300d978d892699bd9749485c9ca631d1691e6093702320a5486226223d523",
        sha256: "74be07a55b18b6248e409d15c54817a4bbf5ba0b6142076910bc11ce10ae940b",
    },
    PinnedRelease {
        tag: "payload-2026.12.06-crag-6.0.3",
        label: Some(
            "6.0.3（历史）对齐 vm2api 调度器契约（503 slot_busy 过载回退、effective_max_builders 动态并发、轮转 recovering:true 200 健康态、流式三条件租约与零依赖脱敏观测），密钥零轮换",
        ),
        size: 166622910,
        manifest_sha256: "5d11c801eb30eeb6caa7fa25f3f2fbc94298cbbfe11e555dc39269701bc642a8",
        sha256: "66e14aff5a40f12425620e2c7e7543c76cff35972fab71d677b91de0adf5bf07",
    },
    PinnedRelease {
        tag: "payload-2026.12.05-crag-6.0.2",
        label: Some(
            "6.0.2（历史）修复 KVM 遥测审计日志 EACCES、新增内存遥测运行态与 /internal/v1/telemetry/log 可观测性、修复 opt-out 解析与 SIGTERM 关闭竞态，密钥零轮换",
        ),
        size: 166415385,
        manifest_sha256: "80aa102a8020e5dc12a85a27d447537f54eec59355e73b4f022cd23b40133090",
        sha256: "2e3c8a799ab728373a6e527385a4c69489c5092566ab7c3297a4a5fdcdc93884",
    },
    PinnedRelease {
        tag: "payload-2026.12.05-crag-6.0.1",
        label: Some(
            "6.0.1（历史）修复 V6 单 CC set_model 非流式校验探针导致 4.x 模型未加载完整官方系统提示词的问题，补防缓存污染与 agent_session 对齐，密钥零轮换",
        ),
        size: 166394349,
        manifest_sha256: "50b93e474e789dfac877defeea7b6aa7b34bb8dab9a453f097558965ade7bf2b",
        sha256: "35d2baa5730fae6c3dd8a42242092db5373475f87c3c863a33e28e40d53257f2",
    },
    PinnedRelease {
        tag: "payload-2026.12.05-crag-6.0.0",
        label: Some(
            "6.0.0（历史）V6 单 CC 进程 SHM 架构、按模型族真实 2.1.321 采样、版本封顶降级对齐与 KVM UserNS 沙箱修复，密钥零轮换",
        ),
        size: 166400194,
        manifest_sha256: "82c262bd35524f21fb00871a94e488f7b3ae57f20d353e21af1e7a675cd61245",
        sha256: "8111e115a373e759c1d8869431f39783a80f952eccbbae8922ba7fc7538cc160",
    },
    PinnedRelease {
        tag: "payload-2026.12.05-crag-5.0.8",
        label: Some(
            "5.0.8（历史）保留共享内存传输，修复系统指导重复注入，保留调用方上下文与缓存边界，密钥零轮换",
        ),
        size: 167003719,
        manifest_sha256: "980efbc381d72a30cd3900963e4fab60e7a637f226e3a9f790e97e28fe1938fc",
        sha256: "26cbda164ea8a2269fc35ef5701bc51796b89a1f767dcd3cdf197047938aa2c7",
    },
    PinnedRelease {
        tag: "payload-2026.12.04-crag-5.0.7",
        label: Some(
            "5.0.7（历史）保真 2.1.321 # Harness 前导换行、修复关行为指引时 environment 断点丢失、超 4 断点优先保护 global 前缀与 5m 去 global scope（wire/Mode B SSOT），密钥零轮换",
        ),
        size: 166996682,
        manifest_sha256: "cf9e842503e152173fff589865eb55bc235b506f51a26d070ee4149b1fd4f67b",
        sha256: "58537fd7ffb31aad4bb2745fdb495f3a6b98a45a031a5f1186be24c10ce67bb6",
    },
    PinnedRelease {
        tag: "payload-2026.12.04-crag-5.0.6",
        label: Some(
            "5.0.6（历史）修复 Beta 门控与 count_tokens 一致性，保留 5.0.5 构建基线，密钥零轮换",
        ),
        size: 167000088,
        manifest_sha256: "cee888c4ce9895c7feb6f8a1a53b6c60ba284f8d83c171e8f01744c1f9734dfd",
        sha256: "7f7015421da515d64158fbb34d767d8b5ccdda2e2df308ab62da44ba1ee885ac",
    },
    PinnedRelease {
        tag: "payload-2026.12.02-crag-5.0.3",
        label: Some(
            "5.0.3（历史）加固三平台槽位环境防宿主穿透、子进程 SHELL & LC_ALL 可用性回退、Mode A 大包流式对齐与 manifest 能力声明，密钥零轮换",
        ),
        size: 166905386,
        manifest_sha256: "e9869cb12215f0e8c570110ff014f619673ba526e7f8672a7354d011d89a8c29",
        sha256: "65e7686811b0600c1ebff61a7ffcd650cef1f89d082187ac56c4f4e16844be8b",
    },
    PinnedRelease {
        tag: "payload-2026.12.02-crag-5.0.2",
        label: Some(
            "5.0.2（历史）合入零注入动态计费头（5.0.1）、三平台槽位机器画像、3 类内核泄漏隔离与 /internal/v1/slot/reset，密钥零轮换",
        ),
        size: 166854868,
        manifest_sha256: "94a551052b112567286fadb78213a4c9ad86dbb5a63669b2c63c138ca46d2a20",
        sha256: "0fc6b7ab1dfef5094afb9341d96f50d0d799e9425270fac27c373ae37bc3dd0b",
    },
    PinnedRelease {
        tag: "payload-2026.12.01-crag-5.0.1",
        label: Some("5.0.1（历史）bug fix"),
        size: 166709243,
        manifest_sha256: "26a35d0619124281a1c852c9e09c4a0971da4bf178703da9ffdfa40491d03a5f",
        sha256: "d70d6965320d4d790061454f6af0cb99277f12ff608f4992f187146ab8cb759c",
    },
    PinnedRelease {
        tag: "payload-2026.12.01-crag-5.0.0",
        label: Some(
            "5.0.0（历史）授权字段 AAD 绑定与兼容桥（签发端默认 legacy，存量授权继续有效）、定向 VMP、fat LTO，密钥零轮换",
        ),
        size: 166711241,
        manifest_sha256: "fa4bb2be3991efb0f7d4a0bcc38aa63a6747d745832f4f73fcb21bd9e102f285",
        sha256: "0834b9bad7abc991385ed268a600dacaabfbb5b66a0ee2da6f8d185d37316632",
    },
    PinnedRelease {
        tag: "payload-2026.11.30-crag-4.0.5",
        label: Some(
            "4.0.5（历史）修复 Mode B 零注入缺失 billing header prompt_version=、对齐 cli/human 入口与 PromptSpec SSOT",
        ),
        size: 169916088,
        manifest_sha256: "48da0b148da0605d444b431fff97e1f1bfa9c39a545c5fe36eb5ba7aa1ce2667",
        sha256: "fed4fb5d741506eafff6e11ef2dac3fbaa03b1df2ced322ebf61ac251ee76763",
    },
    PinnedRelease {
        tag: "payload-2026.11.30-crag-4.0.4",
        label: Some(
            "4.0.4（历史）内嵌 2.1.321 协议规范 SSOT（Mode B 零注入缺失 billing header prompt_version=）",
        ),
        size: 170015568,
        manifest_sha256: "322d7b63cf6be816784b5937a6c9d2730c7927d4d7be156c63d43ccba1918a67",
        sha256: "8d8671687ac2ef442e13dc5a79a382e7a6acddef94472975ff6228b0ef802445",
    },
    PinnedRelease {
        tag: "payload-2026.11.30-crag-4.0.3",
        label: Some(
            "4.0.3（历史）修复 Mode B 缺失 safeguards 及 15+ 请求体 Beta 推导并保留调用方 anthropic-beta",
        ),
        size: 169907349,
        manifest_sha256: "aa3d9fcb1a852d6c0331ad3414101d4e9f2b835bc1674e494349b75f3faf8dde",
        sha256: "8a882eebcf84ca0a1c1b0b8b8000acc4ee9aed54f16e83b08198ec854737d4dd",
    },
    PinnedRelease {
        tag: "payload-2026.11.30-crag-4.0.2",
        label: Some(
            "4.0.2（历史）默认 native_multisession 与 KVM 沙箱加固（Mode B 缺 safeguards 等请求体 Beta 推导）",
        ),
        size: 169904599,
        manifest_sha256: "4c3c84480621f77b0592eab3511602c61a152eed27af39154c79c3fdc5c5c481",
        sha256: "6b9527c48362e43bc84fb720ea3a8327d249dafa58111dcf9d54779b5bf29fa8",
    },
    PinnedRelease {
        tag: "payload-2026.11.30-crag-4.0.1",
        label: Some(
            "4.0.1（历史）修复 crag-debian13 KVM `/run` noexec 下原生资产回退至可执行 `work_dir`",
        ),
        size: 169747934,
        manifest_sha256: "90f10cd63537fc33587de57d9c436496f50df8ab20b7427f9d439eab876300c7",
        sha256: "3a194c5c9755b7a0c08ce3b2e7c67a505eba82038cbdaf784e4940cf4afa17fa",
    },
    PinnedRelease {
        tag: "payload-2026.11.30-crag-4.0.0",
        label: Some("4.0.0（历史）V5.1 native_shm 双平面接管（KVM 缺 noexec 资产目录回退）"),
        size: 169859835,
        manifest_sha256: "4cd3395f31a65066b437221d40e12f2a725a721c6849565132e27bd9e7c070c2",
        sha256: "9d9f63cdd545099cf7f605c21888cdf91f7606581cc6d1c6d0bc495c0169c66a",
    },
    PinnedRelease {
        tag: "payload-2026.11.28-crag-3.1.31",
        label: Some(
            "3.1.31（历史·V4 Headless Bridge）收口 wire.rs Beta SSOT、门控 diagnostics 注入并移除重复 runtime beta 推导",
        ),
        size: 168956657,
        manifest_sha256: "270fcd28e6e61e597d5425f861c4c7dcda532b7991c31fabcf35ffb552c81cd0",
        sha256: "58ef8c34d2a8d13451ad221113b7eb17288dfa3600f6fd740e41601c843c51a9",
    },
    PinnedRelease {
        tag: "payload-2026.11.28-crag-3.1.30",
        label: Some("3.1.30（历史）缺 diagnostics 门控与模板 scope/extra_betas 防护"),
        size: 168939626,
        manifest_sha256: "129dde38496b20ea8d9d8582551a0138ffaa02bba3f751e9c4de360388bbd33c",
        sha256: "46d3fced7991064275770f9143475e6d5c28d449e7579e5698c463b84a15c1bd",
    },
    PinnedRelease {
        tag: "payload-2026.11.28-crag-3.1.29",
        label: Some(
            "3.1.29（历史）缺 3.1.30–3.1.31 顶层缓存/Haiku 5.5/count_tokens 与 beta SSOT 修复",
        ),
        size: 168929186,
        manifest_sha256: "b035d4e6824c3c15f53be8d58bed3b37192ef1fe44bcd2f5e6f9a9af72fc24a5",
        sha256: "2c780520df6f3301e267cc1d521167964c0d96371847b738c37f18068e61371e",
    },
    PinnedRelease {
        tag: "payload-2026.11.28-crag-3.1.27",
        label: Some("3.1.27（历史·含 409/inline-tools 缺陷）统一 PromptSpec v1"),
        size: 168930962,
        manifest_sha256: "6b8ad1e85df367c37f22cfc7661a67e51d8ccba72a21408d64efef8e02162c2e",
        sha256: "31d94d341061789bdda7f34f115cf35037b913c43b55c8df65ae1f7061388ecb",
    },
    PinnedRelease {
        tag: "payload-2026.11.28-crag-3.1.26",
        label: Some("3.1.26（历史·含 409/inline-tools 缺陷）原生 V4 Headless Bridge"),
        size: 168863735,
        manifest_sha256: "e8a6cd7e0481622c48c03fb50ab039f9d3ccd87a5c5534770570a4f5181959b9",
        sha256: "cad5fe5ebb7c35d7c8eec54265d346c7faad7a09358c859cd3d4d8fe4bed14e5",
    },
    PinnedRelease {
        tag: "payload-2026.11.27-crag-3.1.25",
        label: Some("3.1.25 修复空串 crag_prompt replace 静默回退官方提示词"),
        size: 171332562,
        manifest_sha256: "7d95b8f9228ce3248536193c995cd8ca6f39ad3742fdcf08681fb9202e26b09f",
        sha256: "005a664e9358a78d94b216d7648d099ddfa7ddebc14f725e41ce248edffd121f",
    },
    PinnedRelease {
        tag: "payload-2026.11.27-crag-3.1.24",
        label: Some("3.1.24 修复工具续接拒答后追问死锁 409"),
        size: 171335019,
        manifest_sha256: "c6dc588ef37a575673258bafa1db7d2ef8901daccd991890fc58bb7bf8fb601a",
        sha256: "f6342c577784159a89352c0aab8fb4ea86f0cc55a024c59904c530dbdbcad934",
    },
    PinnedRelease {
        tag: "payload-2026.11.26-crag-3.1.23",
        label: Some("3.1.23 Advisor 用量 iterations 透传与输入归一化"),
        size: 171335938,
        manifest_sha256: "52ec5b674d8df1da42c81d823b75f37245ee43e327018e99d5a5f4b514737daf",
        sha256: "701a1d9e3799fd34729941c6b942c47d365da629c2a465fe72045eeacc16da00",
    },
    PinnedRelease {
        tag: "payload-2026.11.26-crag-3.1.22",
        label: Some("3.1.22 Advisor 工具多余 input_schema 归一化透传"),
        size: 171330504,
        manifest_sha256: "af6d6808a500f48d0138d71606e59fc38697c2762e708ba21b6306d669fc3c82",
        sha256: "2f1bfef54f50902cce8ca62c6ae0a986017e2e28d8ca7cf430e9e006982237cc",
    },
    PinnedRelease {
        tag: "payload-2026.11.26-crag-3.1.21",
        label: Some("3.1.21 原生遥测真实上传观测与验证"),
        size: 171328602,
        manifest_sha256: "5fb232bcaeb15bb2025afd6efcd0cb0c8ae7b3cc5caac9e2b063e008f30816d3",
        sha256: "288d4120768c984fc01df90303da27d8755898046db9954c4312e8fa0e6dc469",
    },
    PinnedRelease {
        tag: "payload-2026.11.25-crag-3.1.20",
        label: Some("3.1.20 转录文件回收、401续跑重试与 OAuth 用量转发"),
        size: 171286019,
        manifest_sha256: "b34b3574bd4e2232c28706d56d5c1ff7524a65df630c10b3a4f16746ffd5e09b",
        sha256: "8b0d2bd3d9a3944f9f4532f1f2b260003f2337380a6d35420a5e670be2fe8aa6",
    },
    PinnedRelease {
        tag: "payload-2026.11.25-crag-3.1.18",
        label: Some("3.1.18 中断工具续接冷却恢复与审查结果透传"),
        size: 171194028,
        manifest_sha256: "b45291ebb3d336b1c66e2a1338a056f877dd6423bedcb02dc8b2717608fbb569",
        sha256: "007837bfaf155c9e5897dfddc7d4e29d5a993689c3cfc7faec595f78edfd7c8b",
    },
    PinnedRelease {
        tag: "payload-2026.11.24-crag-3.1.17",
        label: Some("3.1.17 Auto Mode 审查结果透传修复"),
        size: 171083280,
        manifest_sha256: "1dfcbc08d475cbc6872e03b207389be01d6207366e3f27530cb97586f6a66ed8",
        sha256: "207fb45bf6799a91b39957f2cb42e00b61e9457b7804d30d321cc9fece84b1ab",
    },
    PinnedRelease {
        tag: "payload-2026.11.23-crag-3.1.14",
        label: Some("3.1.14 MCP 续接恢复修复"),
        size: 171094224,
        manifest_sha256: "a7a053d0b2eb54472000cba576b7364042b838a9c75f65605d5529b8634afe1b",
        sha256: "d0b52089efd324fe23f6189b6863a763b6b1ac4f47250561819cdbc4ad6189c8",
    },
    PinnedRelease {
        tag: "payload-2026.11.21-crag-3.1.12",
        label: Some("3.1.12 Datadog 遥测修复"),
        size: 171069832,
        manifest_sha256: "f5c00bd6fdafd23a9ef01ba0c449177da630235121b1f96eef2dc3abb74ef670",
        sha256: "222a323858fe60f4092f10ebbef391db86e9cbb14212199578303a33e9ce1eba",
    },
    PinnedRelease {
        tag: "payload-2026.11.21-crag-3.1.11",
        label: Some("3.1.11 MCP 等待与恢复"),
        size: 171061071,
        manifest_sha256: "433bf13fe6cd188af60e152d3a60971372cfabb11168e46641c23870269f0279",
        sha256: "ad1cdc6483f71e5c47eb0fa7abb2d1486e19ee705640d6be5139566d1a1db602",
    },
    PinnedRelease {
        tag: "payload-2026.11.20-crag-3.1.10",
        label: Some("3.1.10 遥测修复"),
        size: 171058868,
        manifest_sha256: "1e78af225e07e2b4adf0ba6074f32c313b725f5a15ae7156735622bf5ecbd71b",
        sha256: "faafd0011dbfd8d4d136eaf3056b57520d5e00777f37bd2d864edc81b4c49026",
    },
    PinnedRelease {
        tag: "payload-2026.11.20-crag-3.1.9",
        label: Some("3.1.9 子代理槽位调度"),
        size: 170999424,
        manifest_sha256: "aa67bb6214d3931a73cfbcfcdb8327d510cacb7ed8a83c006464a41563fa6c2c",
        sha256: "68fe21ab5f1f19cb3482749a63a37d71328eaad967ede3ccff03337a54291614",
    },
    PinnedRelease {
        tag: "payload-2026.11.20-crag-3.1.8",
        label: Some("3.1.8 账号变更续接恢复"),
        size: 170992580,
        manifest_sha256: "8efbbf765967631a5c5d1f1c809f34264c1acd945b08db61d0aecbbf9ca93822",
        sha256: "890b7d5bbfbac5ad4d1c01a70df0f549ce2e739d3a5f2d52c2954a8ba95e7c87",
    },
    PinnedRelease {
        tag: "payload-2026.11.19-crag-3.1.7",
        label: Some("3.1.7 固定 CLI 入口"),
        size: 171009876,
        manifest_sha256: "2bd7ce44f2dcabc6f0b08a4561966f5c5e17a8ae3b8c3e91c635b509c1573ec7",
        sha256: "9a2866473b0a8be9cd64be6f00dab41aa8e2b8310ab0899613cdfdd99cf34911",
    },
    PinnedRelease {
        tag: "payload-2026.11.18-crag-3.1.6",
        label: Some("3.1.6 原生遥测控制"),
        size: 170991467,
        manifest_sha256: "f1e687b7d256afee53438a4ce35c75b08851c57460065fbf20995cda36fe5aac",
        sha256: "6846f67eb52c12d35514ec7d51a77b4ab9526368a2d4f1c701ca2517374ace92",
    },
    PinnedRelease {
        tag: "payload-2026.11.18-crag-3.1.5",
        label: Some("3.1.5 标准版"),
        size: 170849999,
        manifest_sha256: "62a1ba1a006d011e07fc62fa1e1ee4950cd498d6be8ec3cc19358025c08471ec",
        sha256: "931f1eb0e0dc5cce9b0cd80f68fd818772d5db9b710e66c204b75a003daeb1b5",
    },
    PinnedRelease {
        tag: "payload-2026.11.17-crag-3.1.4",
        label: Some("3.1.4 标准版"),
        size: 170833337,
        manifest_sha256: "67224bbec4d1db42b7c446b22a674702d41d2ed0aaf61f26ab60764a5085a235",
        sha256: "295e40ba1b1830c0e8b58540d96633b1aa6f2c52f6a437c09e6c976d9f21238c",
    },
    PinnedRelease {
        tag: "payload-2026.11.17-crag-3.1.3",
        label: Some("3.1.3 Compact 修复版"),
        size: 170786978,
        manifest_sha256: "b96330de47eac3e6977f419db9387ffa2346a4c394af09b680025f5d2d2691ad",
        sha256: "49d87f716494d5ef8eeac8e579c88ac2a5d6971cf30341df50e4ae6a4526e6a6",
    },
    PinnedRelease {
        tag: "payload-2026.11.16-crag-3.1.3",
        label: Some("3.1.3（原发行）"),
        size: 170914192,
        manifest_sha256: "6c9273c7629d3f017c361df1000766b89e10eabd3e18db41aae66060bd3316d2",
        sha256: "2643dd84b8dd641645aff692983f2825d043264590844d520aefe293150c08b9",
    },
    PinnedRelease {
        tag: "payload-2026.11.16-crag-3.1.2",
        label: Some("3.1.2"),
        size: 170881721,
        manifest_sha256: "e5c65d050b322f907518943ad6340330a51e0b7f2aa97c459fab49a10c120067",
        sha256: "74e9ba52f18a52126fe61a3d95a89fe854972387459aed1def83bf3714cba8c3",
    },
    PinnedRelease {
        tag: "payload-2026.11.16-crag-3.1.2-legacy",
        label: None,
        size: 170897634,
        manifest_sha256: "c38f0dece88c0ada665c544f0c16d4295784e7b230de316ea6297532b4abca61",
        sha256: "29035f48824ff83d1e9fbfb84a9236e245938387c7f39d4ff9c4ffff7d9a770b",
    },
    PinnedRelease {
        tag: "payload-2026.11.16-crag-3.1.1",
        label: None,
        size: 170863146,
        manifest_sha256: "3c6ee46a9eea024273f2377bd8fa544230899c690c2bc46ff7dd205bcf12fa1d",
        sha256: "9ed1a4fe2931d44c946aef5288dfc3665f877451b73f0fc55338dc93f135f720",
    },
    PinnedRelease {
        tag: "payload-2026.11.16-crag-3.1.0",
        label: None,
        size: 170903030,
        manifest_sha256: "9e406141c6fb796c7f47faefc6b603b6f386fe0cb4eff31e1dc4f69021fd75e5",
        sha256: "009678bf98c1c1d1707105ca19a37a9b05a2859bc4582fd1f16fd0b245f16e25",
    },
    PinnedRelease {
        tag: "payload-2026.11.16-crag-3.0.9",
        label: None,
        size: 169637207,
        manifest_sha256: "2fa0fa5ec860563855659a9209bdb686ba04e37b267ba57f4890494fd898ed73",
        sha256: "dab028d2041dc29ac07a6afc6d1d12e73dd33f1417b22a56dbe19a94ac2cc0cd",
    },
    PinnedRelease {
        tag: "payload-2026.11.16-crag-3.0.9-legacy",
        label: None,
        size: 169718051,
        manifest_sha256: "9c608280cfbfb38463f44a5a0125edd84279bd469d18607d9a07bce2e2960ef8",
        sha256: "95b320100f188ac868a9b8d801c1795ddea03b4fcdb7a311cb53c7912739bd18",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.8",
        label: None,
        size: 169316226,
        manifest_sha256: "ba6582b37790ab2ffca20c366c08318c4c909df6e7470699b8d81aa403b6cea2",
        sha256: "a5a386056dff5852e2902d809301aa1cdd4003a3067721d97db9abb1bcf0f079",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.8-legacy",
        label: None,
        size: 169274806,
        manifest_sha256: "1893360f958668f1940c86081a0e7a7b72be67704a5c287d94bfc3dd550b91aa",
        sha256: "c5cb88603a0c5eb73f3b9a9c2de5cdaa204d6a9935fabbaa45aa9805ec8f8b13",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.7",
        label: None,
        size: 169204324,
        manifest_sha256: "c3e56d9e31e446963501e8ed5a9dde09a93879907c8914e6f6c0a84e4f4967be",
        sha256: "609de350d1f60f53d9b5505766cdea60e6059d8cc2bb0693cde8baac18deccb5",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.7-legacy",
        label: None,
        size: 169150379,
        manifest_sha256: "0c2e6f6e7033386da8896ae0e46c78ff2001b3cc0a24da8001f9de3043b6a18c",
        sha256: "6836caf31d718b838419c126605bbc53e8761cd26922f1278b0eafdd8fb3fb53",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.6",
        label: None,
        size: 168091665,
        manifest_sha256: "6caedda497d59914ca1c341854c94bde8c53991f81a8ad5e12903b891cb59a4e",
        sha256: "9ea3a73c38ad72ef15c702990131ca8aa4907616f8bfbb349c537c0c7e5845c6",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.6-legacy",
        label: None,
        size: 167962811,
        manifest_sha256: "a88e9315f05fe8315d107a070ffc0494b0fcf9e66adea09e29e35c8be50fb028",
        sha256: "ca21ae8863ba94c7e99226d369ab7ee92056a5c04a07d16aa0a551828b41a785",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.5",
        label: None,
        size: 168090914,
        manifest_sha256: "ec9b706591e9e147059e1be5f689f6ae59ee1e630f97fef07169f53133fba917",
        sha256: "428b07b65586480473b3f5ebf1fe0a6c3c1444d1a45c611faad40737d22b818a",
    },
    PinnedRelease {
        tag: "payload-2026.11.15-crag-3.0.5-legacy",
        label: None,
        size: 167961689,
        manifest_sha256: "3677550ac1a2f24ee44e52a004b2092a7ed36e22c2d0e41e38c326e304f4dd34",
        sha256: "547347000e8597a05bb3917a966b4f4c5bfcc5a9cc0a408565ffccc6077d35f0",
    },
];

/// Paths and env the catalogue reads.
#[derive(Clone, Debug)]
pub struct CatalogEnv {
    pub package: PackageEnv,
    /// `KIN_WRAP_CLI_ROOT`.
    pub wrap_cli_root: String,
    /// `KIN_KERNEL_BIN`.
    pub kernel_bin: String,
}

fn trim(s: &str) -> String {
    crate::host_id::js_trim(s).to_string()
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file())
}

/// `jsonFile(file, max)`: lstat regular file ≤ max, JSON.
fn json_file(file: &Path, max: u64) -> Option<Value> {
    let st = fs::symlink_metadata(file).ok()?;
    if !st.is_file() || st.len() > max {
        return None;
    }
    crate::js::parse(&fs::read_to_string(file).ok()?)
}

/// `isReleaseTag(value)`: `/^v\d+\.\d+\.\d+$/` (trimmed).
pub fn is_release_tag(v: &str) -> bool {
    let t = trim(v);
    t.strip_prefix('v').is_some_and(|r| {
        let p: Vec<&str> = r.split('.').collect();
        p.len() == 3
            && p.iter()
                .all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn date_ok(b: &[u8]) -> bool {
    b.len() == 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'.'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'.'
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn semver3(v: &str) -> bool {
    let p: Vec<&str> = v.split('.').collect();
    p.len() == 3
        && p.iter()
            .all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
}

/// `isCragPayloadTag(tag)`.
pub fn is_crag_payload_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix("payload-") else {
        return false;
    };
    if rest.len() < 10 || !date_ok(&rest.as_bytes()[..10]) {
        return false;
    }
    let Some(v) = rest[10..].strip_prefix("-crag-") else {
        return false;
    };
    semver3(v.strip_suffix("-legacy").unwrap_or(v))
}

/// `geminiPayloadVersion(tag)` (`''` when not a Gemini payload tag).
pub fn gemini_payload_version(tag: &str) -> String {
    let Some(rest) = tag.strip_prefix("payload-") else {
        return String::new();
    };
    if rest.len() < 10 || !date_ok(&rest.as_bytes()[..10]) {
        return String::new();
    }
    let Some(v) = rest[10..].strip_prefix("-gemini-") else {
        return String::new();
    };
    let (core, rc) = match v.split_once("-rc.") {
        Some((c, n)) => (c, Some(n)),
        None => (v, None),
    };
    let rc_ok = rc.is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if semver3(core) && rc_ok {
        v.to_string()
    } else {
        String::new()
    }
}

/// The catalogue cannot read its cache selection (`kernel_cache_invalid`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheInvalid;

impl CatalogEnv {
    fn root(&self) -> &Path {
        &self.package.project_root
    }

    /// `releasePayload(projectRoot)`: `deploy/payload.json` (missing → `None`; unreadable → `Err`).
    fn release_payload(&self) -> Result<Option<Value>, CacheInvalid> {
        let f = self.root().join("deploy/payload.json");
        match fs::symlink_metadata(&f) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(CacheInvalid),
            Ok(_) => json_file(&f, 64 * 1024).map(Some).ok_or(CacheInvalid),
        }
    }

    /// `cragReleasePin(projectRoot)`.
    pub fn crag_release_pin(&self) -> Value {
        let Ok(doc) = self.release_payload() else {
            return Value::Null;
        };
        let Some(tag) = doc
            .as_ref()
            .and_then(|d| d.get("crag_release"))
            .and_then(Value::as_str)
        else {
            return Value::Null;
        };
        if !is_crag_payload_tag(tag) {
            return Value::Null;
        }
        let mut o = Map::new();
        o.insert("tag".into(), json!(tag));
        if let Some(l) = CRAG_PINNED_RELEASES
            .iter()
            .find(|e| e.tag == tag)
            .and_then(|e| e.label)
        {
            o.insert("label".into(), json!(l));
        }
        Value::Object(o)
    }

    /// `geminiReleasePin(projectRoot)`.
    pub fn gemini_release_pin(&self) -> Value {
        let Ok(doc) = self.release_payload() else {
            return Value::Null;
        };
        let Some(tag) = doc
            .as_ref()
            .and_then(|d| d.get("geminiDefaultLinuxAmd64"))
            .and_then(|g| g.get("tag"))
            .and_then(Value::as_str)
        else {
            return Value::Null;
        };
        let version = gemini_payload_version(tag);
        if version.is_empty() {
            return Value::Null;
        }
        json!({ "tag": tag, "version": version })
    }

    /// `hasCustomKernelOverride(projectRoot)`.
    fn has_custom_kernel_override(&self) -> bool {
        let k = trim(&self.kernel_bin);
        !k.is_empty()
            && crate::fsx::resolve(Path::new(&k))
                != crate::fsx::resolve(&self.root().join("bin").join("kin-kernel"))
    }

    /// `cachedPackageRoot(<root>/share/wrap-cli-releases, 'amd64')`.
    fn wrap_cached(&self) -> Result<Option<PathBuf>, CacheInvalid> {
        crate::package::cached_package_root_pub(
            &self.root().join("share/wrap-cli-releases"),
            "amd64",
        )
        .map_err(|_| CacheInvalid)
    }

    /// `wrapCliTemplateDir(projectRoot)` (`Err` = `kernel_cache_invalid`).
    pub fn wrap_cli_template_dir(&self) -> Result<PathBuf, CacheInvalid> {
        let env = trim(&self.wrap_cli_root);
        if !env.is_empty() {
            return Ok(PathBuf::from(env));
        }
        if let Some(c) = self.wrap_cached()? {
            if !is_file(&c.join("kin-kernel.bin")) || !is_file(&c.join("cli-node")) {
                return Err(CacheInvalid);
            }
            return Ok(c);
        }
        Ok(self.root().join("share").join("wrap-cli"))
    }

    /// `configuredKernelPath(projectRoot)`.
    fn configured_kernel_path(&self) -> Result<Option<PathBuf>, CacheInvalid> {
        if !self.has_custom_kernel_override() && trim(&self.wrap_cli_root).is_empty() {
            if let Some(c) = self.wrap_cached()? {
                if !is_file(&c.join("kin-kernel.bin")) {
                    return Err(CacheInvalid);
                }
                return Ok(Some(c.join("kin-kernel.bin")));
            }
        }
        let env = PathBuf::from(trim(&self.kernel_bin));
        if !self.kernel_bin.trim().is_empty() && is_file(&env) {
            return Ok(Some(env));
        }
        let bundled = self.root().join("bin").join("kin-kernel");
        Ok(is_file(&bundled).then_some(bundled))
    }

    /// `describeKernelPayload(projectRoot).path`.
    fn kernel_payload_path(&self, dir: &Path) -> Result<Option<PathBuf>, CacheInvalid> {
        if let Some(c) = self.configured_kernel_path()? {
            return Ok(Some(c));
        }
        for name in ["kin-kernel.bin", "kin-kernel"] {
            let p = dir.join(name);
            if is_file(&p) {
                return Ok(Some(p));
            }
        }
        Ok(None)
    }

    /// `selectedReleaseInfo(projectRoot, 'crag', root, arch)`.
    fn selected_release_info(&self, root: &Path, arch: &str) -> Map<String, Value> {
        let base = self.root().join("share/crag/kernels/v2");
        let Some(p) = json_file(&base.join(format!("current-{arch}.json")), 4096) else {
            return Map::new();
        };
        let pkg = p.get("package").and_then(Value::as_str).unwrap_or("");
        if base.join(pkg) != root {
            return Map::new();
        }
        let mut o = Map::new();
        let rel = p.get("release");
        for (k, v) in [
            ("tag", rel.and_then(|r| r.get("tag"))),
            ("version", rel.and_then(|r| r.get("version"))),
            ("updated_at", p.get("updated_at")),
            ("payload_tag", rel.and_then(|r| r.get("payload_tag"))),
        ] {
            if let Some(v) = v {
                o.insert(k.into(), v.clone());
            }
        }
        o
    }

    /// `describeKernelCatalog(projectRoot)` → `[cli-node, crag]`.
    pub fn describe(&self, digests: &DigestCache) -> Value {
        self.describe_for_slot(digests, None)
    }

    pub fn describe_for_slot(&self, digests: &DigestCache, vm: Option<&Value>) -> Value {
        let (arch, custom) = self.package.catalog_target(vm);
        self.describe_for_target(digests, &arch, custom)
    }

    pub fn describe_for_target(&self, digests: &DigestCache, arch: &str, custom: bool) -> Value {
        let mut opts = VerifyOpts::new(arch);
        if custom {
            opts.allow_unbundled_store = true;
            opts.shared_claude_store_root = self.package.store_for_arch(arch);
        }
        json!([
            self.describe_cli(),
            self.describe_crag(digests, arch, &opts)
        ])
    }

    fn describe_cli(&self) -> Value {
        let attempt = || -> Result<Value, CacheInvalid> {
            let root = self.wrap_cli_template_dir()?;
            let mut meta = json_file(&root.join("RELEASE.json"), 64 * 1024)
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            if !crate::js::truthy(meta.get("version")) {
                if let Some(sample) = json_file(&root.join("SAMPLE.json"), 64 * 1024) {
                    let tag = sample
                        .get("release_tag")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    meta = json!({
                        "version": if is_release_tag(tag) && tag.starts_with('v') && tag.trim() == tag { Value::String(tag[1..].to_string()) } else { Value::Null },
                        "updated_at": sample.get("captured_at").cloned().unwrap_or(Value::Null),
                    });
                }
            }
            let kernel = self.kernel_payload_path(&root)?;
            let ready = kernel.as_deref().is_some_and(elf_file) && elf_file(&root.join("cli-node"));
            Ok(public_product(
                "cli-node",
                ready,
                &meta,
                Some("cli_node_package_missing"),
            ))
        };
        attempt().unwrap_or_else(|_| {
            public_product("cli-node", false, &json!({}), Some("kernel_cache_invalid"))
        })
    }

    fn describe_crag(&self, digests: &DigestCache, arch: &str, opts: &VerifyOpts) -> Value {
        let root = match self.package.package_root(arch) {
            Ok(r) => r,
            Err(_) => {
                return public_product("crag", false, &json!({}), Some("kernel_cache_invalid"));
            }
        };
        let verified = match &root {
            Some(r) => verify_crag_v2_tree(r, opts, digests)
                .map(|v| v.manifest)
                .map_err(|e| e.code),
            None => Err("crag_v2_package_missing".to_string()),
        };
        let mut release = root
            .as_ref()
            .map(|r| self.selected_release_info(r, arch))
            .unwrap_or_default();
        if let (Ok(manifest), Some(r)) = (&verified, &root) {
            if !release.contains_key("payload_tag")
                || release
                    .get("payload_tag")
                    .is_some_and(|v| !crate::js::truthy(Some(v)))
            {
                let sha = fs::read(r.join("manifest.json"))
                    .map(|b| hex::encode(Sha256::digest(&b)))
                    .unwrap_or_default();
                let sv = manifest
                    .get("software_version")
                    .cloned()
                    .unwrap_or(Value::Null);
                if let Some(known) = CRAG_PINNED_RELEASES
                    .iter()
                    .find(|e| e.manifest_sha256 == sha)
                {
                    release.insert("version".into(), sv);
                    release.insert("payload_tag".into(), json!(known.tag));
                } else if let Ok(Some(doc)) = self.release_payload() {
                    let want = format!("share/crag/kernels/v2/{arch}/manifest.json");
                    let entry = doc.get("files").and_then(Value::as_array).and_then(|f| {
                        f.iter()
                            .find(|x| x.get("path").and_then(Value::as_str) == Some(want.as_str()))
                    });
                    let tag = doc
                        .get("crag_release")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if entry.and_then(|e| e.get("sha256")).and_then(Value::as_str)
                        == Some(sha.as_str())
                        && is_crag_payload_tag(tag)
                    {
                        release.insert("version".into(), sv);
                        release.insert("payload_tag".into(), json!(tag));
                    }
                }
            }
        }
        let mut meta = Map::new();
        if let Ok(m) = &verified {
            let v = m
                .get("software_version")
                .filter(|v| crate::js::truthy(Some(v)))
                .or_else(|| m.get("version"))
                .cloned()
                .unwrap_or(Value::Null);
            meta.insert("version".into(), v);
            if let Some(c) = m
                .get("capabilities")
                .and_then(Value::as_array)
                .filter(|c| !c.is_empty())
            {
                meta.insert("capabilities".into(), Value::Array(c.clone()));
            }
            if let Some(g) = m
                .get("kernel_generation")
                .filter(|g| crate::js::is_integer(g))
            {
                meta.insert("kernel_generation".into(), g.clone());
            }
        }
        for (k, v) in release {
            meta.insert(k, v);
        }
        let code = verified.as_ref().err().cloned();
        public_product(
            "crag",
            verified.is_ok(),
            &Value::Object(meta),
            code.as_deref(),
        )
    }
}

/// `elfFile(file)`: executable regular file with a Linux amd64 ELF64 LE header.
fn elf_file(file: &Path) -> bool {
    let Ok(st) = fs::symlink_metadata(file) else {
        return false;
    };
    if !st.is_file() || st.permissions().mode() & 0o111 == 0 {
        return false;
    }
    let Ok(b) = fs::read(file) else { return false };
    b.len() >= 64
        && b[..4] == [0x7f, 0x45, 0x4c, 0x46]
        && b[4] == 2
        && b[5] == 1
        && u16::from_le_bytes([b[18], b[19]]) == 62
}

/// `publicProduct(id, ready, meta, code)`.
pub fn public_product(id: &str, ready: bool, meta: &Value, code: Option<&str>) -> Value {
    let s = |k: &str| meta.get(k).and_then(Value::as_str);
    let mut o = Map::new();
    o.insert("id".into(), json!(id));
    o.insert(
        "name".into(),
        json!(if id == "crag" { "CRAG" } else { "cli-node" }),
    );
    o.insert("paid".into(), json!(id == "crag"));
    o.insert("ready".into(), json!(ready));
    o.insert(
        "version".into(),
        s("version")
            .filter(|v| v.encode_utf16().count() <= 80)
            .map(|v| json!(v))
            .unwrap_or(Value::Null),
    );
    if s("tag").is_some_and(is_release_tag) {
        o.insert("release_tag".into(), meta["tag"].clone());
    }
    let updated = s("updated_at")
        .filter(|v| vm2_core::jscompat_local::time::date_parse(v).is_some_and(f64::is_finite))
        .map(|v| json!(v))
        .unwrap_or(Value::Null);
    o.insert("updated_at".into(), updated);
    if id == "crag" {
        let opts: Vec<Value> = CRAG_PINNED_RELEASES
            .iter()
            .filter_map(|e| e.label.map(|l| json!({ "tag": e.tag, "label": l })))
            .collect();
        o.insert("release_options".into(), Value::Array(opts));
    }
    if s("payload_tag").is_some_and(is_crag_payload_tag) {
        o.insert("payload_tag".into(), meta["payload_tag"].clone());
    }
    if let Some(c) = meta
        .get("capabilities")
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
    {
        o.insert("capabilities".into(), Value::Array(c.clone()));
    }
    if let Some(g) = meta
        .get("kernel_generation")
        .filter(|g| crate::js::is_integer(g))
    {
        o.insert("kernel_generation".into(), g.clone());
    }
    if !ready {
        let code = code.unwrap_or("");
        o.insert("code".into(), json!(code));
        let error = if code == "kernel_cache_invalid" {
            "内核缓存选择无效，请重新拉取"
        } else if id == "crag" {
            "CRAG 签名加密包未就绪，请拉取正式授权包"
        } else {
            "cli-node 或 kin-kernel 未就绪，请重新拉取"
        };
        o.insert("error".into(), json!(error));
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mistyped pin only surfaces when an operator pulls the kernel in production.
    #[test]
    fn payload_crag_pin_matches_the_catalogue() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../deploy/payload.json");
        let payload: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let tag = payload["crag_release"].as_str().unwrap();
        let pin = CRAG_PINNED_RELEASES
            .iter()
            .find(|entry| entry.tag == tag)
            .unwrap_or_else(|| panic!("catalogue has no entry for {tag}"));
        let file = |key: &str, value: &str| {
            payload["files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|file| file[key] == value)
                .unwrap_or_else(|| panic!("payload.json has no file with {key} {value}"))
        };
        let tarball = file("asset", "crag-v2-licensed-amd64.tar.gz");
        assert_eq!(tarball["size"].as_u64(), Some(pin.size));
        assert_eq!(tarball["sha256"].as_str(), Some(pin.sha256));
        let manifest = file("path", "share/crag/kernels/v2/amd64/manifest.json");
        assert_eq!(manifest["sha256"].as_str(), Some(pin.manifest_sha256));
    }
}
