# dsh-forge-ng

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Node.js](https://img.shields.io/badge/Node.js-%5E22.19%20%7C%7C%20%3E%3D24-brightgreen.svg)](https://nodejs.org)
[![DeepSeek Harness](https://img.shields.io/badge/DSH-%3E%3D0.2.0--rc.2-orange.svg)](https://github.com/deepseek-ai)

[dsh-forge](https://github.com/Asaiuta/dsh-forge) 的 Rust-first 重写：检索与施工治理引擎整体下沉到 **forge-core sidecar**（Rust, stdio JSON-lines 协议 v2），TS 壳只剩传输与注册。旧版的 fff 检索与 tree-sitter WASM 双引擎被单一 Rust 引擎取代。prompt 成本按常驻工具和延迟加载的 capability packs 分别离线计量；具体数值依当前 schema 与指导文本而变。

> **状态** 重写验证版（基于 dsh-forge v0.2.0 脏树快照 + 全场景对比） · 未发布 npm · MIT · Node `^22.19 || >=24`、DSH `>=0.2.0-rc.2`、仅构建时需要 Rust 1.89 或更高版本

## 架构

| 层次 | 职责 | 实现 |
|---|---|---|
| forge-core | 搜索/读取/编辑/守卫/台账/治理的**全部语义与字节预算** | Rust sidecar（`rust_indexer/`，11 语言 tree-sitter、globset、grep-regex、rayon），事务/分页定向单测 |
| TS 壳 | 常驻工具负责查询、编辑、命令执行和宿主适配。`forge_discover` 按 Agent 加载扩展 | `src-ng/`，主 bundle 零 fff 依赖 |
| 台账/设置 UI | 施工线、操作记录、Git 与插件设置 | 沿用 dsh-forge client（存储格式兼容，Rust 侧写入） |

协议契约见 [docs/ng-rewrite-spec.md](docs/ng-rewrite-spec.md)（协议 v2 全形状、预算、失效语义）。

## 工具面

| 工具 | 功能 |
|---|---|
| `forge_query` | 工作区查询与编辑计划入口。普通查询只读。`stageEdit` 省略 `reason` 时尝试生成 15 分钟有效的审核胶囊，提供非空 `reason` 时直接提交。组合结果上限 32 KiB，单步文本读取页上限 64 KiB。例如 `search(["TODO","FIXME"], path="src", after=1, limit=20)` 或 `read(["a.ts:1-30","b.ts#render"])` |
| `forge_edit` | 文本、行号、符号和范围替换统一入口；使用 `files:[{path,steps:[...]}]`、`replace` 或 review capsule |
| `forge_resolve`（按需） | 用 `{ticket,choice,receipt?,teamTaskId?}` 回复歧义票据。收到票据后自动开放，也可加载 `resolve` |
| `forge_file`（按需） | stat/copy/create/remove/move/copy_code/move_code/recover；通过 `forge_discover` 的 `file_ops` pack 加载 |
| `forge_history`、`forge_rollback`（按需） | 台账查询和回滚；通过 `governance` pack 加载 |
| `forge_project`（按需） | 项目、todo、check、report；通过 `project` pack 加载 |
| `forge_bash` | 检测到 Bash 时启用；短输出原样返回，长输出默认折叠为首尾和诊断行摘要；大输出才按 Agent 延迟准入 `forge_bash_output`，用 `outputRef` 按 UTF-8 字节偏移读取同次捕获内容，不重跑命令；`outputMode:"full"` 显示完整采集内容。内置 `pwsh` 按代理作用域自动隐藏，不受 `hideBuiltinTools` 开关影响；该作用域的 `forge_bash` 不可用或插件卸载时恢复 `pwsh` |
| `forge_verify`（按需） | 通过 `verify` 加载。只接受 JS 或 Python 函数及单个精确 Rust 测试，常规命令走 `forge_bash` |
| `forge_discover` | 选择 `file_ops`、`governance`、`project`、`resolve`、`verify`。支持动态注册的宿主从下一步起对当前 Agent 开放，当前轮结束时释放扩展工具 |
| （内置隐藏） | `hideBuiltinTools` 开启时按代理作用域隐藏可替代的内置 `read/glob/grep/edit/write` |

`forge_bash` 每条输出流最多采集 64 KiB。状态行、stdout 和 stderr 合并渲染后超过 8 KiB 时，默认展示摘要，并保留完整采集结果 15 分钟供 `forge_bash_output` 续读。`outputRef` 只能由创建它的 Agent 使用。采集上限造成的截断无法通过续读恢复。

旧版的 `forge_search`、`forge_symbols`、`forge_read`、`forge_read_document`、`forge_trace`、`forge_edit_lines`、`forge_edit_symbol`、`forge_replace` 和 `forge_edit_choice` 已从 NG 的公开注册面移除。读取、搜索和符号查询收敛到 `forge_query`，编辑入口收敛到 `forge_edit` / `forge_resolve`，文件与治理入口按需加载。旧工具名在源码、历史报告和迁移规格中表示旧协议或对比基线，不表示当前可调用入口。已经运行中的 DSH 进程可能仍持有旧 bundle，更新后需要重启或重载插件。

`tools/prompt-3way.mjs` 以当前 schema 离线计量 prompt 面。Responses strict + `o200k_base` 本机估算以最新脚本结果为准，属于本地 token 估算，不是供应商计费数据。

`workspace-write` 下，内置 `write`、`edit` 和 `apply_patch` 继续承担审批。动态扩展只对调用 Agent 生效。跨轮继续处理票据时可重新加载 `resolve`。旧 SDK 缺少 scoped registry（`visible(scope)`/`names(scope)`）时静态注册扩展工具。

用 `node tools/mounted-parity.mjs --host <DSH 依赖目录> --exe <引擎路径> --corpus <冻结语料目录> --tokenizer <本地 tokenizer.json> --json <新报告路径>` 做离线复测。报告按权限和参数格式分别汇总九个场景与去掉上下文搜索、目录替换的七个场景。`search-serial` 和 `search-batch` 比较 12 次连续检索与一次批量检索。`history` 包含最后一轮携带的完整记录，`repeatedHistory` 单列其中重复发送的部分。

`tools/ng-compare.mjs` 用于旧版（dsh-forge 0.2.0）与 ng 的引擎能力回归，需要通过 `DSH_FORGE_MOTHER` 指定有旧版构建产物的目录。多文件编辑比较 3 次单文件调用与 1 次批量调用，trace 比较 dependencies 查询，批读两侧使用相同的 4 项选择。离线报告计量调用次数、引擎输出的 o200k token 数，以及初始发现面、扩展包加载后和旧 SDK 静态回退的 schema/guidance。用 `node --experimental-transform-types tools/ng-compare.mjs --out-dir <独立输出目录>` 复跑，`--scenarios 09,18,20` 可定向验证。

## 读取与搜索语义

- `forge_query` 的 `read` primitive 用固定大小缓冲流式扫描，内存不随原文件大小增长；完整 SHA-256 和总行数仍需扫完整文件，续页会重新校验原始内容。普通文本取消 8 MiB 原文件上限，AST 符号解析保留该上限。文本单页最多 64 KiB，单行展示最多 2,000 字符。
- `forge_query` 的 `read` 支持 `format:"hex"`，每行 16 字节，offset 为 1 基 hex 行号；revision 仍覆盖所有原始字节，可供二进制 move/remove 使用。
- `read("sample.wasm", format="binary")` 检查 PE、ELF 或 WebAssembly。续页传上一次读取的 `revision` 时，引擎会校验实际解析的字节，内容变化返回 `EREV`。
- `forge_query` 的 `read` 按扩展名选择 CSV、TSV、DOCX、PDF 解析器；表格支持 UTF-8/UTF-16LE/BE、引号内换行；DOCX 保留正文及物理表格坐标；PDF 提取文字层，不做 OCR 或还原视觉布局。文档原文上限 32 MiB，DOCX 主 XML 与 PDF 单流解压有 64 MiB 界限。
- 文档 `offset` 分别表示数据记录/段落/页，按 `nextOffset` 续读。超大记录返回 `recordEncoding:"json"` 的Unicode字符片段：保持offset并传nextCharOffset，拼接text后仅在recordComplete时解析JSON；续页可传上一页revision，内容改变则拒绝。文档value+rendered合计最多64 KiB。
- 一次读多个文本片段用 `read(["a.ts:1-30","a.ts:90-110","b.ts#render"])`，最多 20 项。范围逐项指定。批读和续页拒绝顶层 `offset/limit`。单步批读的正文和序列化结果分别限 64 KiB，收到 `nextCursor` 后仅用 `read(cursor="...")` 续页。
- 文本读取的 `items[].text` 保留正文，单读行号只出现在展示层。`complete` 表示请求的范围已完整交付，`eof` 说明读到了文件末行。单行显示被截断时 `displayTruncated=true` 且 `complete=false`，可用 `read(["a.ts:50"])` 无损分页读取该行。工作区相对路径在 Windows 上也用 `/` 分隔。
- 内容搜索默认 `mode="plain"`。模糊匹配和正则分别显式使用 `mode="fuzzy"`、`mode="regex"`。每个小写字面量单独忽略大小写，带大写字母的字面量区分大小写。同一范围内的 2–16 个字面量用 `search(["TODO","FIXME"])` 合并。`before/after` 只增加上下文，投影时保留 `text,context`。
- `|` 连接有依赖的步骤。`read()`、`outline()` 和 `unit()` 继承前一步的去重路径，行号不随路径传递。两个独立来源串联会返回 `EPARAM`。限定搜索范围直接用 `search("needle", path="src")` 或 `search("needle", glob="src/*.ts")`。
- Git 目标区分大小写。用 `diff("head", maxFiles=200)` 查看相对 HEAD 的已跟踪改动，`diff("staged")` 查看暂存区，`diff("worktree")` 查看未暂存及未跟踪文件。冲突行标记为 `unmerged`。台账批次用 `diff("b1")`。
- 同一 Git 视图的补丁用 `diff("worktree", paths=["a.ts","b.ts"], includePatch=true)`，也支持 `staged` 和 `head`。获取补丁时必须用 `paths` 数组指定 1–20 个精确的工作区相对路径，单文件写作 `paths=["a.ts"]`。`paths` 和 `glob` 互斥。每个补丁最多 12 KiB，`patchTruncated` 表示单文件截断，`patchOmitted` 表示整页空间不足，可将这些路径单独分组重试。
- 批读首行报告本页成功交付数、累计失败数和是否还有后续页。`pageComplete` 表示没有后续页，`complete` 和 `successComplete` 还要求 `failed=0`。失败项含 `index/path/error`，只需重试失败项。只读管道在引擎内失败时保留原游标，可缩小下游读取范围后重试。成功后游标只可消费一次。
- `outline("a.ts")` 在分页前收起 JS/TS 普通字段和嵌套对象，保留函数、方法和签名。`outline("a.ts", detail="full")` 展开字段，续页需保持相同的 `detail`。两种视图共用完整的符号定位和编辑索引。
- 大纲按文件显示短修订引用、行范围、类型和限定名。投影、聚合、图与历史可用紧凑表格展示。SDK 的 `value.items` 保留所选字段，`sources` 与 `notes` 保留范围、游标和不完整原因。
- `bridges()` 查正常配对，`bridges(view="issues")` 查孤立调用、协议冲突、暴露缺失、角色冲突和同页脚本加载顺序。结果是静态候选。
- `dependencies`、`dependents`、`impact` 和 `pathBetween` 直接遍历正反向依赖索引。它们与 `graph(includeBridges=false)` 复用最近一个工作区中内容哈希一致的导入信息。每次仍检查路径和文件内容，重新解析配置、别名和导入目标。未指定 `files` 时仍需遍历工作区。
- `history(content="total", since=1700000000000, until=1800000000000)` 按写入后快照和闭区间 Unix 毫秒筛选当前根会话的批次。`history(node="b1:n0", content="total")` 只在批次 1 的第一个文件中匹配，`diff("b1:n0")` 只看该文件的差异。`forge_project` 的 `todo` 操作用 `linkBatch:1` 显式关联批次，之后用 `history(todoId=1)` 查询。共享项目同时指定 `projectId`。
- 搜索 `summary/count` 统计所有已扫描匹配行，不受每文件2,000条正文缓存限制。`scanComplete=false` 时计数只表示下界，`skipReasons` 给出原因；只有完整扫描才有 `matchedTotal`。`pageComplete` 与 `displayTruncated` 单独说明交付和展示截断，不能把一页完成误当成全树无遗漏。

## 项目诊断与验证

默认只做内置检查。要对受信任项目启用生态工具，在插件主行的 `config` 中设置 `diagnosticsRoot` 为该工作区的真实绝对路径。只有当前工作目录与该路径一致才执行。项目配置和插件会运行代码，请仅为可信项目开启。DSH 提供子进程及沙箱，项目根目录的 `node_modules` 提供 ESLint 和 Stylelint，Python 使用 `python -I -B` 编译检查。

- `forge_edit`、票据确认和直接提交的 `stageEdit` 在写锁释放后比较台账中的前后快照。相同规则、级别和消息按出现次数抵扣，行号平移不会重复报错。`diagnostics(["a.js","b.css","main.py"])` 单独调用时检查当前版本的全部问题。管道内的诊断只执行内置检查。
- 每次最多 16 个文件，每份快照 512 KiB，总输入 2 MiB，每种工具限时 15 秒。新增诊断明细最多 12 条、8 KiB。成功结果按 Agent 缓存 10 秒，并校验源码版本及常用配置、依赖清单时间戳。超限、超时、缺少依赖时提示检查不完整，已提交的编辑仍保持 `written=true`。
- 通过 `forge_bash` 运行测试，例如 `{"command":"node --test --test-reporter=tap tests/a.test.js","check":["tap","batch:1","tests/a.test.js"]}`。`check` 的第一项可为 `process`、`tap` 或 `cargo`，后续指定一个批次、相对路径或两者。省略 `check` 只执行命令。`process` 只判断进程结果。
- 顶层状态描述命令执行，`value.verification` 给出验证结论和归档结果。非零退出或报告失败为 `failed`，零用例或全部跳过为 `not_run`，部分跳过、测试汇总不完整或测试日志截断为 `partial`。执行过程中已跟踪的输入变化为 `stale`。侧栏每次读取时重新检查版本，并显示变化的路径。按检查类型、命令或目标和原始选择区分记录，同一选择重新验证后采用最新结论。
- `forge_bash.check` 与 `forge_verify` 从批次、指定文件和函数目标出发，追踪 JS/TS 的本地相对导入、再导出、字面量 `require` 及常见 Python 本地导入。`files` 列出已跟踪文件，`dependencyScope` 分别记录原始选择数、追加依赖数、未解析数和扫描是否受限。原先不存在的候选文件出现时也会复核。旧记录只按原有范围判断。
- 一次最多选 64 个文件，额外追踪 8 层、64 个依赖，追加内容合计 8 MiB，最多检查 256 个候选路径。只解析不超过 512 KiB 的源文件。动态路径、包入口、别名、环境变量及其他语言的依赖可能遗漏，关键配置和测试文件请显式选中。

## 文件提交、预览与路由

新建非空文本文件可直接调用 `forge_edit`。目标已存在时整批拒绝。新建空文件时加载 `file_ops`，调用 `forge_file` 并传入 `action="create"` 和 `content=""`。

```json
{"files":[{"path":"src/new.ts","revision":"absent","steps":[{"target":"before:1","text":"export const created = true;\n"}]}],"reason":"Add new module"}
```

修改已有文件时可回传读取结果中的短 `revision`。引用绑定当前 Agent、会话、工作区和文件，15 分钟后过期，收到 `EREV` 时重新读取。结构化结果保留完整 SHA-256。

- 判断实际写入看 `written=true` 和台账批次。`status=preview` 仅预览，`staged` 表示已生成审核胶囊，`ticket` 等待选择，`error` 表示业务失败。以上状态的 `written` 均为 `false`。SDK 的 `isError` 反映调用是否正常交付回执。
- `forge_file {action:"stat",path}`只读返回SHA-256、bytes、readonly、修改时间（Unix另有mode）；缺失文件revision为`absent`。无reason要求，不记台账；可读取工作区外绝对路径。stat不计算lineCount。
- `forge_file {action:"copy",path,destination,revision,reason}`流式复制原始字节，目标必须不存在、父目录须存在。源CAS校验、目标no-clobber发布，台账失败撤销本次副本。复制保留源的用户可见属性，mtime与访问权限跟随新副本。
- 覆盖原文件时只保留用户可见属性：Windows为readonly/hidden/system等基本属性，Unix为mode（含可执行位）。写内容不恢复旧mtime；owner/group/DACL、Linux POSIX ACL与macOS extended ACL不复制——暂存文件按自身创建位置继承目标目录的权限，改写它们需要普通调用者并不具备的特权。不承诺ADS/SACL/所有扩展属性。不能重建的encrypted/sparse/reparse存储属性会明确拒绝；压缩随目标目录继承，单独压缩的文件被替换后会失去压缩。
- `forge_edit` 的三种定位模式都支持 `dryRun:true`：复用定位和语法检查，返回 preview/diff/wouldApply；不写文件、台账或外部修改快照，不创建/消费票据。预览无需 reason，真正提交仍需要 reason。
- 范围替换使用 `forge_edit` 的 `replace` 选择器。`pattern` 和 `replacement` 是字面量，空替换表示删除。`glob` 与搜索共用路径匹配规则。`replace.maxFiles` 默认 20，最多 64。`replace.maxReplacements` 默认 100，最多 100000。超过任一限制或预检后目标漂移，整批拒绝。
- `forge_edit` 的 `files` 数组接受 1–64 个文件，每个文件 1–100 步。默认模式下可在同一文件内混用文本匹配、行号和符号定位。所有步骤都指向原始快照，整批原子提交。`match:"literal"` 和 `match:"inline"` 只适用于 `find` 步骤。
- 新内容统一用 `text`。文本或行号删除用 `text:""`。符号删除用 `operation:"delete"` 并省略 `text`。符号插入自动补齐必要的定义边界换行。
- 发生歧义时用 `forge_resolve {ticket,choice,receipt?,teamTaskId?}` 选择候选项。Agent 同时负责多个进行中的 Team 任务时，传入签发票据时的 `teamTaskId`。
- 普通读取不加事务锁。多个引擎共用工作区和数据目录时，写入与恢复互斥。检测到待处理日志时，会先等待正在进行的写入结束，再检查是否需要恢复。读取中发生并发发布时，`EREV` 提示重新读取。

- `forge_query` 的 `search` primitive（`what:"content",mode:"regex",pattern,multiline:true`）支持跨行非重叠匹配；`plain`也支持跨行字面量。regex的`^/$`按行匹配，点号跨换行需`(?s)`。默认逐行模式统计匹配行，跨行模式统计匹配次数；返回line/endLine和0基字节列col/endCol，结束坐标exclusive。文本截断有textClipped/displayTruncated标志，计数不截断。
- 默认优先 Forge 读取，在 Native 模型请求中隐藏 `ops_inspect_local_file/ops_read_files` 的重复声明，保留原注册和执行权限，不影响 PTC 调用；OPS 搜索/排序/stat 扩展字段/写入和 PTC 工具仍保留。replacement 不可用、provider 不兼容或引擎传输失败会恢复回退声明；下一次 Forge 成功后重新路由。`preferForgeTools:false` 可恢复并存。
- Native重复读取仍执行权限检查和真实I/O，只在先前完整正文仍能在当前模型请求中精确证明时压缩content。工作区、参数、正文、版本和来源必须一致；压缩后的value保持完整。上下文压缩、模式变化、PTC、失败或宿主证据缺失时返回全文。`deduplicateReads:false`关闭该投影。

## 工具接口修复原则

部署使用的 Responses strict 转换器会把对象所有字段列入 `required`，将可选字段转成可空字段，并要求 `additionalProperties:false`。当前转换器拒绝 `oneOf` 与对象/数组联合。线上上游配置不可控，可能发送稀疏 JSON、全 `null` 补全、全字段类型占位（空串、零、false、空数组或枚举值）甚至混合补全。因此工具面遵循两条硬约束：

1. **多态组合查询采用 ProjectForge Pipeline DSL**：`forge_query` 仅暴露 `query`、`reason`、`teamTaskId` 三个扁平字符串，在 TS 侧由确定性递归下降解析器（`src-ng/query-dsl.ts`，零 `eval`）编译为 Rust v2 `steps[]` IR，彻底消除跨原语占位字段冲突与强制补全 token 膨胀。
2. **所有 JSON 工具遵循全值安全与无条件卫生规范化**：禁止默认值为 `true` 的布尔开关，可选枚举首位为中性值（如 `forge_edit` 的 `operation: "none"`、`forge_project` 的 `status: "unchanged"`），正整数选择器的 `0` 无条件视为缺席；`param-hygiene` 不依赖整树补全探测，对稀疏、全 `null`、全零值、对抗占位与混合补全五态产出完全一致的 Rust RPC，同时继续拒绝跨模式非空冲突。

## 安装（源码）

```bash
git clone <本仓库> dsh-forge-ng
cd dsh-forge-ng
pnpm install                      # prepare 自动构建 lib/；sidecar 需手动:
pnpm run build:indexer            # 编译并安装 rust_indexer/bin
pnpm -C ~/.dsh/profiles/desktop install
```

profile `package.json` 依赖 `"dsh-forge-ng": "link:<绝对路径>"`，`dsh.profile.bundles` 登记 `"dsh-forge-ng"`。重启后 `/forge-ng-status` 查看状态。

## 配置（设置 → DSH-Forge-NG）

| 键 | 默认 | 说明 |
|---|---|---|
| `hideBuiltinTools` | `true` | 按代理作用域隐藏可替代的内置 read/glob/grep/edit/write |
| `preferForgeTools` | `true` | 优先Forge读取；可逆隐藏重叠OPS读取入口，独有能力继续保留 |
| `deduplicateReads` | `true` | 用当前模型请求证据去重Native读取正文，不跳过实际I/O |
| 工具发现 | 自动 | 用 `forge_discover` 在需要时加载扩展 capability packs |
| `statusCommand` | `true` | 注册 /forge-ng-status |
| `sidecarPath` | 自动 | forge-core 二进制覆盖（默认优先 rust_indexer/bin，再查 target/release、target/debug） |

设置页可切换 `hideBuiltinTools` 和 `statusCommand`，点击“保存”后生效。其他配置可在 profile 的 `dsh-forge-ng` 主条目中设置。

## 已知边界

- 新 SDK 按 Agent 作用域动态加载扩展 pack；旧 SDK 静态注册全部扩展。旧 `toolProfile` 和 `governPack` 配置被忽略。
- `http`/`ledger`/设置通道已与旧工具栈解耦；`fff-node`、`web-tree-sitter`、`tree-sitter-wasms` 与 `smol-toml` 依赖已全面清理（全部 bundle 零引用）。
- fuzzy 语义为 forge-core 自建评分（fff 排序引擎不可复刻），在线质量待 eval-quality 复核。
- 文件事务以台账批次判断是否已提交。中断后如发现外部改动或无法确认新文件归属，会保留日志并报告冲突，避免覆盖其他进程的改动。
- 引用结果是带词法边界的候选，包含声明、注释和字符串，不解析绑定或别名。
- 超过 8 MiB 的待续页结果会在首屏明确拒绝并提示收窄，避免发出不可用 cursor。

## 本地开发

```bash
pnpm run check                    # 旧通道和NG壳类型检查 + 构建
pnpm test                         # 真实 SDK 的定向读写、回执和生命周期回归（先 build:indexer）
pnpm run test:settings            # 配置读写、HTTP 路由与设置页交互（先 check）
node --experimental-transform-types scripts-ng/smoke.mjs        # sidecar 端到端
node --experimental-transform-types scripts-ng/mount-check.mjs  # 构建产物注册面
node --experimental-transform-types tools/ng-compare.mjs        # 新旧全场景对比
cargo test --manifest-path rust_indexer/Cargo.toml              # 引擎定向单测
```
