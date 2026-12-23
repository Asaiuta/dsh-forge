# 05. 历史账本、AST 符号级 Diff、报告导出与动态验证方案

> 涉及模块：`rust_indexer/src/{ledger.rs, govern.rs, query.rs}`、`src/{ledger-api.ts, http-plugin.ts, client/*}`、`src-ng/{tools.ts, tools-bash.ts}`，新增 `rust_indexer/src/diff_symbols.rs`  
> 对标基线：`VCPChat/rust_projectforge_indexer/src/{diff_symbols.rs, commit_journal.rs, commit_coordinator.rs}` + `VCPChat/VCPDistributedServer/Plugin/ProjectForge/{exportReport.js, evalSymbol.js, evalRust.js, evalProcess.js}`

---

## 1. 现状与核心差距

| 维度 | ProjectForge | `dsh-forge` 现状 | 差距评估 |
|---|---|---|---|
| **账本存储与事务恢复** | SQLite 中心库 + `file_commit_intents` 持久意图日志 + `commit_coordinator` 启动自动恢复（Before/After 双窗幂等续传） | `ledger.jsonl` + gzip blob + `transaction.json` WAL + `with_file_transaction` 自动恢复。DSH 负责宿主写入授权。引擎通过 `transaction.lock` 协调跨进程写入和恢复，普通读取只检查事务状态和版本 | **`dsh-forge` 事务可靠性已相当扎实**，且 JSONL + gzip 布局更轻、兼容现有前端 UI，**无需为对齐而强迁 SQLite**。 |
| **AST 符号级历史 Diff** | `diff_symbols.rs`：纯基于历史压缩 blob（不依赖当前磁盘文件或 Git 分支）对任意批次/节点计算 `added / modified / removed` 的 AST 符号变更列表 | `forge_history` / `forge_query diff` / `/forge-ledger` 仅提供文件列表与行级文本 Diff，看不到「这一批到底改了哪几个函数/类」 | 回顾多轮 Agent 变更或挑选回滚点时，信息密度低、审阅成本高。 |
| **审计/变更报告导出** | `exportReport.js` 支持按会话/批次导出结构化 Markdown 变更报告（含时间线、文件统计、符号级变更、Diff 摘要） | 无一键报告导出能力 | 交付/Code Review/会话复盘时缺少结构化产出物。 |
| **单符号动态验证（Eval）** | `EvalSymbol`：JS/Python 隔离 Worker（支持 `args`/`kwargs`/`setup` + 超时 + 输出限流 + 源码哈希绑定）+ Rust `cargo test --offline --no-run` 精准定位并执行单个 `#[test]` | 仅提供通用沙箱 `forge_bash`（含大输出自动摘要与 `forge_bash_output` 按段展开） | `forge_bash` 通用性很强，但单测定位/定向跑一个函数或 `#[test]` 时，AI 常要自己拼冗长命令行、手工设超时与过滤输出。 |

---

## 2. 详细补齐方案

### 2.1 纯 Blob 驱动的 AST 符号级历史 Diff（`diff_symbols.rs`）
- **核心原则**：**完全不改变现有 `ledger.jsonl` + `blobs/<sha>.gz` 存储格式**，直接从 `ledger::read_blob(store, sha)` 读取批次内每个节点的 `before` 与 `after` 原始字节，做到**脱离当前工作区状态与 Git 分支**的纯历史分析。
- **算法设计**（对齐 ProjectForge `diff_symbols.rs`）：
  1. 解压单文件上限保护 `MAX_DECOMPRESSED_BYTES = 16 MiB`，单批最多分析 50 个文件、每节点最多返回 12 个变更符号（总计不超过 64 条），严格控制延迟与响应大小。
  2. 对支持语言（含 [03-query-graph-and-languages.md](./03-query-graph-and-languages.md) 的 SFC 与可选 Geo 兜底），分别提取 `before` 与 `after` 的符号表及符号正文切片。
  3. 按 `(qualified_name, kind)` 建桶比对：
     - 两侧都有且正文完全一致 → 标记未变；
     - 两侧都有但正文变化 → `modified`；
     - 仅在 `after` 出现 → `added`；
     - 仅在 `before` 出现 → `removed`。
  4. **父子去噪**：当子方法（如 `Foo.bar`）与父容器（`class Foo`）同时处于 `modified` 且父容器的变化仅由子方法引起时，优先突出叶子变更或标明层级，避免噪声重复。
- **三个接入消费点（一次实现，三处受益）**：
  1. `forge_query` 的 `diff` 原语（`target: "bN"`）：新增可选 `view: "lines" | "symbols" | "both"`（默认 `"lines"` 保持向后兼容，`"symbols"` / `"both"` 输出结构化符号变更）。
  2. `forge_history`（`rust_indexer/src/govern.rs`）：在单批次详情或 `includeSymbols: true` 时附带每文件的变更符号摘要（例如 `src/a.ts: ~handleEdit, +diffSyntaxErrors, -legacyCheck`）。
  3. `/forge-ledger` HTTP API（[src/ledger-api.ts](file:///D:/AI/dsh-plugins/dsh-forge/src/ledger-api.ts) + `src/client/*`）：批次详情接口增加符号级变更摘要展示，让用户在 DSH 侧栏中一眼看懂每个历史批次改了哪些函数，再决定是否局部回滚。

### 2.2 账本变更报告导出（HTTP + UI + 可选 CLI/工具动作）
- **定位**：轻量只读能力，复盘/交付会话改动时按 `rootSessionId` 或指定批次范围 `[bStart..bEnd]` 生成单份 Markdown 审计报告。
- **报告内容**：
  - 会话/工作区/时间范围与 Agent/Team 归属摘要；
  - 按文件汇总的变更次数与净增删行数；
  - 按批次排列的时间线（批次号、Actor、Reason、受影响文件与 `diff_symbols` 符号变更列表）；
  - 可选附带最终累计 Diff（净变化：`first.before` → `last.after`，而非冗长的中间过程逐批堆叠）。
- **接入方式**：
  - 在 `/forge-ledger` 新增只读路由动作（如 `action: "export"`，返回 Markdown 文本供前端一键复制/下载），**不额外增加 LLM 工具数量**，避免污染 Agent 工具上下文。

### 2.3 动态验证能力的取舍与演进（EvalSymbol vs `forge_bash`）
在 `dsh-forge` 里，**不应直接复活旧版 `eval-worker.cjs` / `eval-worker.py` 或盲目新增重型 `forge_eval` 工具**——原因有三：
1. `dsh-forge` 已经具备深度集成 DSH 沙箱的 `forge_bash` + `forge_bash_output`（大输出自动分页摘要），且可以跑任何语言/框架的原生测试命令（`vitest` / `node --test` / `pytest` / `cargo test` / `go test`）。
2. VCPChat 当初设计 `EvalSymbol` 的一个重要背景是桌面宿主对通用 Shell 的暴露更保守，而在 DSH 中 Agent 已拥有受沙箱保护的 `forge_bash`。
3. 单独维护跨语言 eval worker 容易引入隔离边界、依赖路径（ESM/TS/venv/workspace package）与安全面维护负担。

**更务实的补齐方案（两步走）**：
- **推荐方案（轻量无新工具）**：在 [src-ng/guidance.ts](file:///D:/AI/dsh-plugins/dsh-forge/src-ng/guidance.ts) 与 `write_impact.rs` 联动——当编辑命中关联测试文件或 Rust `#[test]` 符号时，直接在回执 `notes` 中给出精确可执行的最小验证命令建议（例如 `cargo test --manifest-path ... <mod::test_name> -- --exact` 或 `node --test <test_file>`），让 Agent 直接通过受控 `forge_bash` 一键验证。
- **可选增强（仅当高频需要无测试文件时的单函数隔离求值时再做）**：
  - 在 `forge_bash` 之上提供极薄的结构化 `preset`（或按需在可选工具包中注册 `forge_verify_symbol`），严格走 DSH 原生 `subprocess` 沙箱执行，支持：
    - **Rust**：`cargo test --offline --no-run --message-format=json` 自动定位 `#[test]` 所在测试二进制并精确执行单个用例；
    - **JS/TS**：借助 Node 原生 `--experimental-transform-types` 在临时隔离脚本中导入目标导出函数并断言返回/异常；
    - **Python**：自动检测 `.venv` 并隔离调用目标函数。
  - 默认不在常驻核心工具面暴露，保持核心 prompt 简洁。

---

## 3. 分阶段实施节奏

- **Stage 1（高价值、低风险）**：实现 `rust_indexer/src/diff_symbols.rs`（纯 gzip blob 驱动），接入 `forge_query diff`、`forge_history` 与 `/forge-ledger` 详情视图。
- **Stage 2**：在 `/forge-ledger` 与 `src/client/*` 增加会话级 Markdown 审计报告导出（含累计净 Diff 与符号级变更时间线）。
- **Stage 3（按需评估）**：观察 `write_impact` + `forge_bash` 的实际验证效率；仅当确有“无现成单测文件时的单符号隔离求值”刚需时，再按 DSH 沙箱契约补齐轻量 `forge_verify_symbol`。

---

## 4. 验收清单

- **脱离磁盘独立性测试**：在 ledger 记录若干批次后，修改甚至删除工作区磁盘原文件，调用 `diff_symbols` 仍能 100% 准确输出历史批次的 `added / modified / removed` 符号列表。
- **SFC & 多语言覆盖**：验证 TS/JS/Python/Rust/Go/Vue 历史批次的符号 Diff 准确且去噪合理；二进制文件节点优雅标记 `supported: false` 不报错。
- **兼容性测试**：现有 `pnpm run test:ledger` 全量测试零回归，新旧 `ledger.jsonl` 完全互通。
- **报告导出测试**：多批次、多 Agent（含 Team 子 Agent）修改同一文件时，导出报告能正确归属 Actor 并准确生成累计净 Diff。
