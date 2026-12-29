# dsh-forge-ng

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Node.js](https://img.shields.io/badge/Node.js-%5E22.19%20%7C%7C%20%3E%3D24-brightgreen.svg)](https://nodejs.org)
[![DeepSeek Harness](https://img.shields.io/badge/DSH-%3E%3D0.4.0--rc.1-orange.svg)](https://github.com/deepseek-ai)

[dsh-forge](https://github.com/Asaiuta/dsh-forge) 的 Rust-first 重写。**forge-core sidecar**（Rust，stdio JSON-lines 协议 v2）执行查询、编辑和事务；TypeScript 接入 DSH 的文件权限、锁、子进程与工具注册。

> **状态** 重写验证版（基于 dsh-forge v0.2.0 脏树快照 + 全场景对比） · 未发布 npm · MIT · Node `^22.19 || >=24`、DSH `>=0.4.0-rc.1 <0.5.0`、仅构建时需要 Rust 1.89 或更高版本

## 架构

| 层次 | 职责 | 实现 |
|---|---|---|
| forge-core | 解析查询和操作 DSL，执行检索、读写、版本校验、分页与台账事务 | Rust sidecar（`rust_indexer/`，tree-sitter、globset、grep-regex、rayon） |
| TS 壳 | 静态注册工具、适配宿主、采集 Git 和 Bash 输出、接入可选项目诊断 | `plugin/`（主插件、HTTP 路由和 Node 适配） |
| 台账/设置 UI | 施工线、操作记录、Git 与插件设置 | `web/`；与宿主共享的配置与 HTTP 类型在 `shared/` |

参见 [协议与宿主边界](docs/ng-rewrite-spec.md)、[查询语法](docs/forge-query-v1.md)。[早期设计记录](docs/DESIGN.md)仅供历史参考。

## 工具面（M1）

插件启动时静态注册以下四个入口；既找不到本地 Bash，也未在 Windows 配置 Forge Bash Runtime 时只注册前三个。`/forge-ng-status` 显示当前宿主实际加载的工具。

| 工具 | 功能 |
|---|---|
| `forge_query({q})` | 只读管道：读取、搜索、符号和依赖查询、`stat`、`history`、`diff`、`diagnostics`，或单独读取 `bashOutput`。 |
| `forge_edit({files, …})` | 结构化原子编辑：文本、行号、符号定位，或整文件创建、覆盖。 |
| `forge_ops({cmd})` | 每次一条操作命令：`resolve`、`commit`、`move`、`copy`、`remove`、`replace`、`rewrite`、`rollback`、`recover`。 |
| `forge_bash({command, …})` | 在宿主子进程沙箱执行命令；可用 `check` 归档验证结果。 |

`forge_query` **只接受 `q` 字符串**，不能暂存、提交或恢复事务。原 `stageEdit` 迁移到 `forge_ops` 的 `rewrite`，`reason` 等命令参数写在 `cmd` 字符串内。下面三行分别是查询、暂存改写和审核后提交的参数；将占位符替换为前一步返回的 `capsuleId`。

```jsonl
{"q":"unit(\"a.ts#calc\")"}
{"cmd":"rewrite(from='unit(\"a.ts#calc\")', node=\"return:0\", replace=\"x + 1\")"}
{"cmd":"commit(capsuleId=\"<capsuleId>\", reason=\"调整返回值\")"}
```

**中断恢复**：查询遇到待处理事务会报错，不会代为恢复。若写入仍在进行，等它结束后重试；若写入已中断，在可写沙箱中调用 `forge_ops`，参数为 `{"cmd":"recover()"}`，成功后重新查询。恢复不等于回滚已提交的批次。

**事务存储**：宿主与 sidecar 共用 `DSH_FORGE_DATA_DIR`，默认 `~/.dsh/forge`。每个工作区在 `snapshots/<workspaceKey>/` 下使用同一把 `transaction.lock`。锁文件长期存在，长度记录发布代次，不能删除、清空或另开一把锁。普通查询和 `dryRun` 不要求写锁。正式编辑在规划前尝试读写打开已有锁，不创建新存储；真正发布时仍须获取独占锁，写日志前检查已有账本可否追加。

- `ESTOREACCESS`：看报错中的操作、路径和系统错误。工作区可写、宿主能打开文件、状态命令能连通，都不能证明 **sidecar** 能写存储。优先恢复它对原目录的访问。若必须迁移，停掉所有使用者，保留并完整迁移原存储（含快照、账本、锁和未完成日志），让所有宿主和 sidecar 在启动前设置同一个可写、持久、私有的绝对目录 `DSH_FORGE_DATA_DIR`，然后重启核对历史。不要仅给某个会话改路径，也不要把旧账本留在另一处继续写入。
- `ELOCKBUSY`：文件共享冲突或写锁等待达到 10 秒。等其他写入、恢复或占用句柄结束后重试。若仍有中断事务，走上面的显式恢复。Forge 不会自动切换存储或绕过锁。

### Bash 输出续读

`forge_bash` 对 stdout、stderr 各采集最多 64 KiB。默认摘要可能携带 `outputRef`；`outputMode:"full"` 直接展示已采集内容。用返回的引用替换下例的 `b1`，单独调用 `forge_query`，不接管道、不重跑命令：

```json
{"q":"bashOutput(\"b1\", stream=\"stderr\", offset=0, limit=8192)"}
```

默认读 stdout。`offset` 从 0 开始，`limit` 默认 8192、最大 32768，均按 UTF-8 字节计。按 `sources[0].nextOffset` 续读同一流，直至 `complete=true`。引用仅限原 Agent，最多保留 15 分钟，可能提前淘汰；超过采集上限的内容不能恢复。

## 读取与搜索语义

- `forge_query` 的 `read` primitive 用固定大小缓冲流式扫描，内存不随原文件大小增长；完整 SHA-256 和总行数仍需扫完整文件，续页会重新校验原始内容。普通文本取消 8 MiB 原文件上限，AST 符号解析保留该上限。文本单页最多 64 KiB，单行展示最多 2,000 字符。
- `read("a.bin", format="hex")`，每行 16 字节，offset 为 1 基 hex 行号；revision 仍覆盖所有原始字节，可供二进制 move/remove 使用。
- `read("sample.wasm", format="binary")` 检查 PE、ELF 或 WebAssembly。续页传上一次读取的 `revision` 时，引擎会校验实际解析的字节，内容变化返回 `EREV`。
- `forge_query` 的 `read` 按扩展名选择 CSV、TSV、DOCX、XLSX、PDF 解析器；表格支持 UTF-8/UTF-16LE/BE、引号内换行；DOCX 保留正文及物理表格坐标；PDF 提取文字层，不做 OCR 或还原视觉布局。文档原文上限 32 MiB，DOCX 主 XML 与 PDF 单流解压有 64 MiB 界限。
- 文档 `offset` 分别表示数据记录/段落/页，按 `nextOffset` 续读。超大记录返回 `recordEncoding:"json"` 的Unicode字符片段：保持offset并传nextCharOffset，拼接text后仅在recordComplete时解析JSON；续页可传上一页revision，内容改变则拒绝。文档value+rendered合计最多64 KiB。
- **单读**：`read(["a.ts:50"])` 这样的单字符串位置数组归一为 `read("a.ts:50")`。`items[].text` 不含展示行号。`complete` 指请求范围已完整交付，`eof` 指到达文件末行。行被截断时 `displayTruncated=true`、`complete=false`。工作区相对路径统一用 `/`。
- **批读**：`read(["a.ts:1-30","a.ts:90-110","b.ts#render"])` 一次读多段；显式 `read(files=["a.ts:50"])` 即使只有一项也走批读，可无损分页读取超长行。`files` 接受 1–20 项，范围逐项指定，不传顶层 `offset/limit`。收到 `nextCursor` 后只传 `read(cursor="...")`。单步批读的正文和序列化结果分别限 64 KiB，组合管道结果限 32 KiB。
- 内容搜索默认 `mode="plain"`。模糊匹配和正则分别显式使用 `mode="fuzzy"`、`mode="regex"`。每个小写字面量单独忽略大小写，带大写字母的字面量区分大小写。同一范围内的 2–16 个字面量用 `search(["TODO","FIXME"])` 合并。`before/after` 只增加上下文，投影时保留 `text,context`。
- `|` 连接有依赖的步骤。`read()`、`outline()`、`unit()` 和 `stat()` 继承前一步的去重路径，行号不随路径传递。两个独立来源串联会返回 `EPARAM`。限定搜索范围直接用 `search("needle", path="src")` 或 `search("needle", glob="src/*.ts")`。
- Git 目标区分大小写。用 `diff("head", maxFiles=200)` 查看相对 HEAD 的已跟踪改动，`diff("staged")` 查看暂存区，`diff("worktree")` 查看未暂存及未跟踪文件。冲突行标记为 `unmerged`。台账批次用 `diff("b1")`。
- 同一 Git 视图的补丁用 `diff("worktree", paths=["a.ts","b.ts"], includePatch=true)`，也支持 `staged` 和 `head`。获取补丁时必须用 `paths` 指定 1–20 个精确的工作区相对路径，单文件也可写作 `paths="a.ts"`。`paths` 和 `glob` 互斥。每个补丁最多 12 KiB，`patchTruncated` 表示单文件截断，`patchOmitted` 表示整页空间不足，可将这些路径单独分组重试。
- 批读首行报告本页成功交付数、累计失败数和是否还有后续页。`pageComplete` 表示没有后续页，`complete` 和 `successComplete` 还要求 `failed=0`。失败项含 `index/path/error`，只需重试失败项。只读管道在引擎内失败时保留原游标，可缩小下游读取范围后重试。成功后游标只可消费一次。
- `outline("a.ts")` 在分页前收起 JS/TS 普通字段和嵌套对象，保留函数、方法和签名。`outline("a.ts", detail="full")` 展开字段，续页需保持相同的 `detail`。两种视图共用完整的符号定位和编辑索引。
- 大纲按文件显示短修订引用、行范围、类型和限定名。投影、聚合、图与历史可用紧凑表格展示。SDK 的 `value.items` 保留所选字段，`sources` 与 `notes` 保留范围、游标和不完整原因。
- `graph("*.ts")` 与 `graph(["*.ts"])` 等价。`graph("src/[id].tsx")` 按字面文件名建图；要用字符类匹配 `i.tsx` 或 `d.tsx`，显式传 `glob="src/[id].tsx"`。`files` 指定精确文件，`dir` 限定扫描目录，二者互斥。`glob` 在建图后过滤输出：`graph(glob="src/a.ts")` 保留来自其他文件的反向依赖，`graph(files="src/a.ts")` 只让该文件参与建图。
- `bridges()` 查正常配对，`bridges(view="issues")` 查孤立调用、协议冲突、暴露缺失、角色冲突和同页脚本加载顺序。可用 `files` 或 `dir` 缩小扫描范围。结果是静态候选。
- `dependencies`、`dependents`、`impact` 和 `pathBetween` 直接遍历正反向依赖索引。它们与 `graph(includeBridges=false)` 复用最近一个工作区中内容哈希一致的导入信息。每次仍检查路径和文件内容，重新解析配置、别名和导入目标。未指定 `files` 时仍需遍历工作区。
- `history(content="total", since=1700000000000, until=1800000000000)` 按写入后快照和闭区间 Unix 毫秒筛选当前根会话的批次。`history(node="b1:n0", content="total")` 只在批次 1 的第一个文件中匹配，`diff("b1:n0")` 只看该文件的差异。
- 搜索 `summary/count` 统计所有已扫描匹配行，不受每文件2,000条正文缓存限制。`scanComplete=false` 时计数只表示下界，`skipReasons` 给出原因；只有完整扫描才有 `matchedTotal`。`pageComplete` 与 `displayTruncated` 单独说明交付和展示截断，不能把一页完成误当成全树无遗漏。

## 项目诊断与验证

默认只做内置检查。要对受信任项目启用生态工具，在插件主行的 `config` 中设置 `diagnosticsRoot` 为该工作区的真实绝对路径。只有当前工作目录与该路径一致才执行。项目配置和插件会运行代码，请仅为可信项目开启。DSH 提供子进程及沙箱，项目根目录的 `node_modules` 提供 ESLint 和 Stylelint，Python 使用 `python -I -B` 编译检查。

- `forge_edit` 和 `forge_ops` 的编辑提交在写锁释放后比较台账中的前后快照。相同规则、级别和消息按出现次数抵扣，行号平移不会重复报错。`diagnostics(["a.js","b.css","main.py"])` 单独调用时检查当前版本的全部问题。管道内的诊断只执行内置检查。
- 每次最多 16 个文件，每份快照 512 KiB，总输入 2 MiB，每种工具限时 15 秒。新增诊断明细最多 12 条、8 KiB。成功结果按 Agent 缓存 10 秒，并校验源码版本及常用配置、依赖清单时间戳。超限、超时、缺少依赖时提示检查不完整，已提交的编辑仍保持 `written=true`。
- 普通命令省略 `check` 或传 `[]`。搜索目录写在 `command` 里，例如 `{"command":"rg -n playback src"}`。`check` 只用于归档验证证据，不指定搜索范围。
- 归档示例：`{"command":"node --test --test-reporter=tap tests/a.test.js","check":["tap","batch:1","tests/a.test.js"]}`。首项是结果判定方式：`process` 只看进程结果，`tap`、`cargo` 解析测试报告。后续指定一个 `batch:N`、工作区相对的普通文件路径或两者。路径不展开通配符。传入目录会在命令启动前返回 `CHECK_INPUT_DIRECTORY`，不会跳过目录或降级执行。
- 顶层状态描述命令执行，`value.verification` 给出验证结论和归档结果。非零退出或报告失败为 `failed`，零用例或全部跳过为 `not_run`，部分跳过、测试汇总不完整或测试日志截断为 `partial`。执行过程中已跟踪的输入变化为 `stale`。侧栏每次读取时重新检查版本，并显示变化的路径。按检查类型、命令或目标和原始选择区分记录，同一选择重新验证后采用最新结论。
- `forge_bash.check` 从批次和指定文件出发，追踪 JS/TS 的本地相对导入、再导出、字面量 `require` 及常见 Python 本地导入。`files` 列出已跟踪文件，`dependencyScope` 分别记录原始选择数、追加依赖数、未解析数和扫描是否受限。原先不存在的候选文件出现时也会复核。旧记录只按原有范围判断。
- 一次最多选 64 个文件，单文件上限 8 MiB，合计上限 32 MiB。额外追踪 8 层、64 个依赖，追加内容合计 8 MiB，最多检查 256 个候选路径。只解析不超过 512 KiB 的源文件。动态路径、包入口、别名、环境变量及其他语言的依赖可能遗漏，关键配置和测试文件请显式选中。

## 文件提交、预览与路由

用 `forge_edit` 新建文本文件：指定 `revision:"absent"` 和唯一一步 `target:"before:1"`。`text:""` 创建空文件，目标已存在时整批拒绝。要覆盖已有文件，用 `target:"file"` 和完整 `text`。

```json
{"files":[{"path":"src/new.ts","revision":"absent","steps":[{"target":"before:1","text":"export const created = true;\n"}]}],"reason":"Add new module"}
```

`forge_query` 的 `stat("a.ts")` 返回文件版本、大小和只读状态；目标缺失时返回 `revision="absent"`。编辑已有文件可将 `read` 或 `stat` 返回的短柄 `revHandle` 或完整 SHA-256 填到 `files[].revision`，校验读取以来内容未变。短柄绑定会话、Agent、工作区和文件，有效期 15 分钟，也可能因淘汰或引擎重启失效。收到 `EREV` 后重新读取并核对变更。批读的 `snapshot` 不能替代单文件版本。

- 判断实际写入看 `written=true` 和台账批次。`status=preview` 仅预览，`staged` 表示已生成审核胶囊，`ticket` 等待选择，`error` 表示业务失败。以上状态的 `written` 均为 `false`。SDK 的 `isError` 反映调用是否正常交付回执。
- `forge_ops` 的 `copy("a.ts","b.ts",revision="<revision>",reason="复制模块")`、`move` 和 `remove` 都需要源文件版本和非空 `reason`。复制目标必须不存在，父目录须存在。
- 覆盖原文件时只保留用户可见属性：Windows为readonly/hidden/system等基本属性，Unix为mode（含可执行位）。写内容不恢复旧mtime；owner/group/DACL、Linux POSIX ACL与macOS extended ACL不复制——暂存文件按自身创建位置继承目标目录的权限，改写它们需要普通调用者并不具备的特权。不承诺ADS/SACL/所有扩展属性。不能重建的encrypted/sparse/reparse存储属性会明确拒绝；压缩随目标目录继承，单独压缩的文件被替换后会失去压缩。
- `forge_edit` 的 `dryRun:true` 仅预览，返回 diff，不签发胶囊。普通编辑、`forge_ops` 的 `replace` 和 `rewrite` 省略 `reason` 时尝试暂存 15 分钟有效的审核胶囊，提供非空 `reason` 时直接提交。审核通过后用 `forge_ops` 的 `commit(capsuleId="...", reason="...")` 提交胶囊。
- 范围替换用 `forge_ops` 的 `replace("src","old","new",glob=["*.ts"],dryRun=true)`。查找和替换均为字面量，空替换表示删除。`maxFiles` 默认 20、最多 64；`maxReplacements` 默认 100、最多 100000。超限或预检后目标漂移，整批拒绝。
- `forge_edit` 的 `files` 数组接受 1–64 个文件，每个文件 1–100 步。默认模式下可在同一文件内混用文本匹配、行号和符号定位。所有步骤都指向原始快照，整批原子提交。`match:"literal"` 和 `match:"inline"` 只适用于 `find` 步骤。
- 每步使用 `find` + `text` 做文本替换，`target` + `text` 做行号编辑，`symbol` + `operation` 做符号编辑；也可用 `find` + `operation` 在文本锚点前后插入或替换。`block` 查找还可用 `symbol` 限定范围。正数 `nearLine` 只用于 `block` / `inline` 查找、符号操作或 `before:symbol:名称` / `after:symbol:名称`，不能和绝对行号同用。
- `expect` 仅用于 `lines:M[-N]` 和 `before:M`；`drift` 需要 `expect`，范围 0–200，显式 `0` 要求原位匹配。可选字段优先省略或传 `null`。空定位字段、`operation:"none"`、`nearLine:0` 和无 `expect` 时的 `drift:0` 视为占位。非空冲突不自动丢弃。
- 新内容统一用 `text`。文本或行号删除用 `text:""`。符号删除用 `operation:"delete"` 并省略 `text`。符号插入自动补齐必要的定义边界换行。
- 收到票据后用 `forge_ops` 的 `resolve(ticket="...",choice="0")` 选择候选项。回滚先用 `rollback("latest",reason="撤销上次变更",mode="preview")` 预览；确认后改为 `mode="apply"` 并传入该预览的 `planRevision`。
- 普通读取不加事务锁。写入与恢复互斥。读取过程中发生并发发布时，`EREV` 提示重新读取。

- `search("(?s)begin.*end",mode="regex",multiline=true)`支持跨行非重叠匹配；`plain`也支持跨行字面量。regex的`^/$`按行匹配，点号跨换行需`(?s)`。默认逐行模式统计匹配行，跨行模式统计匹配次数；返回line/endLine和0基字节列col/endCol，结束坐标exclusive。文本截断有textClipped/displayTruncated标志，计数不截断。
- 默认优先 Forge 读取，在 Native 模型请求中隐藏 `ops_inspect_local_file/ops_read_files` 的重复声明，保留原注册和执行权限，不影响 PTC 调用；OPS 搜索/排序/stat 扩展字段/写入和 PTC 工具仍保留。replacement 不可用、provider 不兼容或引擎传输失败会恢复回退声明；下一次 Forge 成功后重新路由。`preferForgeTools:false` 可恢复并存。
- Native重复读取仍执行权限检查和真实I/O，只在先前完整正文仍能在当前模型请求中精确证明时压缩content。工作区、参数、正文、版本和来源必须一致；压缩后的value保持完整。上下文压缩、模式变化、PTC、失败或宿主证据缺失时返回全文。`deduplicateReads:false`关闭该投影。

## 安装

```bash
dsh plugin --profile desktop add https://github.com/Asaiuta/dsh-forge/releases/download/v0.3.1/dsh-forge-ng-0.3.1.tgz
```

安装包已附带预编译的 Rust sidecar，无需本地 Rust 工具链。重启后 `/forge-ng-status` 查看状态。

## 配置（设置 → DSH-Forge-NG）

| 键 | 默认 | 说明 |
|---|---|---|
| `hideBuiltinTools` | `true` | 按代理作用域隐藏可替代的内置 read/glob/grep/edit/write |
| `preferForgeTools` | `true` | 优先Forge读取；可逆隐藏重叠OPS读取入口，独有能力继续保留 |
| `deduplicateReads` | `true` | 用当前模型请求证据去重Native读取正文，不跳过实际I/O |
| `bashPath` | 自动 | 指定本地 Bash 可执行文件；完整权限模式始终使用本地 Bash |
| `fbrRoot` | 未设置 | Windows x64 受限调用使用的[离线预置 Runtime](docs/fbr-p5b-handoff.md) 安装根绝对路径。校验失败直接报错，不回退到本地 Bash |
| `diagnosticsRoot` | 未设置 | 允许执行项目检查工具的受信任工作区绝对路径 |
| `statusCommand` | `true` | 注册 /forge-ng-status |
| `sidecarPath` | 自动 | forge-core 二进制覆盖（默认优先 rust_indexer/bin，再查 target/release、target/debug） |

设置页可切换 `hideBuiltinTools` 和 `statusCommand`，点击“保存”后生效。其他配置可在 profile 的 `dsh-forge-ng` 主条目中设置。

## 已知边界

- 工具注册与内置工具隐藏相互独立。`forge_bash` 在当前 Agent 作用域可用时，插件尝试隐藏 `pwsh`；该行为不受 `hideBuiltinTools` 控制。
- `http`/`ledger`/设置通道已与旧工具栈解耦；`fff-node`、`web-tree-sitter`、`tree-sitter-wasms` 与 `smol-toml` 依赖已全面清理（全部 bundle 零引用）。
- fuzzy 语义为 forge-core 自建评分（fff 排序引擎不可复刻），在线质量待 eval-quality 复核。
- 文件事务以台账批次判断是否已提交。中断后如发现外部改动或无法确认新文件归属，会保留日志并报告冲突，避免覆盖其他进程的改动。
- 引用结果是带词法边界的候选，包含声明、注释和字符串，不解析绑定或别名。
- 超过 8 MiB 的待续页结果会在首屏明确拒绝并提示收窄，避免发出不可用 cursor。

## 本地开发

`test/` 包含引擎集成、宿主挂载、HTTP 与组件回归。离线测量和历史对照见 [bench](bench/README.md)。`scripts/` 是构建与维护工具。运行时入口由包导出提供：`lib/index.js`、`lib/http-plugin.js`、`lib/client.js`。

`forge_query` 和 `forge_ops` 的操作名、参数白名单、批量与 join 能力、示例由 [Rust DSL 契约](rust_indexer/src/dsl/contract.rs) 定义。修改契约后运行 `pnpm run generate:dsl`，将[静态工具提示](plugin/dsl.generated.ts)与契约一起提交。普通安装和 TS 构建不需要 Rust。Rust 测试用真实解析器逐条检查示例，不执行写命令；CI 另用 `pnpm run generate:dsl --check` 只读检查生成文件。

```bash
pnpm run typecheck                # 宿主：plugin/ + shared/（Node）
pnpm run typecheck:web            # 浏览器：web/ + shared/（DOM、React 与 DSH 客户端 SDK）
pnpm run check                    # 两端类型检查 + 主插件、HTTP、Web 构建与产物契约检查
pnpm test                         # 真实 SDK 的定向读写、回执和生命周期回归（先 build:indexer）
pnpm run test:settings            # 配置读写、HTTP 路由与设置页交互（先 check）
node --experimental-transform-types test/smoke.mjs        # sidecar 端到端
node --experimental-transform-types test/mount-check.mjs  # 构建产物注册面
cargo test --manifest-path rust_indexer/Cargo.toml              # 引擎定向单测
cargo build --locked --release --manifest-path rust_indexer/Cargo.toml
pnpm run bench:m48 --out rust_indexer/target/m48-report.json   # M4.8，不覆盖同名报告
```

[M4.8 复跑与计量口径](bench/README.md#m48-performance-acceptance)：Windows / Linux 使用独立临时工作区，测量三路 Token、跨轮前缀稳定性、实际 JSONL 流量与延迟、Node 和 Rust 内存。`--exe <文件>` 指定其他构建，`--quick` 仅供冒烟。KV 指标是离线可复用前缀，不代表服务商实际缓存命中。
