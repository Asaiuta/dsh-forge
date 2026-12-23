# dsh-forge 对标 VCPChat ProjectForge 全能力补齐方案总览

> 生成日期：2026-12-20  
> 适用仓库：`dsh-forge` (`src-ng/` + `rust_indexer/` + `src/` HTTP/UI)  
> 对比基线：`VCPChat/VCPDistributedServer/Plugin/ProjectForge` + `VCPChat/rust_projectforge_indexer`

### 2026 年 12 月 23 日复核

以下矩阵和分波计划保留原评估时间。当前接口以 [使用说明](../../README.md) 和 [Query 契约](../forge-query-v1.md) 为准。「主线完成」仅描述相应实现范围，不能据此判断已与 ProjectForge 全面等价。

- JS/TS 默认大纲在分页前收起普通字段和嵌套对象。原 27 文件样本的 162 个函数、107 个方法均可匹配。字段详情使用 `detail="full"`。
- 生态诊断默认关闭。配置可信工作区 `diagnosticsRoot` 后，提交成功才对比前后快照。`forge_bash.check` 可归档命令、TAP 或 Cargo 结果。按需的 `forge_verify` 保留 JS/Python 函数和 Rust 精确测试。记录会追踪有限范围内的 JS/TS 和 Python 静态本地依赖。依赖内容变化会使记录失效，动态路径和未追踪的配置仍可能遗漏。
- `bridges(view="issues")` 报告静态异常候选。依赖图复用内容哈希匹配的导入信息，增量更新正反向边，直接遍历时按需读取相邻节点。每次仍需扫描并解析模块。冻结的 27 个 TS 文件上，和仅缓存正反向边的上一版配对复测 `dependencies("src-ng/index.ts") | project(path)`，预热 8 次后每组 60 对，全部返回值一致。静态查询中位数从 52.74 ms 降至 16.72 ms，交替修改一条导入从 96.62 ms 降至 63.76 ms。
- 另取本仓库 `rust_indexer/src`、`src`、`src-ng` 下 140 个源码文件，每组预热 4 次后比较 20 对，所有查询返回值一致。TS 入口直接依赖、TS 反向影响、Rust 入口直接依赖的中位耗时分别下降 70.12%、71.27%、66.86%，交替修改 TS 入口的一条导入下降 53.65%。以上均为本机常驻进程复测。首次查询仅采样一对，未验证稳定的冷启动收益。
- 历史支持内容、时间、显式关联的 Todo 和批次内文件节点。原生多模态交付、正式人工验收流程和更多函数运行环境仍待评估。

---

## 1. 定位与架构红线

`dsh-forge` 与 VCPChat `ProjectForge` 共享相似的底层哲学（Rust 侧车承载高密度文件/AST/账本计算、有界输出、可回滚审计账本），但在宿主约束与产品定位上有本质差异：

- **必须保留的 `dsh-forge` 既有优势**：
  1. **Strict JSON Schema 扁平工具面**：所有工具拒绝对象 union，参数正交扁平、对模型友好（不照搬 ProjectForge 巨型多态 `EditCode`）。
  2. **Edit Capsule（15 分钟先审后提交胶囊）**：省略 `reason` 自动生成带修订锁定的胶囊，确认只需 `{capsuleId, reason}`。
  3. **DSH 原生集成**：Agent/Team 归属追踪、工作区沙箱锁、`read-dedup` 可见请求去重。
  4. **轻量零重型 Node 运行时依赖**：清理旧栈后 `package.json` 仅保留 `@deepseek-ai/schemastery` 与 `ignore`，核心计算全部收敛在 Rust sidecar 中。
  5. **文档读取与行内匹配**：原生支持 CSV/TSV/DOCX/PDF 分页读取，以及 `forge_edit` 的 `inline` 行内匹配。

- **本系列方案的设计红线**：
  - **不增加工具爆炸**：优先增强现有工具（`forge_edit` / `forge_query` / `forge_history` / `forge_bash`），只在确无合理归宿时再讨论新增工具。旧版 `forge_read*` 名称仅作为迁移基线，不是当前注册入口。
  - **所有重计算留在 `rust_indexer`**：不向 Node/TS 侧引入 tree-sitter、重型 linter 或全量扫盘逻辑。
  - **保持存量协议与账本兼容**：继续兼容 `src/ledger.ts` 与 `src/client/*` 前端视图所读取的 `ledger.jsonl` + gzip blob 布局。
  - **诚实证据原则**：任何启发式/词法/弱证据匹配都必须显式标注证据等级与 `complete` / `semanticComplete` 边界，不伪造确定性。

---

## 2. 全域能力差距矩阵（2026-12-22 核实更新）

| 领域 | ProjectForge 能力 | `dsh-forge` 现状 | 专项方案 | 状态 |
|---|---|---|---|---|
| **编辑与写后闭环** | 错误节点签名 Diff 语法门禁；符号窗口与 `body` 替换；四级证据定位（含 `token`）与分级确认；64×100 批量与联合消歧；写后导出/测试影响提示；外挂诊断 Hook | 语法差分、符号窗口、`body`、`nearLine`、符号锚点、EOF 追加、`token` 层与弱证据确认、多步联合消歧 Ticket、64 文件 × 100 步 / 32 MiB 批量上限、`replace.maxFiles`、以及 `write_impact.rs`（≤80ms 导出调用方 + 受影响测试 + `verify:` 建议 + 30s 冷却）均已实现并通过 Rust + SDK 回归；仅 P2 可选外挂 `editValidator` Hook 按需保留 | [01-editing.md](./01-editing.md) | **主线完成** |
| **持久化索引与性能** | 持久化索引 + 内存 Trigram 倒排预筛 + Windows `ReadDirectoryChangesW` 后台监听增量刷新 | `source_index.rs`（进程内 AST/符号/Trace facts 缓存）、`workspace_index.rs`（`index.v1.gz` 持久化倒排 Trigram 索引 + `always_match` 零假阴性保证 + 写路径主动 `mark_dirty`）、`watcher.rs`（Windows `ReadDirectoryChangesW` 重叠 I/O 监听 + 跨平台兜底）均已实现并接入 `search_v2` / `ledger` / `resetCache` | [02-indexing-and-performance.md](./02-indexing-and-performance.md) | **主线完成** |
| **代码智能、Query 与语言覆盖** | 完整 ProjectForge Pipeline Query（模糊符号、Git diff、IPC 图）；Vue SFC 原位映射；`geo.rs` 无 Grammar Outline；跨语言/别名解析 | `forge_query` 已切换为 3 字段 strict 安全的 ProjectForge Pipeline DSL（`src-ng/query-dsl.ts`，五态上游等价）；`geo.rs` 无 Grammar 几何拱形 Outline（`.ps1`/`.sh`/`.zig`/`.wgsl`/`.css`/`.sql`/`.yaml`/`.toml`/`.md`/`.json` 及破损 AST 兜底）已接入 `symbols_v2` 与 `diff_symbols`；`bindings.rs` 已补齐 `tsconfig.json`/`jsconfig.json` `paths` 项目别名解析；SFC `<template>`/`<style>` 与动态/跨包绑定保持诚实未知 | [03-query-graph-and-languages.md](./03-query-graph-and-languages.md) | **主线完成** |
| **二进制与多格式检视** | UBAM 纯 Rust 二进制静态解构（PE/ELF/Wasm 节表、导入导出、Demangle、熵分析、安全缓解标志） | `rust_indexer/src/binary/{mod,pe,elf,wasm,entropy,demangle}.rs` 已实现并接入 `forge_query read(..., format="binary")`（32 KiB 预算分页、魔数自动引导）；办公文档（CSV/TSV/DOCX/PDF）继续领先 | [04-read-binary-and-inspection.md](./04-read-binary-and-inspection.md) | **主线完成** |
| **账本、符号 Diff、报告与动态验证** | 脱离磁盘的 AST 符号级历史 Diff（`diff_symbols.rs`）；审计报告导出；验证闭环 | `diff_symbols.rs`（支持 AST 与 `geo.rs` 兜底）已接入 `forge_history`、`forge_query diff`、`/forge-ledger` API 与前端 UI；`report.rs` 审计报告导出已接入 `forge_project action=report` 与前端一键下载；`write_impact.rs` 联动 `forge_bash` 给出精准 `verify:` 单测命令 | [05-history-diff-ui-and-verification.md](./05-history-diff-ui-and-verification.md) | **主线完成** |

---

## 3. 全局推进波次（Roadmap）

### Wave 0：核心协议与实现验收
- 已完成的 Query、编辑及缓存代码不再作为待实施事项重复排期。当前继续执行 Rust 全套、实际 sidecar SDK 与宿主集成回归。
- 完整套件通过后，再把对应条目标成已验证。单测、SDK 与发布构建证据分别记录。

### Wave 1：直接拉满 Agent 编码成功率（编辑 P0 + 索引底座 + Query 补齐）
1. **编辑 P0**（[01-editing.md](./01-editing.md)）：已实现符号窗口、`body`、`nearLine` 和语法错误差分。剩余 token 匹配/证据分级、候选 `scope/tier`、导出及完整宿主验收。
2. **索引底座**（[02-indexing-and-performance.md](./02-indexing-and-performance.md)）：有界 AST/符号缓存、账本主动失效和 Trace facts 复用已落地；仍需 Trigram 搜索预筛、持久化及后台增量监听，并补真实仓库基准。
3. **SFC 与 `forge_query` 缺口**（[03-query-graph-and-languages.md](./03-query-graph-and-languages.md)）：SFC 脚本解析、原文坐标、符号编辑和 Git diff 已有定向回归；`refs` 已补一部分 JS/TS 相对路径别名与再导出绑定。剩余 preload/alias/HTTP bridge 消解、包导入与完整语义绑定、无 Grammar Outline。

### Wave 2：中大型重构与工程闭环（编辑 P1 + 无 Grammar Outline + 符号级历史 Diff）
1. **编辑 P1**（[01-editing.md](./01-editing.md)）：多步联合消歧 Ticket、跨文件上限扩容、写后影响反馈 `write_impact.rs`（依托 Wave 1 的索引底座做到 <50ms 返回）。
2. **语言覆盖扩展**（[03-query-graph-and-languages.md](./03-query-graph-and-languages.md)）：引入 `geo.rs` 双账拱形 Outline，覆盖 Shell/PowerShell/Zig/WGSL/配置类文件与破损文件兜底。
3. **AST 历史 Diff 与报告**（[05-history-diff-ui-and-verification.md](./05-history-diff-ui-and-verification.md)）：纯 blob 驱动的 `diff_symbols.rs` 接入 `forge_history` / `forge_query diff` / `/forge-ledger` UI 与变更报告导出。

### Wave 3：按需深水区能力（编辑 P2 + 二进制解构 + 定向验证）
1. **二进制静态解构**（[04-read-binary-and-inspection.md](./04-read-binary-and-inspection.md)）：PE/ELF/Wasm + 熵 + Demangle 接入 `forge_query` 的 `read` primitive。
2. **可插拔外部语义校验器**（[01-editing.md](./01-editing.md)）：配置驱动的 `before/after` Linter/Typecheck Diff Hook。
3. **轻量定向验证**（[05-history-diff-ui-and-verification.md](./05-history-diff-ui-and-verification.md)）：按实际需求决定是否增加结构化单测/符号验证入口（避免与 `forge_bash` 重叠）。

---

## 4. 文档索引

- [01-editing.md](./01-editing.md) — 编辑引擎、证据分级、语法门禁与写后影响闭环
- [02-indexing-and-performance.md](./02-indexing-and-performance.md) — 持久化索引、Trigram 预筛与增量文件监听
- [03-query-graph-and-languages.md](./03-query-graph-and-languages.md) — `forge_query` 完备度、跨语言追踪、SFC 与无 Grammar Outline
- [04-read-binary-and-inspection.md](./04-read-binary-and-inspection.md) — 二进制深度静态解构（PE/ELF/Wasm）
- [05-history-diff-ui-and-verification.md](./05-history-diff-ui-and-verification.md) — AST 符号级历史 Diff、报告导出与动态验证
