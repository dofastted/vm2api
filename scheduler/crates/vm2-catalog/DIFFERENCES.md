# vm2-catalog 与 Node 的差异登记（CATALOG）

Node 基准：工作树 `src/`（protocol/model-policy.mjs、protocol/gemini-model-policy.mjs、protocol/models.mjs）。
未列出的行为由 `tests/policy_store_golden.rs` 证明等价：`tests/golden/policy_store.json`（`gen/policy_store.mjs`，Node 真模块 +
内存 SettingsRepo + 固定时钟，14 个场景：空库、带 Opus/Haiku 5.5 迁移的库存行、Gemini seed_version 2/3/5 与 live google 行、
坏行、保存 / 重置 / 合并同步 id、写库失败），每一步比返回值、面板五个视图（listPolicyModels、listOfficialModels、
getPolicyCatalogIds、listGeminiPolicyModels、getGeminiPolicyCatalogIds）和落库的 settings 行：242 项 0 差异。

重新生成：`TZ=UTC node --experimental-test-module-mocks tests/golden/gen/policy_store.mjs <工作树> > tests/golden/policy_store.json`
（不需要 node_modules；只用合成数据）。

| 编号 | Node（文件:行） | Node 行为 | Rust 行为 | 理由 |
|---|---|---|---|---|
| CAT-01 | model-policy.mjs:155 `seedDefaultPolicy`、gemini-model-policy.mjs:559 `seedGeminiPolicy` | 每次调用现算种子 | 种子文档从 Node 原样导出为 `src/claude_seed.json` / `src/gemini_seed.json`，只改 `updated_at` | 种子是常量；黄金样例的每个场景都覆盖了种子与其派生视图。Node 改种子时要重新导出（`gen/` 下的 dump 脚本同法） |
| CAT-02 | 两个模块的 `let policy` / `let loaded` 模块全局 | 进程内一份可变全局，`getGeminiModelPolicy` 返回 `structuredClone` | 每个平台一个 `ArcSwap` 快照，写者一把互斥锁串行；读者拿 `Arc`（不可变，等价于克隆） | 多线程下的同一语义：写入返回前快照已换，之后的读都是新文档 |
| CAT-03 | `gpt-model-policy.mjs`、`syncGptCatalog` | GPT 策略 | 不移植 | plan §6.1 平台只有 Claude 与 Gemini（面板回 400 `platform_removed`，vm2-panel P10-07） |
| CAT-04 | `listPolicyModels` / `listGeminiPolicyModels` 的 `localeCompare` | ICU 排序 | ASCII 按 ICU 根排序规则（同 vm2-dataplane D4-06） | 模型 id 全是 ASCII |
