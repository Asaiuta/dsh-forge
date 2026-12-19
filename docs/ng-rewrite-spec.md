# dsh-forge-ng 重写规格（forge-core v2 协议）

本文件是 ng 重写的唯一契约。所有实现（Rust / TS / 对比 harness）以此为准；偏离必须先改本文件。

## 0. 目标与量化基线（已实测，o200k_base）

| 指标 | 旧 forge | 目标 |
|---|---:|---:|
| 常驻 prompt（8 基础工具 + 引导） | 3,148 o200k tok | 当前值超出原 ≤2,400 tok 目标 |
| 扩展工具面 | 小型常驻发现入口 | `forge_discover` 按需准入 documents / symbol_edit / file_ops / governance packs |
| 读 90 KiB 文件 | 2 页 / 24.5k tok | 2 页 / ≤21k tok（64 KiB 页幅） |
| grep 40 命中单文件 | 1,132 tok | ≤1,100 tok（格式不变，页幅 32 KiB） |
| grep 505 命中 10 文件 | ~9 页（8 KiB 页） | ~3 页（32 KiB 页） |
| 编辑 5 处收据 | 14 tok（summary） | 不变；新增 CAS 校验零加轮 |
| 跨文件编辑 | N 轮（单文件工具） | 1 轮（files+steps 批量） |
| 读→改 CAS | 无（仅 trace snapshotId） | 读回执带 revision，edit 可选校验，零加轮 |

## 1. strict Responses 工具面与按需发现

> 常驻 8 个原会话实际使用的 Forge 工具、可用时的 Bash 与小型 `forge_discover`。文档读取、符号编辑、文件操作和治理工具由 capability pack 延迟准入。

`forge_discover {packs:["documents","symbol_edit","file_ops","governance"]}` 只做工具准入、不执行文件或治理操作。0.3 宿主的 scoped registry（`visible(scope)`/`names(scope)`）下，常驻面先只注册 discover stub 与常驻工具；discover 调用成功时把所选 pack 的工具注册进调用者 Agent 作用域，下一个模型步骤可见，其他 Agent 不受影响，Agent 销毁后随作用域释放。缺少 scoped registry 的旧宿主静态注册所有扩展。

初始常驻项：search/read/edit/edit_lines/replace/edit_choice/symbols、可用时的 bash 和 forge_discover。`file_ops` pack 激活后 `forge_file` 替换内置 write；未激活时保留原生 write。schema 成本按 strict wire projection 计量。

常驻（retrieval 面）：

1. **forge_search** — `what: 'name'|'path'|'content'`。
   - `name`：模糊文件名（容错拼写、frecency）；`path`：glob 模式（globset 语义，`!` 排除）；`content`：fuzzy/plain/regex + `patterns`(2-16 字面量 OR)。
   - 共用：`path` 根约束、`outputMode: 'content'|'files_with_matches'|'count'|'summary'`、`beforeContext/afterContext`(0-20)、`limit`(默认 100，max 500)、`cursor`。
   - 语义移植自旧 ff_find/ff_glob/ff_grep：weakNameMatch 标注、glob 形状提示、缺席诊断（absence walk）、overlay 遮蔽（本会话写入优先于索引）。
   - 内容计数独立于每文件正文展示上限；`summary/count` 扫描到文件结束。`scanComplete`、`skipReasons`、`matchedObserved` 标明遍历/读取缺口；仅完整扫描返回 `matchedTotal`，兼容字段 `totalMatched` 在缺口时仅为已观察下界。正文展示截断须明确提示，不能冒充精确全量结果。
   - `multiline:true`（content + plain/regex）按整文件非重叠匹配计数，返回起止行/字节列；默认false仍按匹配行计数。上下文围绕起始/结束行，展示截断独立于完整计数。
2. **forge_read** — `path`(+`offset`/`limit`)、`path#Symbol`、`symbol`、`format:text|hex`、`files:[{path,symbol?,startLine?,endLine?}]`(1-20)、`cursor`。Symbol 与行范围互斥；hex 只接受单路径读取。
   - 普通 UTF-8 文件流式扫描：只保留有界页面，完整原始字节 SHA-256 与总行数仍扫描至 EOF；8 MiB 限制仅保留在 AST 符号读取，普通文本不受该物理文件上限限制。
   - `forge_read` 只读取文本、符号或 hex；hex 每行 16 字节。CSV、TSV、DOCX 与 PDF 由 `forge_read_document` 处理。
2a. **forge_read_document** — 单个 CSV、TSV、DOCX 或 PDF；`encoding/headerMode` 仅作用于 CSV/TSV，文档读取可带 `revision`、`charOffset`、`offset`、`limit`。
   - CSV/TSV 支持 `encoding:auto|utf-8|utf-16le|utf-16be` 与 `headerMode:first-row-header|no-header`。DOCX 读正文与表格坐标。PDF 读文字层。文档 offset 从 1 开始，按记录、段落或页计数。
   - 文档支持 `charOffset` 和可选 `revision`：超大记录返回JSON字符片段（`recordEncoding/index/charOffset/charEnd/recordComplete/text`），按nextOffset/nextCharOffset续读，拼接后仅在recordComplete时解析。文档value+rendered合计≤64 KiB；原文≤32 MiB，DOCX主XML/PDF单流解压≤64 MiB。
   - 批读逐项返回错误，成功邻居继续交付；错误 item 为 `{index,path,error:{code,message,recover}}`，不伪造 revision。游标绑定成功读取的内容版本，错误项可用原选择单独重试。`complete`仅指无续页，`successComplete`还要求累计`failed=0`。
   - 页幅：单文件 64 KiB、批读共享 32 KiB；行号 `N: `；行截断 2000 字符；`offset` 续读；回执含 `revision`(sha256)。
   - 渲染与旧 ff_read byte-equal（`<path>`/`<type>file</type>`/`<content>` 标签）。
3. **编辑工具** — 每个工具只暴露一种定位语言，新增内容统一为 `text`。不用对象联合schema：当前部署的provider strict转换器拒绝 `oneOf` 和对象/数组联合。
   - **forge_edit**：`files:[{path,steps:[{find,text}],revision?}]`，单文件也用一项数组。`match:block|literal|inline` 是唯一匹配开关；空text删除匹配。
   - **forge_edit_lines**：`files:[{path,steps:[{target,text,expect?}],revision?}]`。target为绝对含端点的 `lines:10-20`、单行 `lines:10`，或插入位置 `before:10`。空text删除范围，插入要求非空。expect漂移重锚 ±20 行。
   - **forge_edit_symbol**：`path,symbol,operation,text?,revision?`；operation为replace/delete/insert_before/insert_after。替换和插入要求非空text，删除省略text；插入自动保持定义之间的换行。
   - 文本/行号批次1–10文件，每文件1–50步骤，全部指向原始快照，整批CAS、语法保护和事务提交；混合定位的修改应先统一到同一种定位语言。符号编辑处理单个定义。
   - 保留块匹配缩进容差、歧义票据、`receipt: 'summary'|'diff'`、台账和DSH权限/任务署名。默认保护语法，`allowSyntaxErrors:true` 可显式放行；revision来自forge_read，不匹配拒绝整批。
   - `dryRun:true`复用真实计划器，返回preview/diff/wouldApply，不写文件/台账/外部状态快照，也不消耗票据。
4. **forge_replace** — `path + pattern + replacement`，可选 `glob/maxReplacements/dryRun/reason`；只处理字面量范围替换。glob复用搜索规则；最多10个匹配文件，替换次数上限默认100、最大100000，超限整批拒绝。宿主先取目标/planRevision，再在目标锁内复核同一计划后事务提交；dryRun预览不要求写意图。
5. **forge_edit_choice** — `ticket + choice + receipt?`，只回复歧义票据；Agent、Team task、工作区与源 revision 仍由原票据绑定。
6. **forge_symbols** — `view: 'outline'|'definitions'|'references'`（移植 ff_symbols）。
7. **forge_file** — `stat|copy|create|remove|move|copy_code|move_code|recover`。stat只读返回revision/bytes/权限等；copy流式复制原始字节、源CAS、目标no-clobber并记台账。copy/remove/move需要源revision；copy/create/remove/move/copy_code/move_code需要reason，stat和recover不需要。原子替换保留原文件权限/ACL，修改内容刷新mtime；copy使用源权限。平台不支持的元数据必须明确报告，不冒充完整保留。
   - `copy_code` 和 `move_code` 使用一个 `destinationAnchor`（`after:<line>`、`before:<line>`、`afterSymbol:<name>` 或 `beforeSymbol:<name>`），并提供 `sourceSymbol` 或 `fromLines`。`after:0` 定位文件开头。
8. **治理工具** — `governance` pack 激活后注册 `forge_history`、`forge_rollback`、`forge_trace`。history 支持路径、关键词和 DSH Team/Agent 署名筛选，所有历史查询和回滚均限定当前会话及其子代理。回滚要求 `rollbackMode`、`target`、`reason`，apply 还需预览返回的 `planRevision`。依赖追踪只接收 `files`。

引导段（systemPrompt section）：bullet 风格，目标 ≤200 tok，含路由规则（路径模式→forge_search what=path；定义已知→forge_read path#Symbol；普通正则→内置 grep 若可见）。

## 2. forge-core（Rust sidecar，协议 v2）

基座：现有 `rust_indexer`（stdio JSON-lines，一请求一响应）。**保留现有方法不破坏**（parseBatch/findSymbols/traceFacts/textFacts/search——旧 TS 壳仍在用它），追加 v2 方法。crate 名不改（dsh_forge_indexer），二进制同路径。

新增模块与依赖：`sha2`（revision/CAS）、`similar`（diff hunks）或手写行 diff；其余复用（tree-sitter/globset/grep-*/ignore/rayon/serde）。

方法（每个都返回 `{v:2, rendered:String, value:Object}`——rendered 给模型，value 给客户端卡片/EDG 条件；value 只含结构核，**禁止携带 rendered 文本副本**。例外：read 的 items[].text 是批读/符号读的数据本体，必须保留——"无文本副本"规则作用于 search/edit/govern 的 value）：

```jsonc
// 搜索（name/path/content 三合一）
{"id":N,"method":"search","what":"name|path|content","pattern":"...","patterns":["..2-16.."],
 "root":"/abs","rel":"sub/dir","globs":["**/*.ts","!vendor/**"],"mode":"fuzzy|plain|regex",
 "before":0,"after":0,"outputMode":"content|files_with_matches|count|summary",
 "limit":100,"cursor":"opaque|null","overlay":{"file":"sha256", ...}|null}
// -> value: {items:[{path,line?,col?,text,score?,frecency?,git?,context?:[{line,text}]}],
//            totalMatched, filesMatched?, nextCursor?, notes:[String],
//            scanComplete, skipReasons, matchedObserved, matchedTotal?, pageComplete, displayTruncated}
// rendered: 分组格式（同文件 2+ 命中：首行 path，其后 "  N: text"；单命中 "path:line: text"）+ header notes
// 页幅：rendered ≤32 KiB（content），files/count/summary 列表 ≤32 KiB；cursor 翻页（引擎 cursor + 8 MiB 缓冲上限）

// 读（单文件/符号/批）
{"id":N,"method":"read","path":"/abs","#":"Symbol"?,        // 或
 "files":[{"path":"/abs","symbol"?,"startLine"?,"endLine"?}],"offset":N?,"limit":N?}
// -> 文本/批读 value: {items:[{path,revision,startLine,endLine,total,complete,capped?,offset?,end?,symbol?}
//                          | {index,path,error:{code,message,recover}}], complete, snapshot, failed?, successComplete?}
// 单文件文档：format=auto|csv|tsv|docx|pdf, encoding?, header?, offset?, limit?, charOffset?, revision?
// -> {format,path,revision,bytes,total,complete,items:[记录/段落/页或JSON字符片段],notes,
//     columns?,encoding?,header?,nextOffset?,nextCharOffset?}
// 单文件二进制：公开format=hex转内部view=hex；每行16字节，snapshot为全文件原始SHA-256。
//    单文件 items[0].text 携带编号行文本（模型经由 rendered，value.text 仅批读片段需要——见下）
// rendered: 单文件 = <path>/<type>file</type>/<content>+text+footer；批读 = "path L1-50 [0:2345/2345]\n<text>" ×N + [complete|cursor 行]
// 页幅：单文件 rendered ≤64 KiB；批读 rendered+value 合计 ≤32 KiB；行截断 2000 chars（截断文案与旧 ff_read 逐字一致）

// 编辑（单文件 steps / 多文件 files / 符号）
{"id":N,"method":"edit","path":"/abs","steps":[{...}],       // 或 files:[{path,steps}], 或 sourceSymbol+edit+content
 "revision":"sha256|null","reason":"...","receipt":"summary|diff","expectReanchor":true}
// -> value: {status:'ok'|'ticket'|'error', batch, applied, skipped, files:[{path,revision,changed}],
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
- cursor：进程内 HashMap，30 min TTL，8 MiB 总缓冲；SEARCH_STALE 语义——root/查询参数变化即失效并在 error 里明说。
- 字节预算计数 UTF-8 序列化后字节（含行号前缀），与旧 output-budget.ts 一致；单行超预算→该行 2000 字符截断；仍超→抛 EPAGE 带 recover。
- rendered 的结尾 footer 语义与旧实现一致（"(End of file - total N lines)" / "(Showing lines X-Y of Z. Use offset=...)" / "[Notice: ...]"风格沿用旧 note 格式）。

## 3. TS 壳（新 src/，目标 ≤2,000 行）

- 工具路由配置 `preferForgeTools` 默认开启：可逆地隐藏重叠的OPS基础读取入口（ops_inspect_local_file/ops_read_files）；保留有独有搜索控制、排序、完整stat字段、范围或写入能力的OPS入口。replacement不可用或provider不兼容时自动恢复；`hideBuiltinTools`仍独立控制宿主基础工具。
- `deduplicateReads`默认开启：仅Native forge_read最终正文投影去重，实际权限检查、I/O与结构化value不跳过。只有原完整正文及可信tool-call/result坐标仍存在于当前模型请求，且本次新读正文/参数/工作区一致，才输出带revision/续页信息的引用；上下文压缩、模式变化、PTC、失败、缺少宿主证据时返回全文。

> 分阶段：壳先落 `src-ng/` 暂存目录 + `build-ng.mjs` 产 `lib-ng/`，旧 `src/` 与 `build.mjs` 在对比验收通过前保持原样可构建；cutover（替换 build 入口与 manifest）是验收后的独立步骤。

- `src/index.ts`：bundle patch 生命周期（沿用旧 cordis.patch.yml 形态），注册 5 工具 + 引导段 + http/config 入口。
- `src/sidecar.ts`：spawn forge-core，JSON-lines 客户端（改自旧 indexer-client.ts 的传输层，去协议适配）。
- `src-ng/tools.ts`、`src-ng/tools-file-ops.ts`：8 个基础工具定义工厂；`src-ng/govern-pack.ts` 提供三个治理工具。参数 schema、引导和 Rust 方法须保持同一字段与动作面。
- `src-ng/govern-pack.ts` 提供三个治理工具。
- `src/config.ts`、`src/status.ts`：沿用旧实现裁剪。
- 保留不动：`src/client/`（台账 UI）、`src/harnessmm*.ts`（独立入口）、`cordis.patch.yml`（裁剪注释）。
- 删除：旧工具面实现（tools-*.ts 中被替代者）、overlay/absence TS 版（逻辑移入 Rust）、ast.ts/astWorker（tree-sitter WASM 退役，Rust 接管）。
- fff-node 依赖退役：检索全走 sidecar（name/path/content 均已具备）；global-index(Everything) 移入 Rust（可选方法 `search.what=name&backend=everything`，Windows only，失败回退 sidecar 自身）。

## 4. 对比 harness（tools/ng-compare.mjs）

- 旧侧：从母仓库 `D:\AI\dsh-plugins\dsh-forge\lib\`（或 src transform-types）加载真实工厂 + 真实 FinderPool（fff），工作区固定为 dsh-forge-ng 仓库自身（371 文件语料）。
- 新侧：spawn forge-core 二进制，直接走协议 v2（绕过 TS 壳，测的是引擎）。
- 场景矩阵（每场景记录：capability pass/fail、rendered 字节、o200k tok、调用次数）：
  1. fuzzy 名称命中/弱命中标注 2. path glob 含排除 3. content fuzzy/plain/regex/multi(2 字面量) 4. 输出四态 content/files/count/summary 5. 空页缺席诊断 6. overlay 新鲜度（写后即搜）7. 单文件读整读/续读 8. 符号读 9. 批读 10. 单文件 5 处编辑 11. 多文件编辑 12. 漂移重锚（expect ±20 行）13. 歧义票据 14. CAS 拒绝（revision 不符）15. 语法错误拒绝 16. history 查询 17. rollback dryRun+执行 18. trace dependencies 19. 页幅/cursor 翻页边界 20. prompt 面（promptSurface 双方各跑）
- 输出：markdown 对比表 + JSON 明细。token 计量复用 js-tiktoken o200k_base。

## 5. Cutover 记录（2026-11-14 已执行）

- **构建**：build.mjs 入口裁至 3 个（src-ng/index.ts → lib/index.js；http/harnessmm 保留旧 src），entryNames 拍平；旧 per-module 入口（旧测试直连用）随对比 harness 的存在一并退役。
- **自包含**：src-ng 停止导入 ../src——exec.ts（ForgeExec/workdirOf）+ host/param-hygiene/execution/presentation 替代（presentation 层按无 ledger 依赖裁剪）+ builtin-writes 移植（replacements → forge_*，固定全量隐藏）。
- **旧 src 解耦**：write-gates.ts（withNativeWrite/withFileLock(s)/workdirOf）与 grep-shared.ts（GREP_MAX_MATCHES_PER_FILE/LINE_MAX_CHARS/GrepItem）从 core.ts 抽出，core 转发保持兼容；ledger/operations/execution 重指向，http 闭包不再经 core.ts 引入 fff 检索引擎（lib/index.js 0 fff 引用）。
- **依赖未退役**：http/ledger 面合法携带旧校验/trace 栈（ledger-api 的验收记录 UI），闭包内 fff/tree-sitter/smol-toml/ignore 均被引用。彻底退役绑定 http 面重设计，见「遗留」。
- **命名**：package.json name=dsh-forge-ng；cordis.patch.yml 三行更名（dsh-forge-ng / -ng-http / -ng-harnessmm）；exports 去 types 条件（lib/types 为旧模块产物，stale）。
- **验证**：tsc（tsconfig-ng + 全仓）绿；smoke 含 fileops create→remove CAS 全链；mount-check 用假宿主加载构建产物断言 9 工具/引导段/状态命令/隐藏生命周期；对比 harness 双侧 20/20。
- **遗留**：可选工具由 `forge_discover` capability packs 控制；mount-check 覆盖宿主 step admission 与 strict wire schema。~~fff 依赖~~ 已全 bundle 退役（query-memory/grep-shared/observedRead 抽取）。tree-sitter 懒加载依赖待 http 面重设计。~~设置页旧键~~ 已适配 ng 键。fuzzy 语义为自建评分，在线质量待 eval-quality。在线宿主验收（含 HarnessMM 四臂）待真实环境。

## 6. 验证纪律

- 按风险定向验证：Rust 的事务/回滚/分页用例，加真实 SDK 的 snapshot、输出 schema、render 和宿主读写集成；不以假宿主挂载或引擎直连代替端到端行为。
- 对比任务必须等价，calls 与模型轮次分开，o200k 离线计数与供应商 usage 分开；常驻与发现包加载后的 prompt 分开。性能目标需要同任务实测，不能仅凭场景 pass 推导。

## 7. 2026-11-15 审查修订

- 相对目录经宿主 `workingDirectory.ensure` 按调用解析；`requests.ts` 在真实 RPC 周围消费宿主观察和写锁。票据目标与回滚预览在同一次工具执行内获取，不增加模型往返。
- `files[].revision` 优先于顶层 revision；重复目标写前拒绝。文件事务在后续写入或台账失败时逆序恢复已完成写入，恢复失败明确报告；不承诺进程强杀/掉电恢复。
- `throughBatch` 对边界前未入账的原有文件使用首条后续记录的 before。回滚预览含 `planRevision`，内部执行可用 `expectedPlan` 固定预览内容。
- SDK snapshot 会改变 value 对象身份；TS 宿主包装在执行时捕获精简 render，按调用参数及结构结果关联最终投影。成功写入、票据、批读、聚合搜索的输出 schema 与 Rust 响应一致。
- search 的 name/path/content 均遵守最终 rendered 32 KiB，并在正文带 nextCursor。批读正文与 value 合计 32 KiB，计入 JSON 转义、revision 和 cursor；单读 64 KiB 包含页脚和 revision。
- cursor 单项超 8 MiB 在发出之前拒绝；可继续结果在入库前完成容量淘汰。续页不重新遍历目录。批读保持源内容 hash 的失效校验。
- symbols 后端提供 outline、精确定义和带词法边界的引用候选；候选包含声明、注释和字符串，不声称解析绑定与别名。
- sidecar 监听进程退出/管道关闭，清理所有 pending/timer；下次调用启动新进程，不重放旧请求。发送前已取消的请求不执行，已发送的写操作等待结果以维持宿主锁。
- `pnpm run build:indexer` 安装到 `rust_indexer/bin`；自动发现优先该路径，并按平台选择可执行文件名。`pnpm test` 运行 NG 的真实 SDK 定向回归，旧套件保留为 `test:legacy`。
