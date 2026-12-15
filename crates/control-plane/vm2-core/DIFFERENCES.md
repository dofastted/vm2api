# vm2-core：与 Node 的已知差异（登记表）

用户 12-10 决定：Node 缺陷直接修，事后登记；Codex/GPT、API 直连不写。等价性测试里这些是「允许差异」。

| # | 位置（Node 文件:行） | Node 行为 | Rust 行为 | 理由 / 影响 |
|---|---|---|---|---|
| 1 | admin/routing-runtime.mjs:1062 `normalizeCodexRouting` | 读 routing.json 时把 `codex` 段重写成规范形 | `codex` 段原样保留（没有就不加） | Codex 已去掉。用线上脱敏副本实测：去掉 codex 后与 Node 字节一致；全文只差 codex 段 |
| 2 | admin/routing-runtime.mjs:1072、1096-1145 `migrateLegacyOpenAIPolicies` | 没有 `codex.quota` 时，启动读配置就改写 Codex 槽的 vm.json 并写回 routing.json（写的是规整到一半的文档） | 不移植；读配置从不写文件 | Codex 已去掉；读路径不该有副作用 |
| 3 | admin/routing-runtime.mjs:1058 | 根是数组时「成功」，返回一个丢了所有规整字段的数组配置 | 报错 `routing config root must be an object`（启动失败） | 修缺陷：坏配置不该悄悄带病跑。null/数字/字符串/布尔的报错文案与 V8 相同 |
| 4 | 各规整函数的 `.slice(0, N)`（标签 128、替换 16384、账号 ID 128 等） | 按 UTF-16 截断，截在代理对中间会留下孤立高代理，写盘成 `\ud83d` | 截断点落在代理对中间时整对丢掉 | 修缺陷：Rust 字符串存不了孤立代理；Node 写出的 JSON 也是坏的 |
| 5 | JSON.parse | 孤立代理转义 `"\ud800"` 原样保留 | 换成 U+FFFD | 同上；线上 routing.json 里没有（已查） |
| 6 | JSON.parse | `1e400` 得 Infinity | 得 null | serde_json 存不了非有限数；只影响规整函数读到这种数（如 Gemini `clampInt(Infinity)`→默认值，而 `Number(null)`→下限）。线上不会出现 |
| 7 | gemini/tool-description-rules.mjs:131 `new RegExp(pattern, flags)` | V8 判语法 | `regress` 判语法（静态 ReDoS 扫描逐行移植） | 540 例黄金样例全部一致；vm2-jscompat 合并后改用它的正则引擎 |
| 8 | core/timezone.mjs:16 `validTimezone` | ICU 运行时解析（大小写不敏感，返回规范大小写） | 查 Node 24 生成的 597 个时区名表（src/routing/tz_table.tsv） | ICU 新增的时区要重跑生成脚本才认得 |
| 9 | `{ ...'str' }` 对象展开字符串 | 按 UTF-16 码元展开 | 同；非 BMP 字符的半个代理变 U+FFFD | 只在坏配置（如 `failover: "ab"`）时出现 |
| 10 | Date.parse（retryAfterSeconds、policyDisposition） | V8 宽松解析器，什么格式都认；无时区的日期时间按本地时间 | 只认 ISO 8601 与 IMF-fixdate；无时区按 UTC | 生产容器 TZ=UTC；其它格式在这两处不会出现 |
| 11 | 带 `/i` 的正则（错误文案判定） | JS 非 u 模式大小写折叠 | Rust regex 的 Unicode 简单折叠（`\b` 用 ASCII，`\s` 用 JS 空白集） | 只影响 K（U+212A）、ſ（U+017F）这类字符 |
| 12 | core/errors.mjs:562 `makeError` 的 `details` | 任何有可枚举键的真值都放进去（字符串也会） | 只放非空对象 | 调用方只传对象 |
| 13 | admin/error-class.mjs:560 `localeCompare` | ICU 排序 | 近似：先不分大小写比，再小写优先 | 只决定同次数槽的先后；槽 ID 都是 ASCII |
| 14 | core/config.mjs:9 `ROOT` | 由脚本位置推出（`src/`） | `VM2D_SRC_ROOT`，否则 `<KIN_PROJECT_ROOT>/src`，否则 `<cwd>/src` | 二进制不在 src/ 下 |

尚未移植（不在本包本次范围或属于数据面）：core/errors.mjs 的 `mapUpstreamError`、`classify503Subcategory`、`passthroughUpstreamError`、`validateRequestBody`、`extractErrorLogFields`、`sanitizeErrorDetailsForLog`（errors.mjs:640-2138）；afo/backend-mode.mjs；routing 的热应用（`persistRoutingPatch` 及各 apply*，属面板写接口）。
