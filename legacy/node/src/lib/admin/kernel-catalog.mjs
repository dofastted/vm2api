import crypto from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { Readable, Transform, Writable } from 'node:stream'
import { pipeline } from 'node:stream/promises'
import { createGunzip } from 'node:zlib'
import { cragArchive, cragIssuerPin } from './artifact-grant.mjs'
import { CRAG_CLAUDE_DIR_RE, CRAG_CLAUDE_PATH_RE } from '../vm/slot-engine.mjs'
import {
  cragTargetArch,
  cragV2Arch,
  cragV2PackageRoot,
  describeKernelPayload,
  hasCustomKernelOverride,
  inspectLinuxAmd64Elf,
  missingCragPackageResult,
  verifyCragV2Tree,
  wrapCliTemplateDir,
  WRAP_KERNEL_BIN,
  wrapKernelWrapperScript,
} from '../vm/wrap-cli-runtime.mjs'
import { isReleaseTag } from './release.mjs'
import {
  getPurchasedArtifactBroker,
  listPurchasedArtifactReleases,
  openPurchasedArtifactStream,
} from './artifact-download.mjs'
import {
  CRAG_V2_RELEASE_ASSET,
  fetchKernelReleaseMetadata,
  geminiPayloadVersion,
  isCragPayloadTag,
  isGeminiPayloadTag,
  openKernelReleaseAsset,
  parseCragPayloadTag,
  selectCragV2Asset,
  selectKernelAsset,
  selectCliNodeAsset,
  MAX_KERNEL_DOWNLOAD_BYTES,
  MAX_CLI_NODE_DOWNLOAD_BYTES,
  MAX_CRAG_V2_DOWNLOAD_BYTES,
} from './release-kernel.mjs'

const MAX_ARCHIVE = MAX_CRAG_V2_DOWNLOAD_BYTES
const MAX_EXPANDED = 768 * 1024 * 1024
const MAX_MEMBERS = 64
const verificationCache = new Map()
const installingCaches = new Map()
const coded = (code, message) => Object.assign(new Error(message), { code })
const baseFor = (root, kernel) =>
  kernel === 'crag' ? path.join(root, 'share/crag/kernels/v2') : path.join(root, 'share/wrap-cli-releases')
const archFor = (projectRoot, kernel, runtimeOptions) =>
  kernel === 'crag' ? cragTargetArch(projectRoot, runtimeOptions) : 'amd64'
export const CRAG_PINNED_RELEASES = [
  {
    tag: 'payload-2026.12.24-crag-6.0.44',
    label: '6.0.44（推荐）修复 Opus 5.6 和 Sonnet 5.6 的系统提示与工具定义（需网关 v2.0.243 或更高，绑定 CC 2.1.354）',
    size: 175210140,
    manifestSha256: '7fa1d3d209255f4d694fe9a4aa0c2d61530fdf63c0e5f8436765c2ac21c6cc2c',
    sha256: 'b24216d137814bb763aa7cdd7d5cfd5bcd405198ee37b131464883f8328be3be',
  },
  {
    tag: 'payload-2026.12.22-crag-6.0.43',
    label: '6.0.43 模拟 macOS 时保留客户端工作目录和 memory 目录（需网关 v2.0.243 或更高，绑定 CC 2.1.354）',
    size: 174866490,
    manifestSha256: 'c4f58f7d31d3a4b41675022f402e8faea1b2dbe240176502cc7817b5a2fd3a0d',
    sha256: 'f661834307f91a7548ee21fbcbcd5ecd369790c9e4b4aa06aacdf473774ee92a',
  },
  {
    tag: 'payload-2026.12.22-crag-6.0.42',
    label: '6.0.42 对齐官方 Claude Code 2.1.354 线协议并新增 Opus 5.6 / Sonnet 5.6 模型支持（密钥零轮换）',
    size: 174818367,
    manifestSha256: '84235e4314f0ff6b852a5c2208c0cd2fd06f4538d3b6a66866fdfbe24de2b78f',
    sha256: '739531228cad5979baf1eef464530c102a79aebb7f234febff0ae21f98422323',
  },
  {
    tag: 'payload-2026.12.21-crag-6.0.41',
    label: '6.0.41 压缩分叉沿用父会话系统提示词和 1 小时缓存时长（绑定 CC 2.1.348，密钥零轮换）',
    size: 169108223,
    manifestSha256: 'fb4c0da4ae23d5d41140a7e389b3a8b25a2236bf540802736f16345ac08dd0ef',
    sha256: 'e800c2cf29e0be0913382daa8a5a4de818f721dd48c94f1df700b05ce39d8e98',
  },
  {
    tag: 'payload-2026.12.20-crag-6.0.40',
    label:
      '6.0.40 修复 SHM 零注入完整剥离原生 CC 提示词/环境并原样透传入站 system，恢复最简 official 与完整 official_full 三档兼容（绑定 CC 2.1.348，密钥零轮换）',
    size: 169132150,
    manifestSha256: 'e25f91c1e9780b2a7fe9891798bcd5bf53eb9f15e47fe447fc54b675db3e19a3',
    sha256: '0d1713690fd23a4e9fd023ceac97f8e2357f1537852f752c399319b79df1a38e',
  },
  {
    tag: 'payload-2026.12.19-crag-6.0.39',
    label: '6.0.39 绑定 CC 2.1.348、内置版本锚定 Repair-First 门禁与 vm2api 协议全对齐（crag#131），密钥零轮换',
    size: 169089093,
    manifestSha256: '85368a96ec373584706f92dd898e0ac6cd25592d74843a84f13f7448c5315197',
    sha256: 'b4f9573ce558b351375fcfe58f0d0af30f73b41c3a43f9625c9a4d318cfbb689',
  },
  {
    tag: 'payload-2026.12.19-crag-6.0.36',
    label: '6.0.36 自举 AOT SHM 内存全接管、16MiB Bulk Arena 与 SHM count_tokens 辅助契约对齐（crag#127），密钥零轮换',
    size: 205151325,
    manifestSha256: 'dbc935bc5860751c27f61535d26fca72ce9fd3ca1461bb3f6574787676b21931',
    sha256: '39f81745affccadd68d681e3cd04e2fbc5ba565a318b0f00805b9aa3849eaa7e',
  },
  {
    tag: 'payload-2026.12.19-crag-6.0.35',
    label: '6.0.35 同步 manifest caller_cwd 能力并对齐 # Memory 目录路径',
    size: 204594252,
    manifestSha256: '5f7f3adfc3ac59c397fca4a3aece84d40e55233a8bac4a15d7456655c38d791d',
    sha256: '5f12583319da4f11287836f2ea6f2d85168d3c2bc6b33965387bac5f7ee789b7',
  },
  {
    tag: 'payload-2026.12.18-crag-6.0.34',
    label: '6.0.34 macOS 槽位对 Claude Code 和遥测按 macOS 呈现，修复语言环境告警',
    size: 204591824,
    manifestSha256: '5d627c7f4bdae520bbdcd65e3cee118c99c2bcd9fadfc0108fd4380393c0fdc7',
    sha256: 'ff2c2a64d6166eacd11c9a4b81ae64075331b656b9114b037a7afd8ff3a4fa85',
  },
  {
    tag: 'payload-2026.12.18-crag-6.0.33',
    label: '6.0.33 保留记忆与槽位一致的环境信息，加强 Claude Code 环境隔离，支持不缓存请求',
    size: 204534772,
    manifestSha256: 'c7b59918717498d10ca7b107b0c37fd223133e068f308a163d9b8b9b4db07ba9',
    sha256: '82469721640508cfd05b06bc4fbe4a4df376efdc22bd0f9d3f6ec5a42c788249',
  },
  {
    tag: 'payload-2026.12.17-crag-6.0.32',
    label: '6.0.32 提示词时区和语言优先使用当前 VM 配置',
    size: 204488799,
    manifestSha256: 'f2dfe07ffa2f6b5a587fec9659ee009c0b46f0047d07dfdc97715d22367b0029',
    sha256: 'cd5ad217fb2d00029e1e6bfa80b6bf7d23cbd0b78c9b95ea5ccce6d962e652c5',
  },
  {
    tag: 'payload-2026.12.17-crag-6.0.31',
    label: '6.0.31 工作目录仅取自调用方，缺失的系统环境字段由当前槽位补齐',
    size: 204487071,
    manifestSha256: '753cd438c59dbf23372f6daa32bb3ebc5774d0cc801f36d925ddaa2c4e33cd09',
    sha256: '4d34986146fb3e9ebddfbc3032dafdf564493f1902110ff3f64a1e2aa5756bec',
  },
  {
    tag: 'payload-2026.12.17-crag-6.0.30',
    label: '6.0.30 CRAG 普通请求只使用调用方提供的工作目录和环境，避免注入 VM 环境与记忆路径',
    size: 204485881,
    manifestSha256: 'be627a14373acf4e2ce02ef3f37ede85308ba7ed8236d0860b1d5a4f5e525419',
    sha256: '1ae6955087a866f24299d0b70465c23546aecdc2430dd82ef0f42963d1fd4985',
  },
  {
    tag: 'payload-2026.12.17-crag-6.0.29',
    label:
      '6.0.29 伴生 PTY 遥测独立配置/OAuth 隔离、DSR 转义边界修复、冷启动遥测回执门控（12s）与空闲脏内存自动轮转守卫（crag#111），密钥零轮换',
    size: 204309855,
    manifestSha256: '1b1bdbdffdefb4482fe121d264ecb24c7f4f4ab1a855341123b1d21a3c15e1af',
    sha256: 'b1438b0b03bd2821fa06ec795b42126232f1c3477a30f5905c7a8a5a4d3960ae',
  },
  {
    tag: 'payload-2026.12.17-crag-6.0.28',
    label:
      '6.0.28 对齐 CC 2.1.337 1:1 线协议、上下文压缩与伴生 PTY 原生 TUI 遥测（crag#109，联动 #4377/#4378），密钥零轮换',
    size: 204283760,
    manifestSha256: 'b26cc5bff45309af9088ec7c856314d329e17217a6ef8a7d41574bc466ad9d10',
    sha256: 'f2c0efe1b08d9a0f6080b569b2036113c1ec4480ff4d75d4d029b5f342893532',
  },
  {
    tag: 'payload-2026.12.16-crag-6.0.27',
    label:
      '6.0.27 修复 # Environment 型号句带点版本号截断（#4153）与 count_tokens 剥离 tool-provenance beta（#4056，crag#108），密钥零轮换',
    size: 204074693,
    manifestSha256: '23adada8ffff388fad10cd059a808a1741311cf7d9867b5714916566c3bd7a0f',
    sha256: '90c95ad027778b19fd44a222540e13731cbb7feba5c6ecd6d92f755cca9f8e0f',
  },
  {
    tag: 'payload-2026.12.16-crag-6.0.26',
    label:
      '6.0.26 支持入站真实工作目录（pwd）透传到 # Environment，无 pwd 时回退 KVM 实际路径（crag#106，联动 #4327），密钥零轮换',
    size: 204072927,
    manifestSha256: 'dbb70a2ea576db44ba8c9bde233ed8e69a112966c1af0b8ab377fa1fcc1b953a',
    sha256: '79a159017b4879c33947fb18c17b515947836b290ba12a01b5e054b9d2fff850',
  },
  {
    tag: 'payload-2026.12.16-crag-6.0.25',
    label:
      '6.0.25 对齐 CC 2.1.337 出站线协议（[1m] 剥离与 context-1m 顺序、非 main 类路由、haiku-4-5 thinking、零工具与 sandy-plover，crag#105），密钥零轮换',
    size: 204057431,
    manifestSha256: '68781c331dc6921329beb003565a6827ec3961ec57205f56ca802c93aedb9e59',
    sha256: 'f7fc3f2bec74e8fb3f4e97de8a26b6e1e10079467657859a8006dcd3d9537767',
  },
  {
    tag: 'payload-2026.12.14-crag-6.0.24',
    label: '6.0.24 修复 messages.1 400（#3924）与 cc_prev_req 状态问题（crag#103），密钥零轮换',
    size: 204050447,
    manifestSha256: 'a3b21b1aeffc57d249ef750908721705e4022a2bb70e4e4110790d0d3adbbf25',
    sha256: 'e53161c62e9748df438c1a20394689698929186b93382fb7f29c198d158bdaca',
  },
  {
    tag: 'payload-2026.12.13-crag-6.0.23',
    label: '6.0.23 修复 count_tokens 因 tool-provenance 被拒返回 400，保留正常推理的 beta 顺序（crag#98 / #4056）',
    size: 204047981,
    manifestSha256: 'b91e4ace59b1e77f08d724157ef99a9f1bb67bfabb864689e95b79c06d9a325b',
    sha256: '9b9f001bf1b559867c45021156b4b16dbe06fe468e57af7203d375134c193386',
  },
  {
    tag: 'payload-2026.12.12-crag-6.0.22',
    label: '6.0.22 修复 Anthropic 长对话压缩后工具续接误报 409，保留真正断流时的重放保护（crag#96）',
    size: 204047372,
    manifestSha256: 'c36bab592975768b1d74073753ac6235fba2ac443f245d085e3971dd6fa908c2',
    sha256: 'a5f2b01226f987e5d956253ce1bcb277c6f14b21c967919efe1f35f14038ac51',
  },
  {
    tag: 'payload-2026.12.12-crag-6.0.21',
    label: '6.0.21 官方最简提示词下，短请求不再自动添加缓存断点，保留显式缓存和长前缀行为（crag#95），密钥零轮换',
    size: 204047980,
    manifestSha256: 'af144d75a193e2fff1e00d3d45d85817889299f7c6533885b00853ce1fb49859',
    sha256: 'd5ad167d50df0bb1a5408700fedef38993104825b139c55ddde01594e365f7d5',
  },
  {
    tag: 'payload-2026.12.11-crag-6.0.20',
    label:
      '6.0.20 支持 --resume 续接 diagnostics.previous_message_id 透传（crag#93）并修复 compaction/sideQuery 省略 tools 时残留 tool_reference 触发 400（crag#94 / #3880），密钥零轮换',
    size: 204042582,
    manifestSha256: '73b675f4bf7757ed67a0826868dbf5754d221061528992c272244aed3e1cda92',
    sha256: '55ed1456ecea6f9ef537b50848bc6a8d588b6cc8d7fb8ec175ba2ffa75a9b5a5',
  },
  {
    tag: 'payload-2026.12.11-crag-6.0.18',
    label:
      '6.0.18 锁定 CC 2.1.337 出站与遥测对齐基线（#89）并修复 auth-service 回环 X-Real-IP 限流（#90），继承独立 KVM 客体实时 SSOT，密钥零轮换',
    size: 204038253,
    manifestSha256: 'e55bc843d6a824caf9bbafba0901db4bc11e15ef8fa760691064bed34f59368b',
    sha256: '8d0eb8bc8d987ff3b4a259316f533302070a01695fe867a03831b82ce5418046',
  },
  {
    tag: 'payload-2026.12.10-crag-6.0.17',
    label:
      '6.0.17 独立 KVM 客体实时采集真实 OS/Kernel/Distro/Hostname 作为 SSOT（消除 ubuntu/6.1.0-31-amd64/apt 伪造并免疫陈旧 credentials machineProfile），暴露 env_projection 遥测状态，密钥零轮换',
    size: 204040764,
    manifestSha256: 'b47750568ced7fb39d45f1d6b21dafd74db69f2bc346e1ec5bddd6852f298eb5',
    sha256: '2e562ab0724281289bd6e55925702aafb352ad7cb9bc02570d53e6498b45f237',
  },
  {
    tag: 'payload-2026.12.10-crag-6.0.16',
    label:
      '6.0.16 默认 caller 模式下 0 工具轮次出站 tools: []（不再注入 14 个未声明 CC 内置工具），配合直传扁平工具契约消除 0 工具越界调用，含 2.1.337 CLI 1:1 全流量重建，密钥零轮换',
    size: 204051410,
    manifestSha256: '25d51a10ce2a397a5290354aca9d5f97c044ebe8399c9e29848c875076ca518e',
    sha256: '72abf9c95523623d740db3b91bd8973a3375cc1d6906d1ea8d472e0ec5dc190f',
  },
  {
    tag: 'payload-2026.12.10-crag-6.0.15',
    label:
      '6.0.15 隔离调用方工具契约（有自定义工具时不再强拼未声明 CC 内置工具，根治 rawName="Bash" 契约越界），含 2.1.337 CLI 1:1 全流量重建，密钥零轮换',
    size: 204052409,
    manifestSha256: 'af6b2551bd55a93ac58d0f19bf6cdde1f27c6bc21825ffdcbf8a5e55b88102b2',
    sha256: 'cb84cb6a4f67058f6d97704dec8e2084f636107121b19f4c72bd84ba97280f42',
  },
  {
    tag: 'payload-2026.12.10-crag-6.0.14',
    label:
      '6.0.14 修复结构化输出请求将 output_config.format 误注入 messages[1].output_config 触发上游 400（#3810），含 2.1.337 CLI 1:1 全流量重建，密钥零轮换',
    size: 204052799,
    manifestSha256: '0719c41d8e6f93efba6c3b8c2fba3199b3090bb21c3955efbe94957e7886cc9b',
    sha256: 'edc56fa6e9f3aabfb5dfac6794ba7ba104deadf9c0e905cf2722ae3ff82f32e0',
  },
  {
    tag: 'payload-2026.12.10-crag-6.0.13',
    label:
      '6.0.13 修复 Bun SEA 遥测 env.node_version 残留 v24.3.0 与 X-Stainless-Runtime-Version (v26.12.1) 不一致 + 裸 ephemeral cache_control 继承 1h 纵深防护，含 2.1.337 CLI 1:1 全流量重建，密钥零轮换',
    size: 204050029,
    manifestSha256: 'e0351a1627780dad8cddacb16b89d1ba616077c05b9be94164fd87ecd74eb0e5',
    sha256: 'c20f92058229b2b4971ebc256324b2308349a21338464030dd89b1ac729072d1',
  },
  {
    tag: 'payload-2026.12.10-crag-6.0.12',
    label:
      '6.0.12（历史）修复 Claude 4.x messages[1] per-turn-control 400 + 修复超长首条 user prompt 致 first_user_prefix 撑爆 128 KiB SHM RequestHead 并隔离 DataTxWriterActor 协议错误，含全流量 2.1.337 CLI 流式 1:1 重建，密钥零轮换',
    size: 204016268,
    manifestSha256: '4f7eaf6d79af5643f7c785f779a02dd83894623ac15af8253b26062e8f33adae',
    sha256: '291e41aeded8c9c6b641c9286efb17aad35360272e52d147b16ac7b76e215cfd',
  },
  {
    tag: 'payload-2026.12.08-crag-6.0.7',
    label:
      '6.0.7（历史）补齐 CC 2.1.337 全链路对齐（Config 1/2 提示词分段与锁、Haiku 4.5 11-beta、结构化输出/Compaction/Advisor/Subagent 透传与零双重前缀），密钥零轮换',
    size: 203419742,
    manifestSha256: '5f26e23d000c60325020b11f464f29a8ad1417f7de909909a91973263b48ad9f',
    sha256: 'f305926b177d2bcbf9126c64a29077caf0a60a3757faa1a7408315933b40ea64',
  },
  {
    tag: 'payload-2026.12.07-crag-6.0.6',
    label: '6.0.6（历史）内置 Claude Code 2.1.337、三层动态 protocol-spec 热重载与 x-claude-1p-* 线序对齐，密钥零轮换',
    size: 203360673,
    manifestSha256: '293038cd3a1d49fcb96c7cb1c620ad18146c45ed02670707b292dc4ecbdcf937',
    sha256: 'aa419e79131eabc706c0fd9795dc46e7b12c890ff50c97534a3513c1b7b4cd16',
  },
  {
    tag: 'payload-2026.12.06-crag-6.0.5',
    label:
      '6.0.5（历史）修复全模型中段 role:system 误提升篡改 system 致缓存止步 ~27.2K、修复 Haiku 4.5/5m 超 4 断点误裁 system[2] 静态前缀、修复 total_tokens 递减重复注入 sys[3] 与中段消息误抓 Environment，密钥零轮换',
    size: 166601955,
    manifestSha256: 'd31b106b2410247e58a0b7ac9ed3db655a6714ed9af0223173e8e1e5aff678fc',
    sha256: '639dd54a2f1f5a0475b8df6e3ded3adee48396aa3ab04f2e18da5a36b917c6b5',
  },
  {
    tag: 'payload-2026.12.06-crag-6.0.4',
    label:
      '6.0.4（历史）移除 V6 工具名 mcp__crag__ 强行改名恢复与 V5/vm2api 透传对齐，修复 ToolSearch tool_reference 与第三方工具双重前缀 400，密钥零轮换',
    size: 166615933,
    manifestSha256: 'c47300d978d892699bd9749485c9ca631d1691e6093702320a5486226223d523',
    sha256: '74be07a55b18b6248e409d15c54817a4bbf5ba0b6142076910bc11ce10ae940b',
  },
  {
    tag: 'payload-2026.12.06-crag-6.0.3',
    label:
      '6.0.3（历史）对齐 vm2api 调度器契约（503 slot_busy 过载回退、effective_max_builders 动态并发、轮转 recovering:true 200 健康态、流式三条件租约与零依赖脱敏观测），密钥零轮换',
    size: 166622910,
    manifestSha256: '5d11c801eb30eeb6caa7fa25f3f2fbc94298cbbfe11e555dc39269701bc642a8',
    sha256: '66e14aff5a40f12425620e2c7e7543c76cff35972fab71d677b91de0adf5bf07',
  },
  {
    tag: 'payload-2026.12.05-crag-6.0.2',
    label:
      '6.0.2（历史）修复 KVM 遥测审计日志 EACCES、新增内存遥测运行态与 /internal/v1/telemetry/log 可观测性、修复 opt-out 解析与 SIGTERM 关闭竞态，密钥零轮换',
    size: 166415385,
    manifestSha256: '80aa102a8020e5dc12a85a27d447537f54eec59355e73b4f022cd23b40133090',
    sha256: '2e3c8a799ab728373a6e527385a4c69489c5092566ab7c3297a4a5fdcdc93884',
  },
  {
    tag: 'payload-2026.12.05-crag-6.0.1',
    label:
      '6.0.1（历史）修复 V6 单 CC set_model 非流式校验探针导致 4.x 模型未加载完整官方系统提示词的问题，补防缓存污染与 agent_session 对齐，密钥零轮换',
    size: 166394349,
    manifestSha256: '50b93e474e789dfac877defeea7b6aa7b34bb8dab9a453f097558965ade7bf2b',
    sha256: '35d2baa5730fae6c3dd8a42242092db5373475f87c3c863a33e28e40d53257f2',
  },
  {
    tag: 'payload-2026.12.05-crag-6.0.0',
    label:
      '6.0.0（历史）V6 单 CC 进程 SHM 架构、按模型族真实 2.1.321 采样、版本封顶降级对齐与 KVM UserNS 沙箱修复，密钥零轮换',
    size: 166400194,
    manifestSha256: '82c262bd35524f21fb00871a94e488f7b3ae57f20d353e21af1e7a675cd61245',
    sha256: '8111e115a373e759c1d8869431f39783a80f952eccbbae8922ba7fc7538cc160',
  },
  {
    tag: 'payload-2026.12.05-crag-5.0.8',
    label: '5.0.8（历史）保留共享内存传输，修复系统指导重复注入，保留调用方上下文与缓存边界，密钥零轮换',
    size: 167003719,
    manifestSha256: '980efbc381d72a30cd3900963e4fab60e7a637f226e3a9f790e97e28fe1938fc',
    sha256: '26cbda164ea8a2269fc35ef5701bc51796b89a1f767dcd3cdf197047938aa2c7',
  },
  {
    tag: 'payload-2026.12.04-crag-5.0.7',
    label:
      '5.0.7（历史）保真 2.1.321 # Harness 前导换行、修复关行为指引时 environment 断点丢失、超 4 断点优先保护 global 前缀与 5m 去 global scope（wire/Mode B SSOT），密钥零轮换',
    size: 166996682,
    manifestSha256: 'cf9e842503e152173fff589865eb55bc235b506f51a26d070ee4149b1fd4f67b',
    sha256: '58537fd7ffb31aad4bb2745fdb495f3a6b98a45a031a5f1186be24c10ce67bb6',
  },
  {
    tag: 'payload-2026.12.04-crag-5.0.6',
    label: '5.0.6（历史）修复 Beta 门控与 count_tokens 一致性，保留 5.0.5 构建基线，密钥零轮换',
    size: 167000088,
    manifestSha256: 'cee888c4ce9895c7feb6f8a1a53b6c60ba284f8d83c171e8f01744c1f9734dfd',
    sha256: '7f7015421da515d64158fbb34d767d8b5ccdda2e2df308ab62da44ba1ee885ac',
  },
  {
    tag: 'payload-2026.12.02-crag-5.0.3',
    label:
      '5.0.3（历史）加固三平台槽位环境防宿主穿透、子进程 SHELL & LC_ALL 可用性回退、Mode A 大包流式对齐与 manifest 能力声明，密钥零轮换',
    size: 166905386,
    manifestSha256: 'e9869cb12215f0e8c570110ff014f619673ba526e7f8672a7354d011d89a8c29',
    sha256: '65e7686811b0600c1ebff61a7ffcd650cef1f89d082187ac56c4f4e16844be8b',
  },
  {
    tag: 'payload-2026.12.02-crag-5.0.2',
    label:
      '5.0.2（历史）合入零注入动态计费头（5.0.1）、三平台槽位机器画像、3 类内核泄漏隔离与 /internal/v1/slot/reset，密钥零轮换',
    size: 166854868,
    manifestSha256: '94a551052b112567286fadb78213a4c9ad86dbb5a63669b2c63c138ca46d2a20',
    sha256: '0fc6b7ab1dfef5094afb9341d96f50d0d799e9425270fac27c373ae37bc3dd0b',
  },
  {
    tag: 'payload-2026.12.01-crag-5.0.1',
    label: '5.0.1（历史）bug fix',
    size: 166709243,
    manifestSha256: '26a35d0619124281a1c852c9e09c4a0971da4bf178703da9ffdfa40491d03a5f',
    sha256: 'd70d6965320d4d790061454f6af0cb99277f12ff608f4992f187146ab8cb759c',
  },
  {
    tag: 'payload-2026.12.01-crag-5.0.0',
    label:
      '5.0.0（历史）授权字段 AAD 绑定与兼容桥（签发端默认 legacy，存量授权继续有效）、定向 VMP、fat LTO，密钥零轮换',
    size: 166711241,
    manifestSha256: 'fa4bb2be3991efb0f7d4a0bcc38aa63a6747d745832f4f73fcb21bd9e102f285',
    sha256: '0834b9bad7abc991385ed268a600dacaabfbb5b66a0ee2da6f8d185d37316632',
  },
  {
    tag: 'payload-2026.11.30-crag-4.0.5',
    label: '4.0.5（历史）修复 Mode B 零注入缺失 billing header prompt_version=、对齐 cli/human 入口与 PromptSpec SSOT',
    size: 169916088,
    manifestSha256: '48da0b148da0605d444b431fff97e1f1bfa9c39a545c5fe36eb5ba7aa1ce2667',
    sha256: 'fed4fb5d741506eafff6e11ef2dac3fbaa03b1df2ced322ebf61ac251ee76763',
  },
  {
    tag: 'payload-2026.11.30-crag-4.0.4',
    label: '4.0.4（历史）内嵌 2.1.321 协议规范 SSOT（Mode B 零注入缺失 billing header prompt_version=）',
    size: 170015568,
    manifestSha256: '322d7b63cf6be816784b5937a6c9d2730c7927d4d7be156c63d43ccba1918a67',
    sha256: '8d8671687ac2ef442e13dc5a79a382e7a6acddef94472975ff6228b0ef802445',
  },
  {
    tag: 'payload-2026.11.30-crag-4.0.3',
    label: '4.0.3（历史）修复 Mode B 缺失 safeguards 及 15+ 请求体 Beta 推导并保留调用方 anthropic-beta',
    size: 169907349,
    manifestSha256: 'aa3d9fcb1a852d6c0331ad3414101d4e9f2b835bc1674e494349b75f3faf8dde',
    sha256: '8a882eebcf84ca0a1c1b0b8b8000acc4ee9aed54f16e83b08198ec854737d4dd',
  },
  {
    tag: 'payload-2026.11.30-crag-4.0.2',
    label: '4.0.2（历史）默认 native_multisession 与 KVM 沙箱加固（Mode B 缺 safeguards 等请求体 Beta 推导）',
    size: 169904599,
    manifestSha256: '4c3c84480621f77b0592eab3511602c61a152eed27af39154c79c3fdc5c5c481',
    sha256: '6b9527c48362e43bc84fb720ea3a8327d249dafa58111dcf9d54779b5bf29fa8',
  },
  {
    tag: 'payload-2026.11.30-crag-4.0.1',
    label: '4.0.1（历史）修复 crag-debian13 KVM `/run` noexec 下原生资产回退至可执行 `work_dir`',
    size: 169747934,
    manifestSha256: '90f10cd63537fc33587de57d9c436496f50df8ab20b7427f9d439eab876300c7',
    sha256: '3a194c5c9755b7a0c08ce3b2e7c67a505eba82038cbdaf784e4940cf4afa17fa',
  },
  {
    tag: 'payload-2026.11.30-crag-4.0.0',
    label: '4.0.0（历史）V5.1 native_shm 双平面接管（KVM 缺 noexec 资产目录回退）',
    size: 169859835,
    manifestSha256: '4cd3395f31a65066b437221d40e12f2a725a721c6849565132e27bd9e7c070c2',
    sha256: '9d9f63cdd545099cf7f605c21888cdf91f7606581cc6d1c6d0bc495c0169c66a',
  },
  {
    tag: 'payload-2026.11.28-crag-3.1.31',
    label: '3.1.31（历史·V4 Headless Bridge）收口 wire.rs Beta SSOT、门控 diagnostics 注入并移除重复 runtime beta 推导',
    size: 168956657,
    manifestSha256: '270fcd28e6e61e597d5425f861c4c7dcda532b7991c31fabcf35ffb552c81cd0',
    sha256: '58ef8c34d2a8d13451ad221113b7eb17288dfa3600f6fd740e41601c843c51a9',
  },
  {
    tag: 'payload-2026.11.28-crag-3.1.30',
    label: '3.1.30（历史）缺 diagnostics 门控与模板 scope/extra_betas 防护',
    size: 168939626,
    manifestSha256: '129dde38496b20ea8d9d8582551a0138ffaa02bba3f751e9c4de360388bbd33c',
    sha256: '46d3fced7991064275770f9143475e6d5c28d449e7579e5698c463b84a15c1bd',
  },
  {
    tag: 'payload-2026.11.28-crag-3.1.29',
    label: '3.1.29（历史）缺 3.1.30–3.1.31 顶层缓存/Haiku 5.5/count_tokens 与 beta SSOT 修复',
    size: 168929186,
    manifestSha256: 'b035d4e6824c3c15f53be8d58bed3b37192ef1fe44bcd2f5e6f9a9af72fc24a5',
    sha256: '2c780520df6f3301e267cc1d521167964c0d96371847b738c37f18068e61371e',
  },
  {
    tag: 'payload-2026.11.28-crag-3.1.27',
    label: '3.1.27（历史·含 409/inline-tools 缺陷）统一 PromptSpec v1',
    size: 168930962,
    manifestSha256: '6b8ad1e85df367c37f22cfc7661a67e51d8ccba72a21408d64efef8e02162c2e',
    sha256: '31d94d341061789bdda7f34f115cf35037b913c43b55c8df65ae1f7061388ecb',
  },
  {
    tag: 'payload-2026.11.28-crag-3.1.26',
    label: '3.1.26（历史·含 409/inline-tools 缺陷）原生 V4 Headless Bridge',
    size: 168863735,
    manifestSha256: 'e8a6cd7e0481622c48c03fb50ab039f9d3ccd87a5c5534770570a4f5181959b9',
    sha256: 'cad5fe5ebb7c35d7c8eec54265d346c7faad7a09358c859cd3d4d8fe4bed14e5',
  },
  {
    tag: 'payload-2026.11.27-crag-3.1.25',
    label: '3.1.25 修复空串 crag_prompt replace 静默回退官方提示词',
    size: 171332562,
    manifestSha256: '7d95b8f9228ce3248536193c995cd8ca6f39ad3742fdcf08681fb9202e26b09f',
    sha256: '005a664e9358a78d94b216d7648d099ddfa7ddebc14f725e41ce248edffd121f',
  },
  {
    tag: 'payload-2026.11.27-crag-3.1.24',
    label: '3.1.24 修复工具续接拒答后追问死锁 409',
    size: 171335019,
    manifestSha256: 'c6dc588ef37a575673258bafa1db7d2ef8901daccd991890fc58bb7bf8fb601a',
    sha256: 'f6342c577784159a89352c0aab8fb4ea86f0cc55a024c59904c530dbdbcad934',
  },
  {
    tag: 'payload-2026.11.26-crag-3.1.23',
    label: '3.1.23 Advisor 用量 iterations 透传与输入归一化',
    size: 171335938,
    manifestSha256: '52ec5b674d8df1da42c81d823b75f37245ee43e327018e99d5a5f4b514737daf',
    sha256: '701a1d9e3799fd34729941c6b942c47d365da629c2a465fe72045eeacc16da00',
  },
  {
    tag: 'payload-2026.11.26-crag-3.1.22',
    label: '3.1.22 Advisor 工具多余 input_schema 归一化透传',
    size: 171330504,
    manifestSha256: 'af6d6808a500f48d0138d71606e59fc38697c2762e708ba21b6306d669fc3c82',
    sha256: '2f1bfef54f50902cce8ca62c6ae0a986017e2e28d8ca7cf430e9e006982237cc',
  },
  {
    tag: 'payload-2026.11.26-crag-3.1.21',
    label: '3.1.21 原生遥测真实上传观测与验证',
    size: 171328602,
    manifestSha256: '5fb232bcaeb15bb2025afd6efcd0cb0c8ae7b3cc5caac9e2b063e008f30816d3',
    sha256: '288d4120768c984fc01df90303da27d8755898046db9954c4312e8fa0e6dc469',
  },
  {
    tag: 'payload-2026.11.25-crag-3.1.20',
    label: '3.1.20 转录文件回收、401续跑重试与 OAuth 用量转发',
    size: 171286019,
    manifestSha256: 'b34b3574bd4e2232c28706d56d5c1ff7524a65df630c10b3a4f16746ffd5e09b',
    sha256: '8b0d2bd3d9a3944f9f4532f1f2b260003f2337380a6d35420a5e670be2fe8aa6',
  },
  {
    tag: 'payload-2026.11.25-crag-3.1.18',
    label: '3.1.18 中断工具续接冷却恢复与审查结果透传',
    size: 171194028,
    manifestSha256: 'b45291ebb3d336b1c66e2a1338a056f877dd6423bedcb02dc8b2717608fbb569',
    sha256: '007837bfaf155c9e5897dfddc7d4e29d5a993689c3cfc7faec595f78edfd7c8b',
  },
  {
    tag: 'payload-2026.11.24-crag-3.1.17',
    label: '3.1.17 Auto Mode 审查结果透传修复',
    size: 171083280,
    manifestSha256: '1dfcbc08d475cbc6872e03b207389be01d6207366e3f27530cb97586f6a66ed8',
    sha256: '207fb45bf6799a91b39957f2cb42e00b61e9457b7804d30d321cc9fece84b1ab',
  },
  {
    tag: 'payload-2026.11.23-crag-3.1.14',
    label: '3.1.14 MCP 续接恢复修复',
    size: 171094224,
    manifestSha256: 'a7a053d0b2eb54472000cba576b7364042b838a9c75f65605d5529b8634afe1b',
    sha256: 'd0b52089efd324fe23f6189b6863a763b6b1ac4f47250561819cdbc4ad6189c8',
  },
  {
    tag: 'payload-2026.11.21-crag-3.1.12',
    label: '3.1.12 Datadog 遥测修复',
    size: 171069832,
    manifestSha256: 'f5c00bd6fdafd23a9ef01ba0c449177da630235121b1f96eef2dc3abb74ef670',
    sha256: '222a323858fe60f4092f10ebbef391db86e9cbb14212199578303a33e9ce1eba',
  },
  {
    tag: 'payload-2026.11.21-crag-3.1.11',
    label: '3.1.11 MCP 等待与恢复',
    size: 171061071,
    manifestSha256: '433bf13fe6cd188af60e152d3a60971372cfabb11168e46641c23870269f0279',
    sha256: 'ad1cdc6483f71e5c47eb0fa7abb2d1486e19ee705640d6be5139566d1a1db602',
  },
  {
    tag: 'payload-2026.11.20-crag-3.1.10',
    label: '3.1.10 遥测修复',
    size: 171058868,
    manifestSha256: '1e78af225e07e2b4adf0ba6074f32c313b725f5a15ae7156735622bf5ecbd71b',
    sha256: 'faafd0011dbfd8d4d136eaf3056b57520d5e00777f37bd2d864edc81b4c49026',
  },
  {
    tag: 'payload-2026.11.20-crag-3.1.9',
    label: '3.1.9 子代理槽位调度',
    size: 170999424,
    manifestSha256: 'aa67bb6214d3931a73cfbcfcdb8327d510cacb7ed8a83c006464a41563fa6c2c',
    sha256: '68fe21ab5f1f19cb3482749a63a37d71328eaad967ede3ccff03337a54291614',
  },
  {
    tag: 'payload-2026.11.20-crag-3.1.8',
    label: '3.1.8 账号变更续接恢复',
    size: 170992580,
    manifestSha256: '8efbbf765967631a5c5d1f1c809f34264c1acd945b08db61d0aecbbf9ca93822',
    sha256: '890b7d5bbfbac5ad4d1c01a70df0f549ce2e739d3a5f2d52c2954a8ba95e7c87',
  },
  {
    tag: 'payload-2026.11.19-crag-3.1.7',
    label: '3.1.7 固定 CLI 入口',
    size: 171009876,
    manifestSha256: '2bd7ce44f2dcabc6f0b08a4561966f5c5e17a8ae3b8c3e91c635b509c1573ec7',
    sha256: '9a2866473b0a8be9cd64be6f00dab41aa8e2b8310ab0899613cdfdd99cf34911',
  },
  {
    tag: 'payload-2026.11.18-crag-3.1.6',
    label: '3.1.6 原生遥测控制',
    size: 170991467,
    manifestSha256: 'f1e687b7d256afee53438a4ce35c75b08851c57460065fbf20995cda36fe5aac',
    sha256: '6846f67eb52c12d35514ec7d51a77b4ab9526368a2d4f1c701ca2517374ace92',
  },
  {
    tag: 'payload-2026.11.18-crag-3.1.5',
    label: '3.1.5 标准版',
    size: 170849999,
    manifestSha256: '62a1ba1a006d011e07fc62fa1e1ee4950cd498d6be8ec3cc19358025c08471ec',
    sha256: '931f1eb0e0dc5cce9b0cd80f68fd818772d5db9b710e66c204b75a003daeb1b5',
  },
  {
    tag: 'payload-2026.11.17-crag-3.1.4',
    label: '3.1.4 标准版',
    size: 170833337,
    manifestSha256: '67224bbec4d1db42b7c446b22a674702d41d2ed0aaf61f26ab60764a5085a235',
    sha256: '295e40ba1b1830c0e8b58540d96633b1aa6f2c52f6a437c09e6c976d9f21238c',
  },
  {
    tag: 'payload-2026.11.17-crag-3.1.3',
    label: '3.1.3 Compact 修复版',
    size: 170786978,
    manifestSha256: 'b96330de47eac3e6977f419db9387ffa2346a4c394af09b680025f5d2d2691ad',
    sha256: '49d87f716494d5ef8eeac8e579c88ac2a5d6971cf30341df50e4ae6a4526e6a6',
  },
  {
    tag: 'payload-2026.11.16-crag-3.1.3',
    label: '3.1.3（原发行）',
    size: 170914192,
    manifestSha256: '6c9273c7629d3f017c361df1000766b89e10eabd3e18db41aae66060bd3316d2',
    sha256: '2643dd84b8dd641645aff692983f2825d043264590844d520aefe293150c08b9',
  },
  {
    tag: 'payload-2026.11.16-crag-3.1.2',
    label: '3.1.2',
    size: 170881721,
    manifestSha256: 'e5c65d050b322f907518943ad6340330a51e0b7f2aa97c459fab49a10c120067',
    sha256: '74e9ba52f18a52126fe61a3d95a89fe854972387459aed1def83bf3714cba8c3',
  },
  {
    tag: 'payload-2026.11.16-crag-3.1.2-legacy',
    size: 170897634,
    manifestSha256: 'c38f0dece88c0ada665c544f0c16d4295784e7b230de316ea6297532b4abca61',
    sha256: '29035f48824ff83d1e9fbfb84a9236e245938387c7f39d4ff9c4ffff7d9a770b',
  },
  {
    tag: 'payload-2026.11.16-crag-3.1.1',
    size: 170863146,
    manifestSha256: '3c6ee46a9eea024273f2377bd8fa544230899c690c2bc46ff7dd205bcf12fa1d',
    sha256: '9ed1a4fe2931d44c946aef5288dfc3665f877451b73f0fc55338dc93f135f720',
  },
  {
    tag: 'payload-2026.11.16-crag-3.1.0',
    size: 170903030,
    manifestSha256: '9e406141c6fb796c7f47faefc6b603b6f386fe0cb4eff31e1dc4f69021fd75e5',
    sha256: '009678bf98c1c1d1707105ca19a37a9b05a2859bc4582fd1f16fd0b245f16e25',
  },
  {
    tag: 'payload-2026.11.16-crag-3.0.9',
    size: 169637207,
    manifestSha256: '2fa0fa5ec860563855659a9209bdb686ba04e37b267ba57f4890494fd898ed73',
    sha256: 'dab028d2041dc29ac07a6afc6d1d12e73dd33f1417b22a56dbe19a94ac2cc0cd',
  },
  {
    tag: 'payload-2026.11.16-crag-3.0.9-legacy',
    size: 169718051,
    manifestSha256: '9c608280cfbfb38463f44a5a0125edd84279bd469d18607d9a07bce2e2960ef8',
    sha256: '95b320100f188ac868a9b8d801c1795ddea03b4fcdb7a311cb53c7912739bd18',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.8',
    size: 169316226,
    manifestSha256: 'ba6582b37790ab2ffca20c366c08318c4c909df6e7470699b8d81aa403b6cea2',
    sha256: 'a5a386056dff5852e2902d809301aa1cdd4003a3067721d97db9abb1bcf0f079',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.8-legacy',
    size: 169274806,
    manifestSha256: '1893360f958668f1940c86081a0e7a7b72be67704a5c287d94bfc3dd550b91aa',
    sha256: 'c5cb88603a0c5eb73f3b9a9c2de5cdaa204d6a9935fabbaa45aa9805ec8f8b13',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.7',
    size: 169204324,
    manifestSha256: 'c3e56d9e31e446963501e8ed5a9dde09a93879907c8914e6f6c0a84e4f4967be',
    sha256: '609de350d1f60f53d9b5505766cdea60e6059d8cc2bb0693cde8baac18deccb5',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.7-legacy',
    size: 169150379,
    manifestSha256: '0c2e6f6e7033386da8896ae0e46c78ff2001b3cc0a24da8001f9de3043b6a18c',
    sha256: '6836caf31d718b838419c126605bbc53e8761cd26922f1278b0eafdd8fb3fb53',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.6',
    size: 168091665,
    manifestSha256: '6caedda497d59914ca1c341854c94bde8c53991f81a8ad5e12903b891cb59a4e',
    sha256: '9ea3a73c38ad72ef15c702990131ca8aa4907616f8bfbb349c537c0c7e5845c6',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.6-legacy',
    size: 167962811,
    manifestSha256: 'a88e9315f05fe8315d107a070ffc0494b0fcf9e66adea09e29e35c8be50fb028',
    sha256: 'ca21ae8863ba94c7e99226d369ab7ee92056a5c04a07d16aa0a551828b41a785',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.5',
    size: 168090914,
    manifestSha256: 'ec9b706591e9e147059e1be5f689f6ae59ee1e630f97fef07169f53133fba917',
    sha256: '428b07b65586480473b3f5ebf1fe0a6c3c1444d1a45c611faad40737d22b818a',
  },
  {
    tag: 'payload-2026.11.15-crag-3.0.5-legacy',
    size: 167961689,
    manifestSha256: '3677550ac1a2f24ee44e52a004b2092a7ed36e22c2d0e41e38c326e304f4dd34',
    sha256: '547347000e8597a05bb3917a966b4f4c5bfcc5a9cc0a408565ffccc6077d35f0',
  },
]

/**
 * Multiple installers may share a cache; publication waits until all reservations are released.
 */
export function reserveKernelInstallCache(projectRoot, kernel) {
  const key = path.resolve(baseFor(projectRoot, kernel))
  const holders = installingCaches.get(key) || new Set()
  const token = Symbol(key)
  holders.add(token)
  installingCaches.set(key, holders)
  return () => {
    if (holders.delete(token) && holders.size === 0) installingCaches.delete(key)
  }
}

function ensureKernelCacheNotInstalling(base) {
  if (installingCaches.has(path.resolve(base))) throw coded('kernel_pull_busy', '正在重装内核，安装包缓存未更改')
}

function acquireKernelCacheLock(projectRoot, kernel) {
  const base = baseFor(projectRoot, kernel)
  ensureKernelCacheNotInstalling(base)
  const lock = path.join(base, '.pull-lock')
  try {
    fs.mkdirSync(base, { recursive: true })
    fs.mkdirSync(lock, { mode: 0o700 })
    return lock
  } catch (error) {
    throw coded(
      error.code === 'EEXIST' ? 'kernel_pull_busy' : 'kernel_cache_unwritable',
      '内核缓存忙或不可写，请稍后重试',
    )
  }
}

function jsonFile(file, max = 64 * 1024) {
  const st = fs.lstatSync(file)
  if (!st.isFile() || st.size > max) throw coded('kernel_metadata_invalid', '内核元数据无效')
  return JSON.parse(fs.readFileSync(file, 'utf8'))
}
function fingerprint(root) {
  const rows = []
  function visit(file, rel = '') {
    if (rows.length >= MAX_MEMBERS) throw coded('crag_v2_archive_invalid', 'CRAG 包文件过多')
    const st = fs.lstatSync(file, { bigint: true })
    if (st.isSymbolicLink() || (!st.isDirectory() && !st.isFile()))
      throw coded('crag_v2_symlink', 'CRAG 包不能包含链接或特殊文件')
    rows.push([rel, st.dev, st.ino, st.mode, st.size, st.mtimeNs, st.ctimeNs].map(String))
    if (st.isDirectory()) for (const name of fs.readdirSync(file).sort()) visit(path.join(file, name), `${rel}/${name}`)
  }
  visit(root)
  return JSON.stringify(rows)
}
function verifiedPackage(root, arch = cragV2Arch(), extraVerifyOpts = null) {
  const allowUnbundled = extraVerifyOpts?.allowUnbundledStore === true
  const storeRoot = allowUnbundled ? String(extraVerifyOpts?.sharedClaudeStoreRoot || '') : ''
  const key = `${root}\0${arch}\0${allowUnbundled ? '1' : '0'}\0${storeRoot}`
  try {
    const before = fingerprint(root)
    const cached = verificationCache.get(key)
    // The external Claude store is outside the package fingerprint.
    if (!allowUnbundled && cached?.fingerprint === before) return cached.result
    verificationCache.delete(key)
    const result = verifyCragV2Tree(root, {
      arch,
      ...(allowUnbundled ? { allowUnbundledStore: true, sharedClaudeStoreRoot: storeRoot } : {}),
    })
    if (result.ok && fingerprint(root) === before) {
      verificationCache.set(key, { fingerprint: before, result })
      if (verificationCache.size > 8) verificationCache.delete(verificationCache.keys().next().value)
      return result
    }
    return result.ok ? { ok: false, code: 'crag_v2_package_changed' } : result
  } catch {
    verificationCache.delete(key)
    return { ok: false, code: 'crag_v2_package_missing' }
  }
}
function elfFile(file) {
  const st = fs.lstatSync(file)
  if (!st.isFile() || !(st.mode & 0o111)) return false
  const fd = fs.openSync(file, 'r')
  try {
    const header = Buffer.alloc(64)
    return fs.readSync(fd, header, 0, 64, 0) === 64 && inspectLinuxAmd64Elf(header).ok
  } finally {
    fs.closeSync(fd)
  }
}
function releaseInfo(root) {
  try {
    return jsonFile(path.join(root, 'RELEASE.json'))
  } catch {
    return {}
  }
}
function publicProduct(id, ready, meta = {}, code) {
  const version = typeof meta.version === 'string' && meta.version.length <= 80 ? meta.version : null
  const updated =
    typeof meta.updated_at === 'string' && Number.isFinite(Date.parse(meta.updated_at)) ? meta.updated_at : null
  return {
    id,
    name: id === 'crag' ? 'CRAG' : 'cli-node',
    paid: id === 'crag',
    ready,
    version,
    ...(isReleaseTag(meta.tag) ? { release_tag: meta.tag } : {}),
    updated_at: updated,
    ...(id === 'crag'
      ? { release_options: CRAG_PINNED_RELEASES.filter(({ label }) => label).map(({ tag, label }) => ({ tag, label })) }
      : {}),
    ...(isCragPayloadTag(meta.payload_tag) ? { payload_tag: meta.payload_tag } : {}),
    ...(Array.isArray(meta.capabilities) && meta.capabilities.length ? { capabilities: [...meta.capabilities] } : {}),
    ...(Number.isInteger(meta.kernel_generation) ? { kernel_generation: meta.kernel_generation } : {}),
    ...(!ready
      ? {
          code,
          error:
            code === 'kernel_cache_invalid'
              ? '内核缓存选择无效，请重新拉取'
              : id === 'crag'
                ? 'CRAG 签名加密包未就绪，请拉取正式授权包'
                : 'cli-node 或 kin-kernel 未就绪，请重新拉取',
        }
      : {}),
  }
}

function selectedReleaseInfo(projectRoot, kernel, root, arch = archFor(projectRoot, kernel)) {
  try {
    const base = baseFor(projectRoot, kernel)
    const pointer = jsonFile(path.join(base, `current-${arch}.json`), 4096)
    if (path.join(base, pointer.package) !== root) return {}
    return {
      tag: pointer.release?.tag,
      version: pointer.release?.version,
      updated_at: pointer.updated_at,
      payload_tag: pointer.release?.payload_tag,
    }
  } catch {
    return {}
  }
}

export function describeKernelCatalog(projectRoot, runtimeOptions) {
  let cli
  try {
    const root = wrapCliTemplateDir(projectRoot)
    let meta = releaseInfo(root)
    if (!meta.version) {
      try {
        const sample = jsonFile(path.join(root, 'SAMPLE.json'))
        meta = {
          version: /^v\d+\.\d+\.\d+$/.test(sample.release_tag) ? sample.release_tag.slice(1) : null,
          updated_at: sample.captured_at,
        }
      } catch {}
    }
    const ready = elfFile(describeKernelPayload(projectRoot).path) && elfFile(path.join(root, 'cli-node'))
    cli = publicProduct('cli-node', ready, meta, 'cli_node_package_missing')
  } catch (error) {
    cli = publicProduct(
      'cli-node',
      false,
      {},
      error.code === 'kernel_cache_invalid' ? error.code : 'cli_node_package_missing',
    )
  }
  let crag
  try {
    const cragArch = runtimeOptions?.slotArch ?? archFor(projectRoot, 'crag', runtimeOptions)
    if (!['amd64', 'arm64'].includes(cragArch)) throw coded('crag_v2_arch_mismatch', '不支持此 CRAG 架构')
    const root = cragV2PackageRoot(projectRoot, cragArch)
    const verified = root
      ? verifiedPackage(root, cragArch, runtimeOptions)
      : missingCragPackageResult(projectRoot, cragArch)
    const release = root ? selectedReleaseInfo(projectRoot, 'crag', root, cragArch) : {}
    if (verified.ok && !release.payload_tag) {
      const manifestSha256 = crypto
        .createHash('sha256')
        .update(fs.readFileSync(path.join(root, 'manifest.json')))
        .digest('hex')
      const known = CRAG_PINNED_RELEASES.find((entry) => entry.manifestSha256 === manifestSha256)
      if (known) {
        Object.assign(release, { version: verified.manifest.software_version, payload_tag: known.tag })
      } else {
        const doc = releasePayload(projectRoot)
        const manifestEntry = Array.isArray(doc?.files)
          ? doc.files.find((item) => item?.path === `share/crag/kernels/v2/${cragArch}/manifest.json`)
          : null
        if (manifestEntry?.sha256 === manifestSha256 && isCragPayloadTag(doc?.crag_release)) {
          Object.assign(release, { version: verified.manifest.software_version, payload_tag: doc.crag_release })
        }
      }
    }
    crag = publicProduct(
      'crag',
      verified.ok,
      {
        ...(verified.ok
          ? {
              version: verified.manifest.software_version || verified.manifest.version,
              ...(Array.isArray(verified.manifest.capabilities) && verified.manifest.capabilities.length
                ? { capabilities: verified.manifest.capabilities }
                : {}),
              ...(Number.isInteger(verified.manifest.kernel_generation)
                ? { kernel_generation: verified.manifest.kernel_generation }
                : {}),
            }
          : {}),
        ...release,
      },
      verified.code,
    )
  } catch (error) {
    crag = publicProduct(
      'crag',
      false,
      {},
      error.code === 'kernel_cache_invalid' ? error.code : 'crag_v2_package_missing',
    )
  }
  return [cli, crag]
}

function limitBytes(max, code, expected = 0, sha256 = '') {
  let size = 0
  const hash = sha256 && crypto.createHash('sha256')
  return new Transform({
    transform(chunk, encoding, done) {
      size += chunk.length
      if (size > max) return done(coded(code, '内核下载或解压大小超限'))
      if (hash) hash.update(chunk)
      done(null, chunk)
    },
    flush(done) {
      if (expected && size !== expected) return done(coded('kernel_size_mismatch', '内核下载大小不匹配'))
      if (hash && hash.digest('hex') !== sha256) return done(coded('crag_v2_digest_mismatch', 'CRAG 发行包摘要不匹配'))
      done()
    },
  })
}
function responseBody(response, max, code) {
  const declared = Number(response.headers.get('content-length'))
  if (declared > max) throw coded(code, '内核下载大小超限')
  if (!response.body) throw coded('kernel_download_failed', '内核下载为空')
  return Readable.fromWeb(response.body)
}
async function downloadFile(asset, dest, max, fetchImpl) {
  const response = await openKernelReleaseAsset(asset.url, fetchImpl, asset.asset)
  await pipeline(
    responseBody(response, max, 'kernel_too_large'),
    limitBytes(max, 'kernel_too_large'),
    fs.createWriteStream(dest, { flags: 'wx', mode: 0o755 }),
  )
  if (asset.size && fs.statSync(dest).size !== asset.size) throw coded('kernel_size_mismatch', '内核下载大小不匹配')
  if (!elfFile(dest)) throw coded('kernel_not_elf', '内核不是 Linux amd64 ELF')
}

const CRAG_TAR_BASE_FILES = new Set([
  'manifest.json',
  'crag-v2',
  'crag-v2.payload.enc',
  'crag-license-public.pem',
  'kernel.json.example',
  'unpack-note.md',
  'LICENSES.txt',
  'LICENSE.txt',
])

const CRAG_TAR_CLAUDE_FILES = new Set(['claude', 'LICENSE.md', 'THIRD_PARTY_NOTICES.txt'])

// Parse the bounded ustar stream ourselves. No external extractor ever sees an
// unchecked name, link, extension record, device, duplicate, or numeric size.
export class PackageTar extends Writable {
  constructor(root, asset = CRAG_V2_RELEASE_ASSET) {
    super()
    this.wrapper = asset.slice(0, -'.tar.gz'.length)
    this.root = root
    this.header = Buffer.alloc(512)
    this.used = 0
    this.remaining = 0
    this.padding = 0
    this.fd = null
    this.names = new Set()
    this.zeros = 0
    this.total = 0
    this.layout = null
    this.claudeDir = null
  }
  number(header, start, length) {
    const value = header
      .subarray(start, start + length)
      .toString('ascii')
      .replace(/\0.*$/, '')
      .trim()
    if (!/^[0-7]+$/.test(value)) throw coded('crag_v2_archive_invalid', 'CRAG tar 数值无效')
    const parsed = Number.parseInt(value, 8)
    if (!Number.isSafeInteger(parsed)) throw coded('crag_v2_archive_invalid', 'CRAG tar 数值超限')
    return parsed
  }
  begin() {
    const h = this.header
    if (h.every((byte) => byte === 0)) {
      this.zeros++
      return
    }
    if (this.zeros) throw coded('crag_v2_archive_invalid', 'CRAG tar 结束标记无效')
    const checksum = this.number(h, 148, 8)
    let sum = 0
    for (let i = 0; i < 512; i++) sum += i >= 148 && i < 156 ? 32 : h[i]
    if (sum !== checksum) throw coded('crag_v2_archive_invalid', 'CRAG tar 校验失败')
    const field = (start, size) =>
      h
        .subarray(start, start + size)
        .toString('utf8')
        .replace(/\0.*$/, '')
    if (!['ustar', 'ustar '].includes(field(257, 6)) && !h.subarray(257, 263).every((byte) => byte === 0))
      throw coded('crag_v2_archive_invalid', 'CRAG tar 格式无效')
    const prefix = field(345, 155)
    let name = `${prefix ? `${prefix}/` : ''}${field(0, 100)}`
    if (name.startsWith('./')) name = name.slice(2)
    const type = h[156]
    const directory = type === 53
    if (directory && name.endsWith('/')) name = name.slice(0, -1)
    if (directory && name === '') name = '.'
    if ((type !== 0 && type !== 48 && !directory) || field(157, 100))
      throw coded('crag_v2_archive_invalid', 'CRAG tar 不允许链接、扩展或特殊文件')
    if (
      name !== '.' &&
      (!/^[A-Za-z0-9_.\/-]+$/.test(name) ||
        name.startsWith('/') ||
        name.split('/').some((part) => !part || part === '.' || part === '..'))
    )
      throw coded('crag_v2_archive_invalid', 'CRAG tar 路径不安全')
    if (name === '.' && !directory) throw coded('crag_v2_archive_invalid', 'CRAG tar 根路径无效')
    const wrapper = this.wrapper
    if (name !== '.') {
      const wrapped = name === wrapper || name.startsWith(`${wrapper}/`)
      const layout = wrapped ? 'wrapped' : 'bare'
      if (this.layout && this.layout !== layout)
        throw coded('crag_v2_archive_invalid', 'CRAG tar 不能混用不同发行根目录')
      this.layout = layout
      if (name === wrapper) {
        if (!directory) throw coded('crag_v2_archive_invalid', 'CRAG 发行根必须是目录')
        name = '.'
      } else if (wrapped) name = name.slice(wrapper.length + 1)
    }
    let allowed = false
    if (directory) {
      if (name === '.') {
        allowed = true
      } else if (CRAG_CLAUDE_DIR_RE.test(name)) {
        if (this.claudeDir && this.claudeDir !== name) {
          throw coded('crag_v2_archive_invalid', 'CRAG tar 不能包含多个官方 Claude 版本目录')
        }
        this.claudeDir = name
        allowed = true
      }
    } else if (CRAG_TAR_BASE_FILES.has(name)) {
      allowed = true
    } else {
      const parts = name.split('/')
      if (parts.length === 2 && CRAG_CLAUDE_DIR_RE.test(parts[0]) && CRAG_TAR_CLAUDE_FILES.has(parts[1])) {
        if (this.claudeDir && this.claudeDir !== parts[0]) {
          throw coded('crag_v2_archive_invalid', 'CRAG tar 不能包含多个官方 Claude 版本目录')
        }
        this.claudeDir = parts[0]
        allowed = true
      }
    }
    if (!allowed) throw coded('crag_v2_archive_invalid', 'CRAG tar 包含非官方发行成员')
    if (this.names.has(name) || this.names.size >= MAX_MEMBERS)
      throw coded('crag_v2_archive_invalid', 'CRAG tar 成员重复或过多')
    this.names.add(name)
    const size = this.number(h, 124, 12)
    const mode = this.number(h, 100, 8)
    const memberLimit = CRAG_CLAUDE_PATH_RE.test(name)
      ? MAX_ARCHIVE
      : name === 'crag-v2.payload.enc'
        ? 128 * 1024 * 1024
        : name === 'crag-v2'
          ? 32 * 1024 * 1024
          : 1024 * 1024
    if ((directory && size) || size > memberLimit || mode & 0o7000)
      throw coded('crag_v2_archive_invalid', 'CRAG tar 成员大小或权限无效')
    this.total += size
    if (this.total > MAX_EXPANDED) throw coded('crag_v2_archive_invalid', 'CRAG tar 解压大小超限')
    const target = path.join(this.root, name)
    if (directory) fs.mkdirSync(target, { recursive: true, mode: 0o755 })
    else {
      fs.mkdirSync(path.dirname(target), { recursive: true, mode: 0o755 })
      this.fd = fs.openSync(target, 'wx', mode & 0o111 ? 0o755 : 0o644)
    }
    this.remaining = size
    this.padding = (512 - (size % 512)) % 512
    if (!size && this.fd !== null) {
      fs.closeSync(this.fd)
      this.fd = null
    }
  }
  _write(chunk, encoding, done) {
    try {
      let offset = 0
      while (offset < chunk.length) {
        if (this.remaining) {
          const count = Math.min(this.remaining, chunk.length - offset)
          let written = 0
          while (written < count) written += fs.writeSync(this.fd, chunk, offset + written, count - written)
          offset += count
          this.remaining -= count
          if (!this.remaining) {
            fs.closeSync(this.fd)
            this.fd = null
          }
        } else if (this.padding) {
          const count = Math.min(this.padding, chunk.length - offset)
          offset += count
          this.padding -= count
        } else {
          const count = Math.min(512 - this.used, chunk.length - offset)
          chunk.copy(this.header, this.used, offset, offset + count)
          offset += count
          this.used += count
          if (this.used === 512) {
            this.used = 0
            this.begin()
          }
        }
      }
      done()
    } catch (error) {
      done(error)
    }
  }
  _final(done) {
    done(
      this.remaining || this.padding || this.used || this.zeros < 2
        ? coded('crag_v2_archive_invalid', 'CRAG tar 下载不完整')
        : null,
    )
  }
  _destroy(error, done) {
    if (this.fd !== null) {
      fs.closeSync(this.fd)
      this.fd = null
    }
    done(error)
  }
}
export function extractCragArchive(stage, asset) {
  return [limitBytes(MAX_EXPANDED, 'crag_v2_archive_invalid'), new PackageTar(stage, asset)]
}

function makeReadonly(root) {
  for (const entry of fs.readdirSync(root, { withFileTypes: true })) {
    const file = path.join(root, entry.name)
    if (entry.isDirectory()) makeReadonly(file)
    else fs.chmodSync(file, fs.statSync(file).mode & 0o111 ? 0o555 : 0o444)
  }
  fs.chmodSync(root, 0o555)
}
function removeStaged(root) {
  if (!root || !fs.existsSync(root)) return
  fs.chmodSync(root, 0o755)
  for (const entry of fs.readdirSync(root, { withFileTypes: true }))
    if (entry.isDirectory()) removeStaged(path.join(root, entry.name))
  fs.rmSync(root, { recursive: true, force: true })
}
// The cache keeps one package per release
// (payload_tag for CRAG, tag for cli-node), up to MAX_CACHED_RELEASES, so slots can
// be installed with different versions side by side. `current-<arch>.json` still
// names the one package installs and materialization read; selectKernelRelease
// repoints it to an already cached package without downloading again.
const MAX_CACHED_RELEASES = 6
const releaseKey = (release) => release?.payload_tag || release?.tag || ''
const packageName = (arch) => new RegExp(`^packages/${arch}-[a-f0-9-]{36}$`)
function readPointer(base, arch) {
  try {
    const value = jsonFile(path.join(base, `current-${arch}.json`), 4096)
    return packageName(arch).test(value?.package) ? value : null
  } catch {
    return null
  }
}
// Infer a release for a package directory written before the index existed.
function inferRelease(base, kernel, relative) {
  const root = path.join(base, relative)
  try {
    if (kernel === 'crag') {
      const sha = crypto
        .createHash('sha256')
        .update(fs.readFileSync(path.join(root, 'manifest.json')))
        .digest('hex')
      const known = CRAG_PINNED_RELEASES.find((entry) => entry.manifestSha256 === sha)
      if (!known) return null
      const parsed = parseCragPayloadTag(known.tag)
      return {
        ...(parsed ? { tag: `v${parsed.baseVersion}`, version: parsed.baseVersion } : {}),
        asset: CRAG_V2_RELEASE_ASSET,
        payload_tag: known.tag,
      }
    }
    const meta = jsonFile(path.join(root, 'RELEASE.json'))
    const { updated_at, ...release } = meta
    return release.tag ? release : null
  } catch {
    return null
  }
}
/** Cached releases, newest first. Entries whose package directory vanished are dropped. */
function cachedReleases(base, kernel, arch) {
  const index = path.join(base, `releases-${arch}.json`)
  let rows = null
  try {
    const value = jsonFile(index, 64 * 1024)
    if (Array.isArray(value?.releases)) rows = value.releases
  } catch {}
  if (!rows) {
    rows = []
    const pointer = readPointer(base, arch)
    if (pointer)
      rows.push({
        package: pointer.package,
        release: pointer.release || {},
        updated_at: pointer.updated_at,
      })
    try {
      for (const entry of fs.readdirSync(path.join(base, 'packages'), {
        withFileTypes: true,
      })) {
        const relative = `packages/${entry.name}`
        if (!entry.isDirectory() || !packageName(arch).test(relative) || relative === pointer?.package) continue
        const release = inferRelease(base, kernel, relative)
        if (release) {
          const updated_at = fs.statSync(path.join(base, relative)).mtime.toISOString()
          rows.push({ package: relative, release, updated_at })
        }
      }
    } catch {}
  }
  const seen = new Set()
  return rows
    .filter((row) => packageName(arch).test(row?.package) && fs.existsSync(path.join(base, row.package)))
    .sort((a, b) => String(b.updated_at || '').localeCompare(String(a.updated_at || '')))
    .filter((row) => {
      const key = releaseKey(row.release) || row.package
      if (seen.has(key)) return false
      seen.add(key)
      return true
    })
}
function writeReleaseIndex(base, arch, rows) {
  const file = path.join(base, `releases-${arch}.json`)
  const tmp = `${file}.${crypto.randomUUID()}.tmp`
  try {
    fs.writeFileSync(tmp, JSON.stringify({ releases: rows }), {
      flag: 'wx',
      mode: 0o644,
    })
    fs.renameSync(tmp, file)
  } catch {
    fs.rmSync(tmp, { force: true })
  }
}
// Post-commit cleanup: index the new package, keep one package per release up to
// MAX_CACHED_RELEASES (never evicting the current one), remove unindexed packages.
// It can never turn success into an error.
function prunePackages(base, kernel, arch, current, added) {
  try {
    const rows = cachedReleases(base, kernel, arch).filter((row) => row.package !== added.package)
    const addedKey = releaseKey(added.release)
    let keep = [added, ...rows.filter((row) => !addedKey || releaseKey(row.release) !== addedKey)]
    while (keep.length > MAX_CACHED_RELEASES) {
      const victim = keep.findLastIndex((row) => row.package !== current)
      if (victim < 0) break
      keep.splice(victim, 1)
    }
    writeReleaseIndex(base, arch, keep)
    const kept = new Set([current, ...keep.map((row) => row.package)])
    for (const entry of fs.readdirSync(path.join(base, 'packages'), {
      withFileTypes: true,
    })) {
      const relative = `packages/${entry.name}`
      if (!entry.isDirectory() || !packageName(arch).test(relative)) continue
      if (!kept.has(relative)) removeStaged(path.join(base, relative))
    }
  } catch {}
}

/** Releases held in the local cache, newest first, with the one installs currently use marked. */
export function listKernelReleases(projectRoot, kernel, runtimeOptions) {
  if (!['cli-node', 'crag'].includes(kernel))
    return {
      ok: false,
      code: 'kernel_invalid',
      error: '请选择 cli-node 或 CRAG',
    }
  const base = baseFor(projectRoot, kernel)
  const arch = archFor(projectRoot, kernel, runtimeOptions)
  const current = readPointer(base, arch)?.package
  return {
    ok: true,
    releases: cachedReleases(base, kernel, arch).map((row) => ({
      ...(isReleaseTag(row.release?.tag) ? { tag: row.release.tag } : {}),
      ...(typeof row.release?.version === 'string' ? { version: row.release.version } : {}),
      ...(row.release?.payload_tag ? { payload_tag: row.release.payload_tag } : {}),
      updated_at: row.updated_at || null,
      current: row.package === current,
    })),
  }
}

/** Repoint the install selection at an already cached release (payload_tag or tag). No download. */
export function selectKernelRelease(projectRoot, { kernel, tag } = {}, runtimeOptions) {
  if (!['cli-node', 'crag'].includes(kernel))
    return {
      ok: false,
      code: 'kernel_invalid',
      error: '请选择 cli-node 或 CRAG',
    }
  if (typeof tag !== 'string' || !tag || tag.length > 120)
    return {
      ok: false,
      code: 'kernel_tag_invalid',
      error: '请指定要切换的版本',
    }
  let lock, pointerTemp
  try {
    if (String(process.env[kernel === 'crag' ? 'KIN_CRAG_V2_ROOT' : 'KIN_WRAP_CLI_ROOT'] || '').trim())
      throw coded('kernel_override_active', '已配置显式内核路径，请先移除覆盖配置再切换')
    const base = baseFor(projectRoot, kernel)
    const arch = archFor(projectRoot, kernel, runtimeOptions)
    lock = acquireKernelCacheLock(projectRoot, kernel)
    const rows = cachedReleases(base, kernel, arch)
    const row = rows.find((entry) => entry.release?.payload_tag === tag || entry.release?.tag === tag)
    if (!row) throw coded('kernel_release_not_cached', `本机缓存里没有 ${tag}，请先拉取`)
    if (kernel === 'crag' && !verifiedPackage(path.join(base, row.package), arch).ok)
      throw coded('crag_v2_package_changed', 'CRAG 缓存包校验失败，请重新拉取')
    ensureKernelCacheNotInstalling(base)
    const pointer = path.join(base, `current-${arch}.json`)
    const updated_at = new Date().toISOString()
    pointerTemp = `${pointer}.${crypto.randomUUID()}.tmp`
    fs.writeFileSync(
      pointerTemp,
      JSON.stringify({
        package: row.package,
        release: row.release,
        updated_at,
      }),
      {
        flag: 'wx',
        mode: 0o644,
      },
    )
    fs.renameSync(pointerTemp, pointer)
    pointerTemp = null
    // Persist the inferred index so later pulls never mistake cached releases for strays.
    writeReleaseIndex(base, arch, rows)
    return {
      ok: true,
      kernel: publicProduct(kernel, true, { ...row.release, updated_at }),
      release: row.release,
    }
  } catch (error) {
    const code =
      typeof error.code === 'string' && /^[a-z][a-z0-9_]+$/.test(error.code) ? error.code : 'kernel_select_failed'
    return { ok: false, code, error: error.message || '切换内核版本失败' }
  } finally {
    if (pointerTemp) fs.rmSync(pointerTemp, { force: true })
    if (lock) {
      try {
        fs.rmdirSync(lock)
      } catch {}
    }
  }
}

function pinnedAuthority(projectRoot, arch) {
  const override = String(process.env.KIN_CRAG_V2_ROOT || '').trim()
  const factory = override || path.join(baseFor(projectRoot, 'crag'), arch)
  if (verifiedPackage(factory, arch).ok) {
    const key = crypto
      .createPublicKey(fs.readFileSync(path.join(factory, 'crag-license-public.pem')))
      .export({ format: 'der', type: 'spki' })
    return (pem) => key.equals(crypto.createPublicKey(pem).export({ format: 'der', type: 'spki' }))
  }
  const sha256 = cragIssuerPin(releasePayload(projectRoot), arch)
  if (typeof sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(sha256)) {
    throw coded('crag_v2_authority_missing', '缺少可信 CRAG 发行公钥')
  }
  return (pem) => crypto.createHash('sha256').update(pem).digest('hex') === sha256
}

function releasePayload(projectRoot) {
  try {
    return jsonFile(path.join(projectRoot, 'deploy/payload.json'))
  } catch (error) {
    if (error.code === 'ENOENT') return null
    throw error
  }
}

// The deployed release pins one CRAG payload. `pullKernelRelease` already
// resolves it when `latest` is false; expose only the tag and its label so the
// panel can offer that exact version instead of whatever GitHub published last.
export function cragReleasePin(projectRoot) {
  let tag
  try {
    tag = releasePayload(projectRoot)?.crag_release
  } catch {
    return null
  }
  if (!isCragPayloadTag(tag)) return null
  const pinned = CRAG_PINNED_RELEASES.find((entry) => entry.tag === tag)
  return { tag, ...(pinned?.label ? { label: pinned.label } : {}) }
}

// Historical descriptors can name a downloadable Gemini release. Local-only
// descriptors carry just a public key pin and expose no release target.
export function geminiReleasePin(projectRoot) {
  let tag
  try {
    tag = releasePayload(projectRoot)?.geminiDefaultLinuxAmd64?.tag
  } catch {
    return null
  }
  if (!isGeminiPayloadTag(tag)) return null
  const version = geminiPayloadVersion(tag)
  return version ? { tag, version } : { tag }
}

export async function pullKernelRelease(
  projectRoot,
  { kernel, tag = '', latest = false, source = 'github' } = {},
  { fetchImpl = globalThis.fetch, cragSubscription = null, brokerUrl = null, ...runtimeOptions } = {},
) {
  if (!['cli-node', 'crag'].includes(kernel))
    return { ok: false, code: 'kernel_invalid', error: '请选择 cli-node 或 CRAG' }
  const normalizedSource = source || 'github'
  if (!['github', 'cf_r2'].includes(normalizedSource) || (normalizedSource === 'cf_r2' && kernel !== 'crag')) {
    return { ok: false, code: 'kernel_source_invalid', error: '不支持的内核下载渠道' }
  }
  let stage, published, lock, pointerTemp
  try {
    const targetArch = archFor(projectRoot, kernel, runtimeOptions)
    if (!['amd64', 'arm64'].includes(targetArch)) throw coded('crag_v2_arch_mismatch', '不支持此 CRAG 架构')
    const cragAsset = cragArchive(targetArch)
    let payload = null
    let specs = null
    let r2Release = null
    let r2Broker = null
    if (kernel === 'crag' && normalizedSource === 'cf_r2') {
      r2Broker = await getPurchasedArtifactBroker(projectRoot, 'crag', {
        arch: `linux-${targetArch}`,
        subscription: cragSubscription,
        fetchImpl,
        brokerUrl,
      })
      const catalog = await listPurchasedArtifactReleases(projectRoot, 'crag', {
        broker: r2Broker,
        fetchImpl,
      })
      const requested = String(tag || '').trim()
      const configured = !latest ? String(releasePayload(projectRoot)?.crag_release || '').trim() : ''
      const target = requested || configured
      if (target) {
        const cleanVersion = target.replace(/^v/, '')
        r2Release = catalog.releases.find((item) => item.tag === target || item.version === cleanVersion) || null
      } else {
        r2Release = catalog.releases[0] || null
      }
      if (!r2Release) {
        throw coded(
          'crag_r2_release_not_found',
          `CF R2 仓库未收录对应 CRAG 版本${target ? ` (${target})` : ''}，请切换 GitHub 渠道或选择已同步版本`,
        )
      }
      const parsedR2 = parseCragPayloadTag(r2Release.tag)
      if (!parsedR2) {
        throw coded('crag_r2_release_not_found', `CF R2 仓库标签格式无效 (${r2Release.tag})`)
      }
      const tarInfo = r2Release.assets[cragAsset]
      specs = [
        {
          ok: true,
          tag: `v${parsedR2.baseVersion}`,
          version: parsedR2.baseVersion,
          asset: cragAsset,
          size: tarInfo.size,
          sha256: tarInfo.sha256,
        },
      ]
      payload = {
        tag_name: `v${parsedR2.baseVersion}`,
        payload_tag: r2Release.tag,
        assets: [
          {
            name: cragAsset,
            size: tarInfo.size,
            digest: `sha256:${tarInfo.sha256}`,
          },
        ],
      }
    } else {
      payload = await fetchKernelReleaseMetadata({
        tag,
        kernel,
        cragAsset,
        cragReleaseTag: kernel === 'crag' && !latest ? releasePayload(projectRoot)?.crag_release || '' : '',
        fetchImpl,
      })
      specs =
        kernel === 'cli-node'
          ? [selectKernelAsset(payload), selectCliNodeAsset(payload)]
          : [selectCragV2Asset(payload, cragAsset)]
      for (const spec of specs) {
        if (!spec.ok) return spec
        if (payload.assets.filter((asset) => asset?.name === spec.asset).length !== 1)
          throw coded('kernel_asset_duplicate', 'Release 内核附件重复')
      }
    }
    if (
      String(process.env[kernel === 'crag' ? 'KIN_CRAG_V2_ROOT' : 'KIN_WRAP_CLI_ROOT'] || '').trim() ||
      (kernel === 'cli-node' && hasCustomKernelOverride(projectRoot))
    )
      throw coded('kernel_override_active', '已配置显式内核路径，请先移除覆盖配置再拉取')
    const pinned = kernel === 'crag' ? pinnedAuthority(projectRoot, targetArch) : null
    const base = baseFor(projectRoot, kernel)
    lock = acquireKernelCacheLock(projectRoot, kernel)
    const packages = path.join(base, 'packages')
    fs.mkdirSync(packages, { recursive: true })
    if (fs.lstatSync(packages).isSymbolicLink()) throw coded('kernel_cache_invalid', '内核缓存不能是链接')
    stage = fs.mkdtempSync(path.join(packages, '.stage-'))
    const release = {
      tag: payload.tag_name,
      version: specs[0].version,
      asset: kernel === 'crag' ? cragAsset : 'kin-kernel,cli-node',
      ...(payload.payload_tag ? { payload_tag: payload.payload_tag } : {}),
      ...(kernel === 'crag' ? { source: normalizedSource } : {}),
    }
    const metadata = { ...release, updated_at: new Date().toISOString() }
    if (kernel === 'cli-node') {
      await downloadFile(specs[0], path.join(stage, WRAP_KERNEL_BIN), MAX_KERNEL_DOWNLOAD_BYTES, fetchImpl)
      await downloadFile(specs[1], path.join(stage, 'cli-node'), MAX_CLI_NODE_DOWNLOAD_BYTES, fetchImpl)
      fs.writeFileSync(path.join(stage, 'kin-kernel'), wrapKernelWrapperScript(), { mode: 0o755, flag: 'wx' })
      fs.writeFileSync(path.join(stage, 'RELEASE.json'), JSON.stringify(metadata), { flag: 'wx' })
    } else {
      const descriptor = releasePayload(projectRoot)
      const pin = CRAG_PINNED_RELEASES.find((entry) => targetArch === 'amd64' && entry.tag === release.payload_tag)
      const files =
        release.payload_tag && descriptor?.crag_release === release.payload_tag ? descriptor.files || [] : []
      const filePin = (name) => {
        const matches = files.filter((file) => file.path === name)
        if (matches.length > 1 || (matches.length && !/^[a-f0-9]{64}$/.test(matches[0].sha256)))
          throw coded('crag_v2_digest_mismatch', 'CRAG 发行记录重复或无效')
        return matches[0]
      }
      const archivePin = filePin(`dist/${cragAsset}`)
      const manifestPin = filePin(`share/crag/kernels/v2/${targetArch}/manifest.json`)
      if (Boolean(archivePin) !== Boolean(manifestPin)) throw coded('crag_v2_digest_missing', 'CRAG 发行记录不完整')
      if (archivePin && (archivePin.asset !== cragAsset || (pin && archivePin.sha256 !== pin.sha256)))
        throw coded('crag_v2_digest_mismatch', 'CRAG 发行记录不一致')
      if (pin && specs[0].size !== pin.size) throw coded('kernel_size_mismatch', 'CRAG 发行包大小不匹配')
      if (archivePin && specs[0].size !== archivePin.size) throw coded('kernel_size_mismatch', 'CRAG 发行包大小不匹配')
      const standard = descriptor?.crag_authorization
      const remoteDigest = payload.assets.find((asset) => asset?.name === cragAsset)?.digest
      const sha256 =
        pin?.sha256 ||
        archivePin?.sha256 ||
        (typeof remoteDigest === 'string' && /^sha256:[a-f0-9]{64}$/.test(remoteDigest) ? remoteDigest.slice(7) : '')
      const v6 = release.version.startsWith('6.')
      if ((standard || targetArch === 'arm64' || v6) && !sha256)
        throw coded('crag_v2_digest_missing', 'CRAG 发行未提供可信归档摘要')
      const response =
        normalizedSource === 'cf_r2'
          ? (
              await openPurchasedArtifactStream(
                projectRoot,
                { product: 'crag', tag: r2Release.tag, asset: cragAsset },
                { broker: r2Broker, fetchImpl },
              )
            ).response
          : await openKernelReleaseAsset(specs[0].url, fetchImpl, cragAsset)
      await pipeline(
        responseBody(response, MAX_ARCHIVE, 'crag_v2_too_large'),
        limitBytes(MAX_ARCHIVE, 'crag_v2_too_large', specs[0].size, sha256),
        createGunzip(),
        ...extractCragArchive(stage, cragAsset),
      )
      const verified = verifyCragV2Tree(stage, { arch: targetArch, allowUnbundledStore: false })
      if (!verified.ok) throw coded(verified.code, 'CRAG 签名加密包校验失败')
      const { manifest } = verified
      const digest = crypto
        .createHash('sha256')
        .update(fs.readFileSync(path.join(stage, 'manifest.json')))
        .digest('hex')
      const flat = payload.assets.filter(
        (file) => file.name === `crag-v2-${targetArch}-v${release.version}-manifest.json`,
      )
      if (
        flat.length > 1 ||
        (flat.length && flat[0].digest !== `sha256:${digest}`) ||
        [
          pin?.manifestSha256,
          manifestPin?.sha256,
          r2Release?.manifest_sha256,
          r2Release?.assets['manifest.json']?.sha256,
        ].some((hash) => hash !== undefined && hash !== digest) ||
        ((targetArch === 'arm64' || v6 || manifest.software_version !== undefined) &&
          manifest.software_version !== release.version) ||
        (v6 && manifest.kernel_generation !== 6)
      ) {
        throw coded('crag_v2_digest_mismatch', 'CRAG 签名包的 manifest 与发行记录不一致')
      }
      if (
        standard &&
        !pin &&
        (manifest.family !== standard.family ||
          manifest.authorization.product !== standard.product ||
          manifest.authorization.public_key_id !== standard.issuer_public_key_id ||
          manifest.payload.key_id !== standard.payload_key_id)
      )
        throw coded('crag_v2_identity_mismatch', 'CRAG 载荷不属于当前官方发行身份')
      if (!pinned(fs.readFileSync(path.join(stage, 'crag-license-public.pem')))) {
        throw coded('crag_v2_authority_mismatch', 'CRAG 发行公钥与本机可信公钥不匹配')
      }
    }
    ensureKernelCacheNotInstalling(base)
    makeReadonly(stage)
    const relative = `packages/${targetArch}-${crypto.randomUUID()}`
    published = path.join(base, relative)
    fs.renameSync(stage, published)
    stage = null
    const pointer = path.join(base, `current-${targetArch}.json`)
    pointerTemp = `${pointer}.${crypto.randomUUID()}.tmp`
    fs.writeFileSync(pointerTemp, JSON.stringify({ package: relative, release, updated_at: metadata.updated_at }), {
      flag: 'wx',
      mode: 0o644,
    })
    const product = publicProduct(kernel, true, metadata)
    fs.renameSync(pointerTemp, pointer)
    pointerTemp = null
    published = null
    prunePackages(base, kernel, targetArch, relative, { package: relative, release, updated_at: metadata.updated_at })
    return { ok: true, kernel: product, release }
  } catch (error) {
    const timeout = ['TimeoutError', 'AbortError'].includes(error.name)
    const code = timeout
      ? 'kernel_pull_timeout'
      : typeof error.code === 'string' && /^[a-z][a-z0-9_]+$/.test(error.code)
        ? error.code
        : 'kernel_pull_failed'
    let message = 'CRAG 拉取失败；需官方签名加密发行包'
    if (code === 'crag_v2_authority_missing') message = '缺少可信 CRAG 发行公钥，请先更新到官方镜像或发行版'
    if (code === 'crag_v2_authority_mismatch') message = 'CRAG 发行公钥与本机可信公钥不匹配'
    if (code === 'crag_v2_identity_mismatch') message = 'CRAG 载荷不属于当前官方发行身份'
    if (code === 'crag_purchase_required') message = '请先购买或兑换有效的 CRAG 宿主机订阅后再通过 CF R2 拉取'
    if (code === 'crag_r2_release_not_found') message = error.message
    if (code === 'github_http_404') message = '所选 CRAG 发行版本未发布或不可用'
    if (code === 'crag_v2_digest_mismatch' || code === 'kernel_size_mismatch')
      message = '下载内容与所选 CRAG 发行包不匹配'
    if (timeout) message = 'CRAG 发行包拉取超时'
    return {
      ok: false,
      code,
      error:
        code === 'kernel_pull_busy'
          ? error.message
          : `${kernel === 'crag' ? message : 'cli-node 拉取失败'}，原包未更改`,
    }
  } finally {
    for (const dir of [stage, published]) {
      try {
        removeStaged(dir)
      } catch {}
    }
    if (pointerTemp) {
      try {
        fs.unlinkSync(pointerTemp)
      } catch {}
    }
    if (lock) {
      try {
        fs.rmdirSync(lock)
      } catch {}
    }
  }
}
