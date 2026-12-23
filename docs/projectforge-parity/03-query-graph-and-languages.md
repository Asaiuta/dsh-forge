# 03. 代码智能、Query 完备度、跨语言追踪与无 Grammar 语言覆盖方案

> 涉及模块：`rust_indexer/src/{query.rs, static_query.rs, read_v2.rs, symbols_v2.rs, lang.rs, collect.rs, govern.rs, facts/*}`、`src-ng/tools.ts`、新增 `rust_indexer/src/{sfc.rs, geo.rs}`  
> 对标基线：`VCPChat/rust_projectforge_indexer/src/{sfc.rs, geo.rs, native_graph.rs, native_refs.rs, facts/*}` + `VCPChat/VCPDistributedServer/Plugin/ProjectForge/{queryPrimitives.js, linkGraph.js}`

---

## 1. 现状与核心差距

`dsh-forge` 已经具备 11 种 Tree-sitter 语言提取、`facts/` 跨语言桥接雏形（bridge/ffi/java/js/modules/native）以及 `forge_query` v1（12 个只读原语 + `filter`/`project`/`limit` 管道）。Vue/Svelte/HTML/HTM 脚本块已通过原位掩码接入 AST、Query、Trace facts 和符号编辑。对比 ProjectForge，仍有四类清晰缺口：

1. **`forge_query` v1 文档已明示的缺口**（见 [docs/forge-query-v1.md](../forge-query-v1.md)）：
   - `diff` 已支持 `bN`（ledger 批次）与受控 Git 视图（`worktree` / `staged` / `head`）；Git 快照经宿主 DSH subprocess 读取，禁用仓库自定义 filter 和外部 diff helper，路径限定在活动工作区，单文件 patch 上限 12 KiB；定向契约测试已通过。
   - `graph` 已提供有界 IPC channel / FFI 符号候选组，仍未完成 preload/alias 跨文件消解、运行时连通证明与导入关系排序；候选不会被标成已解析调用边。
2. **SFC 覆盖仍有限**：`.vue`、`.svelte`、`.html` 和 `.htm` 脚本块按原字节位置掩码，符号 UTF-16 坐标从原文映射。Outline、unit、unitCallers、stageEdit、符号/body 编辑、Trace facts 和语法门禁复用该树。Rust 回归覆盖中文/emoji、CRLF、同一行标签、类型过滤与跨块异常。模板/样式无结构化 Outline，预处理器语法不转换。
3. **无 Grammar 语言盲区**：Tree-sitter 仍只绑定 11 种主流编程语言，对项目中高频出现的 `.ps1`、`.sh`、`.bash`、`.zig`、`.wgsl`、`.glsl`、`.css`、`.scss`、`.sql`、`.yaml`、`.toml`、`.md` 没有 Outline 和符号导航。
4. **跨语言绑定仍不完整**：unit、unitCallers 与 slice 已提供多语言静态候选能力。JS/TS/TSX/Python 的直接相对导入和再导出路径可为 unitCallers 排序。`refs target:"file#symbol"` 已新增有界 JS/TS 相对导入别名、namespace import、局部遮蔽和显式再导出链分析，并有 Rust 回归。项目路径别名、包解析、动态派发和跨语言绑定仍未解析，引用候选不等于完整引用图。

---

## 2. 详细补齐方案

### 2.1 SFC 原位剥壳层（`sfc.rs`，已实现并有定向回归）
- `.vue`、`.svelte`、`.html`、`.htm` 会跳过模板和注释中的伪脚本，提取所有内联 `<script>` 正文；`<style>` 区块不进入脚本 AST。
- 掩码与源文件字节长度相同，CR/LF 与脚本正文原位保留。Tree-sitter byte range 对齐原文，符号 UTF-16 offset 与 UTF-8 byte range 换算基于原文本，避免中文/emoji 偏移漂移。脚本 type/lang、src 和自闭合脚本按保守规则过滤。
- outline/definitions、静态 Query、Trace facts、节点编辑、符号/body 编辑和语法门禁复用路径感知解析入口。Rust 回归覆盖 template/comment 伪标签、中文/emoji、CRLF、双 script block、跨块不完整状态与编辑保留标签。发布 sidecar 上的 Unicode SFC Query、read、body 编辑与写后复查 SDK 回归已通过。
- 已知边界包括 Vue/Svelte 宏和预处理器语法不转换，template/style 不生成 Outline。未闭合的 script/template/comment 会把结果标为 partial。

### 2.2 无 Grammar 几何拱形 Outline（`geo.rs`）
- **定位**：作为 Tree-sitter 之外的**二阶兜底结构提取器**，服务两类场景：
  1. 无 Tree-sitter grammar 绑定的高频文件：`.sh` / `.bash` / `.ps1`（PowerShell `Verb-Noun` 函数名）、`.zig`、`.wgsl` / `.glsl`、`.css` / `.scss`、`.yaml` / `.toml` / `.json`（顶层键/表节）、`.md`（标题层级）。
  2. 现有 11 种语言中语法严重破损导致 Tree-sitter 丢失整段符号的局部恢复兜底。
- **核心算法（单趟零拷贝字节扫描）**：
  - 按语言族（C-Brace 族 `{}` / Indent 族缩进 / Shell-End 族 `do..done`/`function` / Heading-Section 族 Markdown/TOML/YAML）分派扫描规则，正确跳过注释与字符串字面量。
  - 同时维护**缩进账 + 括号/块账**双账本配对出块区间 `(sig_start, foot_line, end_line)`，向上吸附紧邻等缩进注释得到 `full_start`。
  - **诚实置信度标注**：每个提取出的符号附带 `confidence: "ast" | "geo_green" | "geo_yellow"`（双账吻合且有明确声明关键词标 `geo_green`，签名模糊标 `geo_yellow`，冲突区段丢弃不造假），保持与 `dsh-forge` 诚实证据体系一致。

### 2.3 补齐 `forge_query` 缺失原语与增强管道能力
按优先级补全 [docs/forge-query-v1.md](../forge-query-v1.md) 标明的缺口：

1. **`read` 尾部切片（已实现并有 Rust 回归）**：
   - 支持 `file:tail:N` 与 `args.tail`，Rust 侧流式扫描并在有界内存中保留末尾行，受现有输出预算约束；负数 offset 未支持。
2. **`symbols` 模糊查找（已实现）**：
   - `q.symbols` 支持显式 `mode: "exact" | "fuzzy"`，默认保持精确匹配。Fuzzy 模式按规范化子串与有序子序列评分，稳定排序并输出 `matchScore`；该分数仅用于候选发现，`forge_edit_symbol` 仍坚持精确匹配。
3. **`diff` Git 工作区视角（已实现并通过定向契约测试）**：
   - 除 `target: "bN"` 外，支持 `target: "worktree"`（未暂存）、`"staged"`（暂存区）与 `"head"`（相对 HEAD）。
   - Git 读取只通过 DSH subprocess 服务执行。结果限制在活动工作区，可用 `path` 或逗号分隔的 `glob` 过滤，默认最多 40 个文件、最高 200 个文件。`includePatch: true` 需指定一个精确 `path`，每个文件 patch 最多 12 KiB；触及上限会标记结果不完整。
   - 没有 Git 仓库或宿主 subprocess 服务时返回错误，不由 sidecar 绕过宿主直接启动 Git。
4. **`graph` 合并跨语言桥接候选（部分实现）**：
   - `query.rs` 的 `graph` 原语默认从 Rust facts 生成 IPC channel / FFI symbol 候选组。IPC 只使用跨文件、跨静态 side 且 channel 来自 literal/const/wrapper 的记录。FFI 只按跨文件同名分组。每组最多显示 8 个 site，facts 扫描总量上限 2,048，并显式标记 `semanticComplete: false`。
   - Preload/alias、HTTP、动态注册表的跨文件消解及导入排序仍未实现，不能据候选组断言运行时连通。
5. **`unitCallers` 导入路径候选排序（基础版已实现）**：
   - `static_query.rs` 对 JS/TS/TSX/Python 的字面相对导入和再导出路径做候选识别，按 `direct > reexport > same_file > lexical_only > unknown` 排序，并返回 `importRelation` 与 `importScanComplete`。其他语言或不完整导入扫描返回 `unknown`。候选保留量限制为 `maxCalls`，优先级组用固定数量的有界列表维护。
   - 这只证明文件路径关系，不能证明导入名绑定到目标符号。剩余工作是项目别名/重导出链解析和 `refs` 的绑定分析，仍保持 `semanticComplete: false`。
6. **`refs` 导入绑定（部分实现）**：
   - `target:"file#symbol"` 会限定目标文件并在 JS/TS/TSX 中跟踪有界的 named/namespace relative imports 和显式再导出链；局部遮蔽不再沿用导入绑定。无限定目标的名称查询仍返回保守语法候选。
   - 包导入、项目路径别名、动态导入/派发、宏或运行时注册仍是未知。结果继续标注 `semanticComplete: false`，不能把 scanComplete 解读为语义完整。

### 2.4 `unit` / `slice` 语言矩阵渐进扩展
- **`unit`**：Go / Java / C# 已接入同一套静态结构提取；剩余工作是对这些语言的边界语法做运行时验收。
- **`slice`**：JS/TS 解构赋值/函数参数对象解构和 Python 属性、字面字符串字典键、presence 检查已实现。动态下标、转义键、别名和对象身份保持未知；新增分支继续以实际 SDK fixture 验证。

---

## 3. 分阶段实施节奏

- **Stage 1（高 ROI，与编辑 P0/P1 协同）**：SFC 原位剥壳与 Git `diff` 视图已实现并通过定向契约测试；后续继续补 `forge_query graph` preload/alias 等桥接关系，以及 `unitCallers` 项目别名和重导出链解析。`read tail:N`、fuzzy `symbols`、基础 IPC/FFI 候选组和字面相对导入排序仍需更多边界运行验收。
- **Stage 2**：`geo.rs` 无 Grammar 双账拱形 Outline（覆盖 `.sh`/`.ps1`/`.zig`/`.wgsl`/`.css`/`.yaml`/`.toml`/`.md`）。
- **Stage 3**：继续扩展 `slice` 的 Python 语法边界，并做多语言定向运行验收。

---

## 4. 验收清单

- **SFC 零偏移测试**：构造含 `<template>` 内伪 `<script>` 文本、多行注释以及 `<script>` + `<script setup lang="ts">` 双块的 `.vue` 文件，验证 Outline 行号与原文件 100% 吻合，且 `forge_edit_symbol` 与语法门禁直接生效。
- **Geo Outline 基准**：对仓库内 `.ps1`/`.sh`/`.toml`/`.yaml`/`.md` 样例跑 `outline`，验证置信度分级正确且畸形嵌套不崩溃、不产出越界行号。
- **Query 契约测试**：覆盖 `read` `tail:N`、`symbols` 模糊匹配与排序、`graph` 跨语言 IPC/FFI 边输出、`unitCallers` 直接导入者优先置顶，以及所有结果继续严格满足 32 KiB 响应预算与 `complete`/`semanticComplete` 诚实标注。
