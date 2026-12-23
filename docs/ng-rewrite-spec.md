# dsh-forge-ng 重写规格（forge-core v2 协议）

本文件是 ng 重写的唯一契约。所有实现（Rust / TS / 对比 harness）以此为准；偏离必须先改本文件。

## 0. 目标与量化基线（已实测，o200k_base）

| 指标 | 旧 forge | 目标 |
|---|---:|---:|
| 常驻 prompt（8 基础工具 + 引导） | 3,148 o200k tok | 当前值超出原 ≤2,400 tok 目标 |
| 扩展工具面 | 小型常驻发现入口 | `forge_discover` 按需加载 file_ops、governance、project、resolve 和 verify |
| 读 90 KiB 文件 | 2 页 / 24.5k tok | 2 页 / ≤21k tok（64 KiB 页幅） |
| grep 40 命中单文件 | 1,132 tok | ≤1,100 tok（格式不变，页幅 32 KiB） |
| grep 505 命中 10 文件 | ~9 页（8 KiB 页） | ~3 页（32 KiB 页） |
| 编辑 5 处收据 | 14 tok（summary） | 不变；新增 CAS 校验零加轮 |
| 跨文件编辑 | N 轮（单文件工具） | 1 轮（files+steps 批量） |
| 读→改 CAS | 无（仅 trace snapshotId） | 读回执带 revision，edit 可选校验，零加轮 |

## 1. strict Responses 工具面与按需发现

> 当前 NG 公开面以 Rust-first 的 `forge_query` 和统一 `forge_edit` 为核心。旧版独立工具名只在迁移记录、旧对比基线或历史测试中保留，不再注册到当前 NG 工具面。

常驻工具：

- `forge_query` 支持只读查询与 `stageEdit`。编辑步骤省略 `reason` 时尝试暂存审核胶囊，提供非空 `reason` 时经宿主写入检查和加锁后提交。普通查询的来源与变换见 [Query 规范](forge-query-v1.md)。
- `forge_edit` 支持文本、行号、符号、范围替换和审核胶囊。新建非空文本用 `revision="absent"` 和 `target="before:1"`。提交需要 `reason`，用 `written` 确认是否写入。
- `forge_bash` 在检测到 Bash 时注册。普通命令可用 `check` 归档进程、TAP 或 Cargo 结果。长输出通过按需的 `forge_bash_output` 续读。
- `forge_discover` 在支持 scoped registry 的宿主中按 Agent 激活扩展。`session/event` 的 `turn/end` 释放本轮注册的扩展，保留短版本引用和 Bash 输出续读能力。`step/end` 不影响准入。旧宿主没有 scoped registry 时静态注册这些扩展。

按需工具：

- `file_ops`：`forge_file`。
- `governance`：`forge_history`、`forge_rollback`。
- `project`：`forge_project`。
- `resolve` 提供 `forge_resolve`。收到歧义票据时自动加载，跨轮继续时可重新加载。
- `verify` 提供 `forge_verify`，用于 JS、Python 函数断言和单个指定的 Rust 测试，需要可用的 Bash 服务。

模型可见的读取、搜索、统计、大纲和编辑回执可以使用紧凑文本。SDK 的 `value` 保留原始字段和完整版本。出现截断、跳过或分页时须保留原因、已覆盖范围和续读信息。仅在完整扫描、完整页且无游标范围约束时，才能将直接计数简写为全量统计。

读取、搜索和文档读取都通过 `forge_query` 的 ProjectForge Pipeline DSL 完成（wire schema 仅 `query`、`reason`、`teamTaskId` 三个扁平字符串，由 `src-ng/query-dsl.ts` 编译为 Rust v2 `steps[]` IR）：

```json
{
  "query": "search([\"roadmap\", \"TODO\"], glob=\"*.md\", after=1, limit=20)"
}
```

`search("TODO")` 为单项查询，`search(["TODO", "FIXME"])` 或 `search(patterns=[...])` 为 2–16 个字面量 OR。`read("a.ts:1-30")`、`read(["a.ts:1-20", "b.ts#render"])` 支持单选与批读。`filter` 支持中缀表达式（`==` / `!=` / `~=` / `^=`）与 `exists(field)`。所有 JSON 工具参数遵循全值安全律并经 `param-hygiene` 无条件规范化（无 `fullyFilled` 门控），确保稀疏、strict-null、强制占位、对抗占位与混合补全五态上游均产出完全一致的 Rust RPC。

以下旧入口已从 NG 公开注册面移除：

`forge_search`、`forge_symbols`、`forge_read`、`forge_read_document`、`forge_trace`、`forge_edit_lines`、`forge_edit_symbol`、`forge_replace`、`forge_edit_choice`。

这些名称可以继续出现在旧协议示例、历史报告和迁移测试中，用于说明来源或验证不存在。它们不应出现在新的模型工具清单中。已经运行的 DSH 进程如果尚未重启或重载插件，仍可能显示旧 bundle 的工具清单。

引导段优先示范公开的批量 DSL，仅将依赖前一步结果的操作串联。内部步骤对象由宿主编译生成。内容搜索默认使用字面量，显式指定 `mode="fuzzy"` 或 `mode="regex"` 时沿用该模式。增加上下文不改变匹配条件。字面量列表逐词判断大小写。

## 2. forge-core（Rust sidecar，协议 v2）

基座：现有 `rust_indexer`（stdio JSON-lines，一请求一响应）。**保留现有方法不破坏**（parseBatch/findSymbols/traceFacts/textFacts/search——旧 TS 壳仍在用它），追加 v2 方法。crate 名不改（dsh_forge_indexer），二进制同路径。

新增模块与依赖：`sha2`（revision/CAS）、`similar`（diff hunks）或手写行 diff；其余复用（tree-sitter/globset/grep-*/ignore/rayon/serde）。

方法（每个都返回 `{v:2, rendered:String, value:Object}`——rendered 给模型，value 给客户端卡片和程序化调用；value 只含结构核，**禁止携带 rendered 文本副本**。例外：read 的 items[].text 是批读/符号读的数据本体，必须保留——"无文本副本"规则作用于 search/edit/govern 的 value）：

```jsonc
// 搜索（name/path/content 三合一）
{"id":N,"method":"search","what":"name|path|content","pattern":"...","patterns":["..2-16.."],
 "root":"/abs","rel":"sub/dir","globs":["**/*.ts","!vendor/**"],"mode":"fuzzy|plain|regex",
 "before":0,"after":0,"outputMode":"content|files_with_matches|count|summary",
 "limit":100,"cursor":"opaque|null","overlay":{"file":"sha256", ...}|null}
// -> value: {items:[{path,line?,col?,text,score?,frecency?,git?,context?:[{line,text}]}],
//            totalMatched, filesMatched?, mode, caseMode?, nextCursor?, notes:[String],
//            scanComplete, skipReasons, matchedObserved, matchedTotal?, pageComplete, displayTruncated}
// rendered: 分组格式（同文件 2+ 命中：首行 path，其后 "  N: text"；单命中 "path:line: text"）+ header notes
// 页幅：rendered ≤32 KiB（content），files/count/summary 列表 ≤32 KiB；cursor 翻页（引擎 cursor + 8 MiB 缓冲上限）

// 读（单文件/符号/批）
{"id":N,"method":"read","path":"/abs","offset":N?,"limit":N?}
{"id":N,"method":"read","files":[{"path":"/abs","symbol"?,"startLine"?,"endLine"?}]}
{"id":N,"method":"read","cursor":"opaque"}
// -> 文本/批读 value: {items:[{path,revision,startLine,endLine,total,fileLines,eof,displayTruncated,complete,capped?,offset?,end?,symbol?}
//                          | {index,path,error:{code,message,recover}}], complete, snapshot, failed?, pageComplete?, successComplete?}
// 单文件文档：format=auto|csv|tsv|docx|pdf, encoding?, header?, offset?, limit?, charOffset?, revision?
// -> {format,path,revision,bytes,total,complete,items:[记录/段落/页或JSON字符片段],notes,
//     columns?,encoding?,header?,nextOffset?,nextCharOffset?}
// 单文件二进制：公开format=hex转内部view=hex；每行16字节，snapshot为全文件原始SHA-256。
// 普通文本的 items[].text 不带行号或截断标记。complete 表示所选范围完整，eof 表示到达末行。
// rendered 单读带行号。批读首行列出交付、失败和续页状态，随后按选择顺序展示各片段。
// 单读正文最多 64 KiB，单行展示最多 2,000 字符。单步批读的 rendered 和序列化 value 各限 64 KiB，组合管道结果限 32 KiB。

// 编辑（单文件 steps / 多文件 files / 符号）
{"id":N,"method":"edit","path":"/abs","steps":[{...}],       // 或 files:[{path,steps}], 或 sourceSymbol+edit+content
 "revision":"sha256|null","reason":"...","receipt":"summary|diff","expectReanchor":true}
// -> value: {status:'ok'|'ticket'|'error'|'preview'|'staged'|'ambiguous', written, batch?, applied, skipped?, files?:[{path,revision,changed}],
//            ticket?, candidates?, diff?:{hunks:[{path,header,lines:[{kind:'-|+| ',text}]}], complete, total}, notes}
// rendered: summary = "applied N step(s) — batch #B in the ledger"(+仅异常步骤行)；
//           diff = 追加 hunk 块；ticket = "ambiguous target — nothing written; ticket T..." + candidates
// 语义移植自旧 src/edit-engine.ts + tools-edit.ts：块匹配（缩进容差）、漂移重锚、票据、语法检查（tree-sitter parse，错误→拒绝）、
//            台账沿用旧存储布局 ${dataDir}/snapshots/<workspaceKey>/（ledger.jsonl + blobs/<sha>.gz），旧客户端 UI 可读

// 守卫（CAS 原语，读/编辑/回滚共用）
{"id":N,"method":"guard","checks":[{"path":"/abs","sha256":"..."}]}
// -> value: {ok:bool, mismatches:[{path,expected,actual}]}

// 治理工具的后端
{"id":N,"method":"history","pathContains"?,"batch"?,"limit"?}
{"id":N,"method":"rollback","batch"?|"latest":true|"throughBatch":N,"dryRun":true?,"revisionGuard"?}
{"id":N,"method":"trace","files":[...],"view":"dependencies|impact|ipc|exposes|ffi"}   // 移植 trace-queries 语义，tree-sitter 已在
```

通用规则：
- 所有路径输入绝对路径（TS 壳负责 resolve），输出相对 workspace root。
- 错误：`{v:2, error:{code:'EPAGE'|'ECURSOR'|'EREV'|'EAMBIG'|'ESYNTAX'|'EIO'|'EPARAM', message, recover: String}}`，**返回值不抛异常**（rendered 给一行 `error: CODE: message` + recover 提示）。
- 游标保存在进程内，有效期 30 分钟，总缓冲上限 8 MiB。只读管道通过响应预算与工作区一致性检查后才消费旧游标和发布后续游标。写计划保持一次性消费。
- 字节预算计数 UTF-8 序列化后字节（含行号前缀），与旧 output-budget.ts 一致；单行超预算→该行 2000 字符截断；仍超→抛 EPAGE 带 recover。
- rendered 的结尾 footer 语义与旧实现一致（"(End of file - total N lines)" / "(Showing lines X-Y of Z. Use offset=...)" / "[Notice: ...]"风格沿用旧 note 格式）。

## 3. TS 壳（新 src/，目标 ≤2,000 行）

- 工具路由配置 `preferForgeTools` 默认开启：可逆地隐藏重叠的OPS基础读取入口（ops_inspect_local_file/ops_read_files）；保留有独有搜索控制、排序、完整stat字段、范围或写入能力的OPS入口。replacement不可用或provider不兼容时自动恢复；`hideBuiltinTools`仍独立控制宿主基础工具。
- `deduplicateReads`默认开启：仅 Native `forge_query` 的最终 `read` 正文投影去重，实际权限检查、I/O 与结构化 value 不跳过。只有原完整正文及可信 tool-call/result 坐标仍存在于当前模型请求，且本次新读正文/参数/工作区一致，才输出带 revision/续页信息的引用；上下文压缩、模式变化、PTC、失败、缺少宿主证据时返回全文。

> 分阶段：壳先落 `src-ng/` 暂存目录 + `build-ng.mjs` 产 `lib-ng/`，旧 `src/` 与 `build.mjs` 在对比验收通过前保持原样可构建；cutover（替换 build 入口与 manifest）是验收后的独立步骤。

- `src/index.ts`：bundle patch 生命周期（沿用旧 cordis.patch.yml 形态），注册 5 工具 + 引导段 + http/config 入口。
- `src/sidecar.ts`：spawn forge-core，JSON-lines 客户端（改自旧 indexer-client.ts 的传输层，去协议适配）。
- `src-ng/tools.ts`、`src-ng/tools-file-ops.ts`：8 个基础工具定义工厂；`src-ng/govern-pack.ts` 提供三个治理工具。参数 schema、引导和 Rust 方法须保持同一字段与动作面。
- `src-ng/govern-pack.ts` 提供三个治理工具。
- `src/config.ts`、`src/status.ts`：沿用旧实现裁剪。
- 保留不动：`src/client/`（设置页和台账 UI）、`cordis.patch.yml`（主插件与 HTTP 路由）。
- 删除：旧工具面实现（tools-*.ts 中被替代者）、overlay/absence TS 版（逻辑移入 Rust）、ast.ts/astWorker（tree-sitter WASM 退役，Rust 接管）。
- fff-node 依赖退役：检索全走 sidecar（name/path/content 均已具备）；global-index(Everything) 移入 Rust（可选方法 `search.what=name&backend=everything`，Windows only，失败回退 sidecar 自身）。

## 4. 对比 harness（tools/ng-compare.mjs）

- 旧侧：从母仓库 `D:\AI\dsh-plugins\dsh-forge\lib\`（或 src transform-types）加载真实工厂 + 真实 FinderPool（fff），工作区固定为 dsh-forge-ng 仓库自身（371 文件语料）。
- 新侧：spawn forge-core 二进制，直接走协议 v2（绕过 TS 壳，测的是引擎）。
- 场景矩阵（每场景记录：capability pass/fail、rendered 字节、o200k tok、调用次数）：
  1. fuzzy 名称命中/弱命中标注 2. path glob 含排除 3. content fuzzy/plain/regex/multi(2 字面量) 4. 输出四态 content/files/count/summary 5. 空页缺席诊断 6. overlay 新鲜度（写后即搜）7. 单文件读整读/续读 8. 符号读 9. 批读 10. 单文件 5 处编辑 11. 多文件编辑 12. 漂移重锚（expect ±20 行）13. 歧义票据 14. CAS 拒绝（revision 不符）15. 语法错误拒绝 16. history 查询 17. rollback dryRun+执行 18. trace dependencies 19. 页幅/cursor 翻页边界 20. prompt 面（promptSurface 双方各跑）
- 输出：markdown 对比表 + JSON 明细。token 计量复用 js-tiktoken o200k_base。

## 5. Cutover 记录（2026-11-14 已执行）

- **当前构建**由 `build.mjs` 输出两个宿主入口 `lib/index.js` 和 `lib/http-plugin.js`，分别来自 `src-ng/index.ts` 和 `src/http-plugin.ts`。浏览器入口为 `lib/client.js`。
- **自包含**：src-ng 停止导入 ../src——exec.ts（ForgeExec/workdirOf）+ host/param-hygiene/execution/presentation 替代（presentation 层按无 ledger 依赖裁剪）+ builtin-writes 移植（replacements → forge_*，固定全量隐藏）。
- **旧 src 解耦**：write-gates.ts（withNativeWrite/withFileLock(s)/workdirOf）与 grep-shared.ts（GREP_MAX_MATCHES_PER_FILE/LINE_MAX_CHARS/GrepItem）从 core.ts 抽出，core 转发保持兼容；ledger/operations/execution 重指向，http 闭包不再经 core.ts 引入 fff 检索引擎（lib/index.js 0 fff 引用）。
- **依赖未退役**：http/ledger 面合法携带旧校验/trace 栈（ledger-api 的验收记录 UI），闭包内 fff/tree-sitter/smol-toml/ignore 均被引用。彻底退役绑定 http 面重设计，见「遗留」。
- **命名**沿用包名 `dsh-forge-ng`。`cordis.patch.yml` 只注册主插件 `dsh-forge-ng` 与路由 `dsh-forge-ng-http`。
- **验证**：tsc（tsconfig-ng + 全仓）绿；smoke 含 fileops create→remove CAS 全链；mount-check 用假宿主加载构建产物断言 9 工具/引导段/状态命令/隐藏生命周期；对比 harness 双侧 20/20。
- **遗留**：可选工具由 `forge_discover` capability packs 控制；mount-check 覆盖宿主 step admission 与 strict wire schema。~~fff 依赖~~ 已全 bundle 退役（query-memory/grep-shared/observedRead 抽取）。tree-sitter 懒加载依赖待 http 面重设计。~~设置页旧键~~ 已适配 ng 键。fuzzy 语义为自建评分，在线质量待 eval-quality。在线宿主验收待真实环境。

## 6. 验证纪律

- 按风险定向验证：Rust 的事务/回滚/分页用例，加真实 SDK 的 snapshot、输出 schema、render 和宿主读写集成；不以假宿主挂载或引擎直连代替端到端行为。
- 对比任务必须等价，calls 与模型轮次分开，o200k 离线计数与供应商 usage 分开；常驻与发现包加载后的 prompt 分开。性能目标需要同任务实测，不能仅凭场景 pass 推导。

## 7. 2026-11-15 审查修订

- 相对目录经宿主 `workingDirectory.ensure` 按调用解析；`requests.ts` 在真实 RPC 周围消费宿主观察和写锁。票据目标与回滚预览在同一次工具执行内获取，不增加模型往返。
- `files[].revision` 优先于顶层 revision；重复目标写前拒绝。文件事务在后续写入或台账失败时逆序恢复已完成写入，恢复失败明确报告；不承诺进程强杀/掉电恢复。
- `throughBatch` 对边界前未入账的原有文件使用首条后续记录的 before。回滚预览含 `planRevision`，内部执行可用 `expectedPlan` 固定预览内容。
- SDK snapshot 会改变 value 对象身份；TS 宿主包装在执行时捕获精简 render，按调用参数及结构结果关联最终投影。成功写入、票据、批读、聚合搜索的输出 schema 与 Rust 响应一致。
- search 的 name/path/content 均遵守最终 rendered 32 KiB，并在正文带 nextCursor。单步批读分别计算正文和序列化 value 的字节数，各限 64 KiB，预留来源元数据空间并计入 JSON 转义、revision 和 cursor。单读 64 KiB 包含页脚和 revision。
- cursor 单项超 8 MiB 在发出之前拒绝；可继续结果在入库前完成容量淘汰。续页不重新遍历目录。批读保持源内容 hash 的失效校验。
- symbols 后端提供 outline、精确定义和带词法边界的引用候选；候选包含声明、注释和字符串，不声称解析绑定与别名。
- sidecar 监听进程退出/管道关闭，清理所有 pending/timer；下次调用启动新进程，不重放旧请求。发送前已取消的请求不执行，已发送的写操作等待结果以维持宿主锁。
- `pnpm run build:indexer` 安装到 `rust_indexer/bin`；自动发现优先该路径，并按平台选择可执行文件名。`pnpm test` 运行 NG 的真实 SDK 定向回归，旧套件保留为 `test:legacy`。
