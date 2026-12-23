# 01. 编辑引擎与写后闭环补齐方案

> 涉及模块：`src-ng/tools-edit.ts`、`src-ng/tools.ts`、`rust_indexer/src/edit_v2.rs`、`rust_indexer/src/edit_tool.rs`、`rust_indexer/src/replace_v2.rs`、`rust_indexer/src/collect.rs`、新增 `rust_indexer/src/write_impact.rs`  
> 对标基线：`VCPChat/rust_projectforge_indexer/src/{edit.rs, edit_pipeline.rs, edit_tickets.rs, elision.rs}` + `VCPChat/VCPDistributedServer/Plugin/ProjectForge/{nativeEdit.js, writeImpact.js, validationWorker.cjs}`

---

## 1. 现状与核心差距

`dsh-forge` 编辑体系已经具备高可靠基础（Strict Schema 工具拆分、15 分钟 Edit Capsule、行内 `inline` 匹配、WAL 文件事务与属性保留、Levenshtein 无命中诊断），但在 5 个维度上与 ProjectForge 存在明显代差：

1. **语法门禁差分已实现并有定向 Rust 回归**：Rust 侧现按 Tree-sitter 错误/缺失节点的 kind、missing 标志和源码片段 SHA-256 做有界多重集差分。原文件已有错误时仍能识别新增签名，并在拒绝结果中给出行列与局部源码。错误站点超过 2,048 项时无法证明安全，默认保守拒绝。
2. **符号窗口编辑已实现，批量与消歧仍有限**：`forge_edit` 可将 `find/text` 限制到一个精确符号窗口，`nearLine` 仅在最近候选唯一时消歧。行号和符号步骤也在同一入口中表达。SFC 路径按原文 UTF-8/UTF-16 位置编辑并保留组件标签。现有限制仍为 10 文件和 50 步，遇到歧义按当前 ticket 流程处理，尚无多步联合消歧。
3. **缺少 Token 级容错与证据分级**：尚无忽略行内空格、保留字符串字面量边界并严格校验多行相对缩进的 `token` 层。现有候选也未统一附所属 `scope` 与命中层级 `tier`，需要单独设计安全的确认策略。
4. **批量上限低且缺联合消歧**：`forge_edit` 当前 `MAX_FILES=10`、`MAX_STEPS=50`，`forge_replace` 当前文件上限为 10。歧义 Ticket 尚未汇总同批次的多文件/多步骤候选。
5. **缺少写后影响反馈与外部诊断 Hook**：提交后没有导出调用方/测试影响提示，配置驱动的 before/after 校验器也尚未接入。

---

## 2. 分阶段详细设计

### P0（核心编辑成功率与安全性）

#### 2.1 Tree-sitter 错误节点签名集合 Diff 语法门禁（已实现并有定向回归）
- **实现位置**：`rust_indexer/src/collect.rs`（`diff_syntax_errors` 与单次解析提取）、`rust_indexer/src/edit_tool.rs`（普通编辑、符号编辑及提交前检查）。
- **算法设计**：
  1. 定义错误节点签名 `ErrorSig = (u16 /* kind_id */, bool /* is_missing */, [u8; 32] /* SHA-256 of slice_bytes */)`。
  2. 对 `before` 解析树中所有 `node.is_error() || node.is_missing()` 建立多重集合 `HashMap<ErrorSig, usize>`（不绑定绝对行号，避免增删行造成旧错位移误报）。错误站点最多 2,048 个、累计签名输入最多 16 MiB，超限标记为不完整。
  3. 遍历 `after` 解析树的错误节点：若签名在 `before` 计数 > 0 则减 1 抵消；计数为 0 则记为 **本次新增错误**，拒绝消息最多展示 5 条 `(row + 1, col + 1, kind_name, is_missing, line_preview)`。
  4. 无论 `original_partial` 是否为 `true`，只要新增错误列表非空且 `revertOnSyntaxError != false`，一律拒绝写入，并在 `error` / `notes` 中返回具体 `path:line:col` + 源码行片段。扫描超过 2,048 个错误站点时，默认也拒绝写入。
- **边界**：符号选择会拒绝与语法错误重叠的目标范围；错误节点扫描超预算时保守拒绝。文件其他位置的原有错误通过签名差分判断是否引入新错，不要求整文件原先完全无错误。

#### 2.2 符号窗口局部替换、`body` 模式与行/符号锚点（基础实现已落地）
全部采用扁平可选字段，严格保持 Strict JSON Schema 兼容（零 union）：

- **`forge_edit`（已接入 `TEXT_STEP`）**：
  - 新增可选 `symbol?: string`：若提供，先通过 `resolve_symbol_exact`（支持 `nearLine` 消歧）定位符号区间 `[full_start..=end]`，仅在该行区间内执行 `find` 匹配，大幅减少同名代码片段歧义与所需上下文长度。
  - 新增可选 `nearLine?: integer`：当匹配产生多候选时，优先按距 `nearLine` 距离排序并在唯一最近（且满足精确/缩进证据）时允许就近消歧。
- **`forge_edit_symbol`（已接入）**：
  - `scope?: "full" | "body"` 已接入（默认 `"full"`）：
    - `"full"`：现有行为（含前置文档注释与完整声明）。
    - `"body"`：通过 Tree-sitter 的 `body` 字段定位函数体节点，只允许 `operation: "replace"`，`text` 必须是该语言的完整函数体节点。函数签名、泛型、装饰器与前置注释保留。没有可定位函数体的目标会拒绝；Rust 回归覆盖 Unicode SFC 函数体编辑与标签保留。
  - 可选 `nearLine?: integer` 已接入：同名精确符号按定义行区间距离选择，最近距离并列时拒绝猜测。Rust 定向回归覆盖该消歧规则；后续仍缺多步联合消歧。
- **`forge_edit_lines`（`LINE_STEP` 扩展）**：
  - `target` 语法扩展：除现有 `lines:a-b`、`lines:a`、`before:N` 外，新增：
    - `after:eof`（或 `append`）：已接入行编辑器，Rust 回归验证 EOF 追加并保留已有尾换行。
    - `before:symbol:<qualified>` / `after:symbol:<qualified>`：在指定符号定义前/后插入（与行编辑同批原子执行）。
  - 新增可选 `drift?: integer`（范围 `0..=200`，默认 `20`），控制 `expect` 锚点的搜索半径。
  - `reanchor` 增强：支持多行 `expect` 锚点；当 `+d` 与 `-d` **等距同时命中**时拒绝猜测并返回歧义错误。

#### 2.3 待实施的 Token 匹配层与证据分级策略
- **改造位置**：`rust_indexer/src/edit_v2.rs`。
- **匹配阶梯**（按证据强度从强到弱）：
  1. `exact`：逐行精确匹配（零缩进改写）。
  2. `indent`：首行允许公共前导空白不同，但**后续每行相对首行的缩进差必须与模板严格一致**（彻底修复现行 `trim()` 忽略相对缩进导致 Python/YAML 跨层级误匹配的问题）。
  3. `token`（新增）：
     - 轻量行内词法器 `lex_line(line)`：引号字符串（`"..."` / `'...'` / `` `...` ``，正确处理 `\` 转义与多字节 UTF-8）整体作为一个 token 逐字节比对；其余按空白切分。
     - 同样要求多行相对缩进严格一致；设置工作量上限（如 `MAX_TOKEN_WORK = 400_000`、`MAX_TOKEN_HITS = 1_000`）防止超大文件退化。
  4. `elision`：支持 `...` / `…` / `⋮` 省略号块匹配（保留现有工作量上限保护）。
- **候选元数据增强**：
  - 每个 `StepCandidate` 新增 `tier: "exact" | "indent" | "token" | "elision"` 与 `scope: Option<String>`（复用 `enclosing_symbol` 标注候选所属类/函数限定名）及首行预览。
- **防误写分级策略**：
  - `exact` 与 `indent`（相对缩进严格一致）：唯一命中直接执行。
  - `token` 与 `elision`：默认视为**弱证据**——即使仅命中 1 处，也不静默覆盖，而是签发单步确认票据（或 Edit Capsule），在回执中展示命中行号、所属 `scope` 与 diff 预览，让 Agent 一键 `forge_edit_choice` / `{capsuleId, reason}` 确认落盘，彻底消除“猜错位置还写进去”的风险。

---

### P1（中大型重构与写后自查闭环）

#### 2.4 多步联合消歧 Ticket
- **改造位置**：`rust_indexer/src/edit_tool.rs`、`src-ng/tools.ts`（`forge_edit_choice`）。
- **设计**：
  - 规划多文件/多步骤批次时，遇到歧义步骤**不立即提前返回**，继续收集同一批次内所有歧义步骤，统一打包进单张 Ticket（保存 `ambiguities: Vec<AmbiguityEntry>`，含 `fileIndex`, `stepIndex`, `tier`, `candidates`）。
  - `forge_edit_choice` 兼容旧格式（单歧义时 `"0"` / `"0,2"` / `"all"`），扩展支持多步映射：
    - 单文件多步：`"0:1;2:0,2"`（`stepIndex:candidateChoice`）
    - 多文件多步：`"0.0:1;1.2:all"`（`fileIndex.stepIndex:candidateChoice`）
  - 解决 Ticket 时仍强校验每文件原始 SHA-256 revision、Agent/Team 归属与工作区边界，一次往返完成整批原子落盘。

#### 2.5 提升批量事务与目录替换容量
- **改造位置**：`rust_indexer/src/edit_tool.rs`、`rust_indexer/src/replace_v2.rs`、`src-ng/tools-edit.ts`、`src-ng/tools.ts`。
- **调整**：
  - `MAX_FILES`：`10 → 64`（`forge_edit` / `forge_edit_lines` / `forge_replace` 同步开放；`forge_replace` 增加可选 `maxFiles`，默认 `20`，最大 `64`，避免误操作全仓）。
  - `MAX_STEPS`：`50 → 100`；新增单批总规划字节上限 `MAX_BATCH_BYTES = 32 MiB`，防止内存峰值失控。
  - 跨文件事务保持严格 `atomic`；单文件场景可按需评估是否开放 `bestEffort?: boolean`（默认 `false`）。

#### 2.6 写后影响反馈（`write_impact.rs`）
- **新增模块**：`rust_indexer/src/write_impact.rs`，挂载于 `edit_tool.rs` 提交成功后的回执构建阶段。
- **核心逻辑**（强时间预算保护：单次总预算 `<= 80ms`，超时直接跳过并在内部记为未完成，**绝不阻塞或导致写入失败**）：
  1. **导出变更波及**：
     - 对本次变更的支持语言文件，分别提取 `before` 与 `after` 的顶层导出符号集合（`name` + `signature`）。
     - 筛出被删除、重命名或签名发生变化的导出项（最多取前 3 项）。
     - 依托 [02-indexing-and-performance.md](./02-indexing-and-performance.md) 的 Trigram/符号索引（或有界文件扫描），定位引用这些导出符号的外部调用点（每项最多列出 3 个 `path:line`，标明是否精确导入匹配）。
  2. **波及测试提示**：
     - 结合两路轻量信号：① `graph` 反向依赖中命中测试路径约定（`tests/`、`__tests__/`、`scripts-ng/`、`*.test.*`、`*.spec.*`）的文件；② 与改动文件同 stem 的测试文件。
     - 最多列出 3 个最相关测试文件。
  3. **会话级冷却去重**：
     - 在 sidecar 内存维护 `(workspace, sorted_changed_paths, sorted_tests) -> Instant` LRU（上限 512，TTL 30 秒），避免 Agent 连续小修同一文件时反复刷屏相同测试提示。
  4. **回执呈现**：追加到 `notes`（如 `impact: export changed src/foo.ts#bar -> src/a.ts:14, src/b.ts:88` / `affected tests: tests/foo.test.ts`）。

---

### P2（按需扩展）

#### 2.7 可插拔外部语义校验器 Hook
- 不在 `dsh-forge` 中内置 ESLint/TS/Pylint 等重型 npm 依赖。
- 在 `src-ng/config.ts` 增加可选配置 `editValidator`（默认禁用）：允许用户按扩展名/项目配置外部持久化 NDJSON 校验命令（遵循 `{protocolVersion:1, filePath, before, after, beforeHash, afterHash} -> {state, introduced: [{line, col, severity, ruleId, message}]}`），仅在 `introduced` 新增 `error` 时按 `revertOnSyntaxError` 拦截。

#### 2.8 SFC 嵌入式脚本支持
- 依赖 [03-query-graph-and-languages.md](./03-query-graph-and-languages.md) 的 `sfc.rs` 原位剥壳层，自动让 `.vue` / `.svelte` / `.html` 享受上述精确语法门禁、符号窗口替换与 `body` 编辑。

---

## 3. 验证与回归清单

1. **基础编辑回归**：持续运行 Edit Capsule、语法差分、符号窗口、`body`、`nearLine` 与 SFC Unicode 编辑回归。
2. **语法门禁单测**：
   - 原文件已有 1 处旧语法错 + 编辑引入 1 处新语法错 → 必须拦截并准确报告新错行号；
   - 原文件已有 1 处旧语法错 + 编辑仅在上方插入 5 行合法代码（旧错行号顺移） → 不得误拦截；
   - 原文件已有 1 处旧语法错 + 编辑修复了该错 → 必须放行。
3. **定位与分级单测**：
   - `forge_edit` 带 `symbol` 窗口：文件内两处相同代码，限定 `symbol` 后零歧义一次成功；
   - `forge_edit_symbol` `scope:"body"`：保留原函数签名与前置 JSDoc；
   - `token` 层：行内多空格命中，但引号字符串内空格不同必须不命中；Python 跨缩进层必须不命中；弱证据默认进入确认态；
   - 多步联合消歧 Ticket：单批 2 个文件各 1 处歧义，1 次 `forge_edit_choice` 全解落盘；
   - `write_impact`：修改导出函数签名后回执出现调用方与关联测试，30s 内重复修改同一文件不再重复刷屏测试提示。
