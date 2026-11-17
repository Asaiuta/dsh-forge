# dsh-forge-ng 重写规格（forge-core v2 协议）

本文件是 ng 重写的唯一契约。所有实现（Rust / TS / 对比 harness）以此为准；偏离必须先改本文件。

## 0. 目标与量化基线（已实测，o200k_base）

| 指标 | 旧 forge | 目标 |
|---|---:|---:|
| 常驻 prompt（full 11 工具 + 引导） | 6,070 tok | ≤2,400 tok（4 常驻 + 引导） |
| 治理/稀有面 | 常驻 2,556 tok | prompt 外，discover 拉取 |
| 读 90 KiB 文件 | 2 页 / 24.5k tok | 2 页 / ≤21k tok（64 KiB 页幅） |
| grep 40 命中单文件 | 1,132 tok | ≤1,100 tok（格式不变，页幅 32 KiB） |
| grep 505 命中 10 文件 | ~9 页（8 KiB 页） | ~3 页（32 KiB 页） |
| 编辑 5 处收据 | 14 tok（summary） | 不变；新增 CAS 校验零加轮 |
| 跨文件编辑 | N 轮（单文件工具） | 1 轮（files+steps 批量） |
| 读→改 CAS | 无（仅 trace snapshotId） | 读回执带 revision，edit 可选校验，零加轮 |

## 1. 工具面（TS 壳注册，共 5 常驻 + 1 发现包）

> 当前常驻面为 **6 工具**：search/read/edit/file/symbols/govern；治理包再按需挂载4个工具。上表是重写初期目标，不代表当前实测；新增读取格式复用read入口，实际prompt成本须按当前schema和guidance重新计量。

常驻（retrieval 面）：

1. **forge_search** — `what: 'name'|'path'|'content'`。
   - `name`：模糊文件名（容错拼写、frecency）；`path`：glob 模式（globset 语义，`!` 排除）；`content`：fuzzy/plain/regex + `patterns`(2-16 字面量 OR)。
   - 共用：`path` 根约束、`outputMode: 'content'|'files_with_matches'|'count'|'summary'`、`beforeContext/afterContext`(0-20)、`limit`(默认 100，max 500)、`cursor`。
   - 语义移植自旧 ff_find/ff_glob/ff_grep：weakNameMatch 标注、glob 形状提示、缺席诊断（absence walk）、overlay 遮蔽（本会话写入优先于索引）。
   - 内容计数独立于每文件正文展示上限；`summary/count` 扫描到文件结束。`scanComplete`、`skipReasons`、`matchedObserved` 标明遍历/读取缺口；仅完整扫描返回 `matchedTotal`，兼容字段 `totalMatched` 在缺口时仅为已观察下界。正文展示截断须明确提示，不能冒充精确全量结果。
   - `multiline:true`（content + plain/regex）按整文件非重叠匹配计数，返回起止行/字节列；默认false仍按匹配行计数。上下文围绕起始/结束行，展示截断独立于完整计数。
2. **forge_read** — `path`(+`offset`/`limit`)、`path#Symbol`、`files:[{path,symbol?,startLine?,endLine?}]`(1-20)、`cursor`。
   - 普通 UTF-8 文件流式扫描：只保留有界页面，完整原始字节 SHA-256 与总行数仍扫描至 EOF；8 MiB 限制仅保留在 AST 符号读取，普通文本不受该物理文件上限限制。
   - 单文件 `format:auto|text|hex|csv|tsv|docx|pdf`：auto 按扩展名选择文档解析器，其他文件默认 text；hex 每行16字节。CSV/TSV 支持 `encoding:utf-8|utf-16le|utf-16be` 与 `header`；DOCX 读正文与表格坐标；PDF 读文字层，不含 OCR。文档 offset 为记录/段落/页的1基编号，输出明确单位和续页坐标。
   - 文档支持 `charOffset` 和可选 `revision`：超大记录返回JSON字符片段（`recordEncoding/index/charOffset/charEnd/recordComplete/text`），按nextOffset/nextCharOffset续读，拼接后仅在recordComplete时解析。文档value+rendered合计≤64 KiB；原文≤32 MiB，DOCX主XML/PDF单流解压≤64 MiB。
   - 批读逐项返回错误，成功邻居继续交付；错误 item 为 `{index,path,error:{code,message,recover}}`，不伪造 revision。游标绑定成功读取的内容版本，错误项可用原选择单独重试。`complete`仅指无续页，`successComplete`还要求累计`failed=0`。
   - 页幅：单文件 64 KiB、批读共享 32 KiB；行号 `N: `；行截断 2000 字符；`offset` 续读；回执含 `revision`(sha256)。
   - 渲染与旧 ff_read byte-equal（`<path>`/`<type>file</type>`/`<content>` 标签）。
3. **forge_edit** — 单文件：`steps`(1-50，find/replaceWith、start/end/text、after/text、start 删除) 或 `sourceSymbol`+`edit`+`content`；多文件：`files:[{path, steps}]`(1-10 文件)。
   - 保留：块匹配缩进容差、`expect` 漂移重锚 ±20 行、歧义票据、`receipt: 'summary'|'diff'`、语法错误拒绝、台账批次。
   - 新增：`revision`（可选，来自 forge_read 回执；不匹配→拒绝并回新 revision）。
   - `dryRun:true`复用真实计划器，返回preview/diff/wouldApply，不写文件/台账/外部状态快照，也不消耗票据。
   - 目录字面量替换：`path + pattern + replacement + glob? + maxReplacements?`，glob复用搜索规则；最多10个匹配文件，替换次数上限默认100、最大100000，超限整批拒绝。宿主先取目标/planRevision，再在目标锁内复核同一计划后事务提交；dryRun预览不要求写意图。
4. **forge_symbols** — `view: 'outline'|'definitions'|'references'`（移植 ff_symbols）。
5. **forge_file** — `stat|copy|create|remove|move`。stat只读返回revision/bytes/权限等；copy流式复制原始字节、源CAS、目标no-clobber并记台账。原子替换保留原文件权限/ACL，修改内容刷新mtime；copy使用源权限。平台不支持的元数据必须明确报告，不冒充完整保留。
6. **forge_govern**（发现包，discover 拉取）— `action: 'history'|'rollback'|'trace'|'project'`，参数即旧 ff_history/ff_rollback/ff_trace/ff_project 的并集。

发现协议（dsh-ops 0.5.0 语义）：常驻 schema 含 `forge_govern` 存根（~120 tok）；调用 `forge_govern {action:'discover'}` 或首次 governance 调用 → 宿主动态挂载完整 schema（DSH `tools_addition`），下一轮生效。挂载由 TS 壳完成，forge-core 不管。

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

// 治理（forge_govern 的后端）
{"id":N,"method":"history","pathContains"?,"batch"?,"limit"?}
{"id":N,"method":"rollback","batch"?|"latest":true|"throughBatch":N,"dryRun":true?,"revisionGuard"?}
{"id":N,"method":"trace","files":[...],"view":"dependencies|impact|ipc|exposes|ffi"}   // 移植 trace-queries 语义，tree-sitter 已在
{"id":N,"method":"project","action":"create|task|associate|report", ...}                // 移植 projects.ts，存储沿用旧格式
{"id":N,"method":"discover","query":"..."}                                             // 发现包目录（返回可用 action+参数摘要，≤1 KiB rendered）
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
- `src/tools.ts`：4+1 工具定义工厂——参数 schema（精简描述，目标常驻 schema ≤2,200 tok）、render 透传 sidecar 的 rendered、hygiene 校验（沿用旧 param-hygiene 思路：modeFrom/onlyIn/zeroMeansAbsent）。
- `src/discovery.ts`：forge_govern 存根 + discover 挂载。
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
- **旧 src 解耦**：write-gates.ts（withNativeWrite/withFileLock(s)/workdirOf）与 grep-shared.ts（GREP_MAX_MATCHES_PER_FILE/LINE_MAX_CHARS/GrepItem）从 core.ts 抽出，core 转发保持兼容；ledger/operations/projects/execution 重指向，http 闭包不再经 core.ts 引入 fff 检索引擎（lib/index.js 0 fff 引用）。
- **依赖未退役**：http/ledger 面合法携带旧校验/trace 栈（ledger-api 的验收记录 UI），闭包内 fff/tree-sitter/smol-toml/ignore 均被引用。彻底退役绑定 http 面重设计，见「遗留」。
- **命名**：package.json name=dsh-forge-ng；cordis.patch.yml 三行更名（dsh-forge-ng / -ng-http / -ng-harnessmm）；exports 去 types 条件（lib/types 为旧模块产物，stale）。
- **验证**：tsc（tsconfig-ng + 全仓）绿；smoke 含 fileops create→remove CAS 全链；mount-check 用假宿主加载构建产物断言 6 工具/引导段/状态命令/隐藏生命周期；对比 harness 双侧 20/20。
- **遗留**：① ~~发现包动态挂载~~ 已实现——宿主 `tools.register(def, { when })` 条件注册（dsh-tools lib/index.js:433/443/551，dsh-ops 0.5.0 discovery 同款机制），forge_govern 任意调用即选种、下一步生效、旧宿主自动回退存根转发；mount-check 验证门控翻转。② ~~fff 依赖~~ 已全 bundle 退役（query-memory/grep-shared/observedRead 抽取）；tree-sitter 懒加载依赖待 http 面重设计。③ ~~设置页旧键~~ 已适配 ng 键。④ fuzzy 语义为自建评分，在线质量待 eval-quality。⑤ 在线宿主验收（含 HarnessMM 四臂）待真实环境。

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
