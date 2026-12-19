# dsh-forge-ng

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Node.js](https://img.shields.io/badge/Node.js-%5E22.19%20%7C%7C%20%3E%3D24-brightgreen.svg)](https://nodejs.org)
[![DeepSeek Harness](https://img.shields.io/badge/DSH-%3E%3D0.2.0--rc.2-orange.svg)](https://github.com/deepseek-ai)

[dsh-forge](https://github.com/Asaiuta/dsh-forge) 的 Rust-first 重写：检索与施工治理引擎整体下沉到 **forge-core sidecar**（Rust, stdio JSON-lines 协议 v2），TS 壳只剩传输与注册。旧版的 fff 检索与 tree-sitter WASM 双引擎被单一 Rust 引擎取代。prompt 成本按常驻工具和延迟加载的 capability packs 分别离线计量；具体数值依当前 schema 与指导文本而变。

> **状态** 重写验证版（基于 dsh-forge v0.2.0 脏树快照 + 全场景对比） · 未发布 npm · MIT · Node `^22.19 || >=24`、DSH `>=0.2.0-rc.2`、Rust 工具链仅构建期需要

## 架构

| 层次 | 职责 | 实现 |
|---|---|---|
| forge-core | 搜索/读取/编辑/守卫/台账/治理的**全部语义与字节预算** | Rust sidecar（`rust_indexer/`，11 语言 tree-sitter、globset、grep-regex、rayon），事务/分页定向单测 |
| TS 壳 | 常驻 8 个常用工具；文档、符号编辑、文件操作和治理工具由 `forge_discover` 按 Agent 延迟准入 | `src-ng/`，主 bundle 零 fff 依赖 |
| 台账/设置 UI | 施工线、操作记录、Git 与插件设置 | 沿用 dsh-forge client（存储格式兼容，Rust 侧写入） |

协议契约见 [docs/ng-rewrite-spec.md](docs/ng-rewrite-spec.md)（协议 v2 全形状、预算、失效语义）。

## 工具面

| 工具 | 功能 |
|---|---|
| `forge_search` | `what=name`（模糊文件名）/ `what=path`（glob）/ `what=content`（fuzzy/plain/regex、2-16 字面量 OR）；完整计数与显示上限分离，扫描缺口明确标记；32 KiB 页幅 + cursor |
| `forge_read` | UTF-8 流式读取 / `path#Symbol` / `format=hex`；1-20 文件批读逐项返回错误；成功读取带完整 SHA-256 revision |
| `forge_read_document` | CSV、TSV、DOCX、PDF 结构化读取；编码、表头与续页参数只在此工具出现 |
| `forge_edit` | 文本匹配编辑：`files:[{path,steps:[{find,text}],revision?}]`；`match=block/literal/inline` |
| `forge_edit_lines` | 行号编辑：`files:[{path,steps:[{target,text,expect?}],revision?}]`；target 为 `lines:10-20`、`lines:10` 或 `before:10` |
| `forge_edit_symbol` | 符号编辑：`path + symbol + operation + text?`；替换、删除、定义前后插入 |
| `forge_replace` | 文件或目录范围的字面量替换；范围与次数限制在提交前整批校验 |
| `forge_edit_choice` | 用 `{ticket,choice,receipt?}` 回复歧义票据，参数不含 `reason` 或路径 |
| `forge_file` | stat/copy/create/remove/move/copy_code/move_code/recover；copy/remove/move 需要源 revision；copy/create/remove/move/copy_code/move_code 需要 reason，stat/recover 不需要 |
| `forge_symbols` | outline / definitions / references（11 语言） |
| `forge_bash` | 检测到 Bash 时启用；按代理作用域自动隐藏内置 `pwsh`，不受 `hideBuiltinTools` 开关影响；该作用域的 `forge_bash` 不可用或插件卸载时恢复 `pwsh` |
| `forge_discover` | 选择 `documents`、`symbol_edit`、`file_ops`、`governance` capability packs；加载动作只改变 Agent 后续步骤的可见工具 |
| （内置隐藏） | hideBuiltinTools 开启时按代理作用域隐藏 read/glob/grep/edit/write |

Responses strict + `o200k_base` 本机估算：动态发现初始面 9 工具为 2,760 schema + 194 指导 = 2,954 token／请求；四个扩展包加载后 15 工具为 4,883 + 194 = 5,077。旧 SDK 静态回退为 14 工具、4,971 token；DSH 原生基准为 2,024。非供应商计费数据。

`forge_discover {packs:["documents","symbol_edit","file_ops","governance"]}` 按需开放工具，且仅对调用 Agent 生效。发现前保留内置 `write`；`file_ops` 激活后才按现有路由策略隐藏它。旧 SDK 缺少 scoped registry（`visible(scope)`/`names(scope)`）时静态注册扩展工具。

`tools/ng-compare.mjs` 用于旧版（dsh-forge 0.2.0）与 ng 的引擎能力回归，需要通过 `DSH_FORGE_MOTHER` 指定有旧版构建产物的目录。多文件编辑比较 3 次单文件调用与 1 次批量调用，trace 比较 dependencies 查询，批读两侧使用相同的 4 项选择。离线报告计量调用次数、引擎输出的 o200k token 数，以及初始发现面、扩展包加载后和旧 SDK 静态回退的 schema/guidance。用 `node --experimental-transform-types tools/ng-compare.mjs --out-dir <独立输出目录>` 复跑，`--scenarios 09,18,20` 可定向验证。

## 读取与搜索语义

- 文本 `forge_read {path, offset, limit}` 用固定大小缓冲流式扫描，内存不随原文件大小增长；完整 SHA-256 和总行数仍需扫完整文件，续页会重新校验原始内容。普通文本取消 8 MiB 原文件上限，AST 符号解析保留该上限。文本单页最多 64 KiB，单行展示最多 2,000 字符。
- `forge_read {path, format:"hex"}` 每行16字节，offset为1基hex行号；revision仍覆盖所有原始字节，可供二进制 move/remove 使用。
- `forge_read_document` 按扩展名选择 CSV、TSV、DOCX、PDF 解析器；表格支持UTF-8/UTF-16LE/BE、引号内换行；DOCX保留正文及物理表格坐标；PDF提取文字层，不做OCR或还原视觉布局。文档原文上限32 MiB，DOCX主XML与PDF单流解压有64 MiB界限。
- 文档 `offset` 分别表示数据记录/段落/页，按 `nextOffset` 续读。超大记录返回 `recordEncoding:"json"` 的Unicode字符片段：保持offset并传nextCharOffset，拼接text后仅在recordComplete时解析JSON；续页可传上一页revision，内容改变则拒绝。文档value+rendered合计最多64 KiB。
- 批读成功与错误分别交付；失败项含 `index/path/error`，无伪造revision。`complete` 表示没有后续页，`successComplete` 还要求没有失败，`failed` 为累计已交付错误数。按原选择重试失败项即可，不需重读成功邻居。
- 搜索 `summary/count` 统计所有已扫描匹配行，不受每文件2,000条正文缓存限制。`scanComplete=false` 时计数只表示下界，`skipReasons` 给出原因；只有完整扫描才有 `matchedTotal`。`pageComplete` 与 `displayTruncated` 单独说明交付和展示截断，不能把一页完成误当成全树无遗漏。

## 文件提交、预览与路由

- `forge_file {action:"stat",path}`只读返回SHA-256、bytes、readonly、修改时间（Unix另有mode）；缺失文件revision为`absent`。无reason要求，不记台账；可读取工作区外绝对路径。stat不计算lineCount。
- `forge_file {action:"copy",path,destination,revision,reason}`流式复制原始字节，目标必须不存在、父目录须存在。源CAS校验、目标no-clobber发布，台账失败撤销本次副本。复制保留源的用户可见属性，mtime与访问权限跟随新副本。
- 覆盖原文件时只保留用户可见属性：Windows为readonly/hidden/system等基本属性，Unix为mode（含可执行位）。写内容不恢复旧mtime；owner/group/DACL、Linux POSIX ACL与macOS extended ACL不复制——暂存文件按自身创建位置继承目标目录的权限，改写它们需要普通调用者并不具备的特权。不承诺ADS/SACL/所有扩展属性。不能重建的encrypted/sparse/reparse存储属性会明确拒绝；压缩随目标目录继承，单独压缩的文件被替换后会失去压缩。
- 三种编辑工具都支持 `dryRun:true`：复用定位和语法检查，返回preview/diff/wouldApply；不写文件、台账或外部修改快照，不创建/消费票据。预览无需reason，真正提交仍需要reason。
- 目录替换用 `forge_replace {path,pattern,replacement,glob,maxReplacements,dryRun,reason}`。pattern/replacement是字面量，空replacement为删除；glob与forge_search一致（`*.ts`匹配任意深度basename）。最多10个匹配文件、默认100次替换/最高100000；超限整批拒绝。预检、宿主观察、锁内重扫均在一次工具调用内完成，范围或内容漂移会拒绝。它不是跨语言语义重命名。
- 文本、行号、符号编辑分别选择对应工具，新内容统一用 `text`。文本/行号删除用 `text:""`；符号删除用 `operation:"delete"`，省略text。符号插入自动补齐必要的定义边界换行。
- 单文件和多文件文本/行号编辑统一使用 `files` 数组（1–10 文件，每文件1–50步），所有步骤指向原始快照，整批原子提交。一个调用使用同一种定位方式；需要混合修改时，应先将所有目标表达为文本匹配或行号定位，再一次提交。不要拆开本来需要原子提交的变更。
- 旧的顶层 `path+steps/sourceSymbol/edit/content` 和步骤 `replaceWith/start/end/insertBefore/inline` 不再是 `forge_edit` 参数。旧调用会收到对应新格式的提示，不猜测写入意图。歧义回复仍使用 `forge_edit_choice {ticket,choice,receipt?}`。

- `forge_search {what:"content",mode:"regex",pattern,multiline:true}`支持跨行非重叠匹配；`plain`也支持跨行字面量。regex的`^/$`按行匹配，点号跨换行需`(?s)`。默认逐行模式统计匹配行，跨行模式统计匹配次数；返回line/endLine和0基字节列col/endCol，结束坐标exclusive。文本截断有textClipped/displayTruncated标志，计数不截断。
- 默认优先Forge读取，在Native模型请求中隐藏`ops_inspect_local_file/ops_read_files`的重复声明，保留原注册和执行权限，不影响PTC调用；OPS搜索/排序/stat扩展字段/写入和PTC工具仍保留。replacement不可用、provider不兼容或引擎传输失败会恢复回退声明；下一次Forge成功后重新路由。`preferForgeTools:false`可恢复并存。
- Native重复读取仍执行权限检查和真实I/O，只在先前完整正文仍能在当前模型请求中精确证明时压缩content。工作区、参数、正文、版本和来源必须一致；压缩后的value保持完整。上下文压缩、模式变化、PTC、失败或宿主证据缺失时返回全文。`deduplicateReads:false`关闭该投影。

## 工具接口修复原则

Responses strict 会把对象所有字段列入 `required`，将可选字段转成可空字段，并要求 `additionalProperties:false`；当前转换器拒绝 `oneOf` 与对象/数组联合。工具执行前由 `param-hygiene` 清理 strict 生成的 null 占位，但保留有语义的空字符串删除值。严格 schema 回归必须走部署使用的 Responses 转换器，覆盖所有函数、嵌套批读、可选 null 和空文本编辑；DSH SDK 原始 schema 投影不能代替 strict wire schema。离线估算不等于供应商计费。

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

HarnessMM 宿主调度器沿用独立入口，默认关闭；作者协议仅在启用时注入，普通工具描述不要求写图。NG 业务结果与调度链的联合回归纳入 `pnpm test`，线上净收益仍待验证（[docs/harnessmm.md](docs/harnessmm.md)）。

## 已知边界

- 新 SDK 按 Agent 作用域动态加载扩展 pack；旧 SDK 静态注册全部扩展。旧 `toolProfile` 和 `governPack` 配置被忽略。
- http/ledger 设置通道仍由旧模块承载，闭包保留 tree-sitter 懒加载依赖（启动零成本）；fff 检索已全面退役（所有 bundle 零 fff 引用）。
- fuzzy 语义为 forge-core 自建评分（fff 排序引擎不可复刻），在线质量待 eval-quality 复核。
- 文件事务会恢复已完成的写入以处理后续 I/O 或台账失败；它不是掉电/进程强杀后的恢复日志。
- 引用结果是带词法边界的候选，包含声明、注释和字符串，不解析绑定或别名。
- 超过 8 MiB 的待续页结果会在首屏明确拒绝并提示收窄，避免发出不可用 cursor。

## 本地开发

```bash
pnpm run check                    # 旧通道和NG壳类型检查 + 构建
pnpm test                         # 真实SDK的定向读写/回执/生命周期回归（先build:indexer）
node --experimental-transform-types scripts-ng/smoke.mjs        # sidecar 端到端
node --experimental-transform-types scripts-ng/mount-check.mjs  # 构建产物注册面
node --experimental-transform-types tools/ng-compare.mjs        # 新旧全场景对比
cargo test --manifest-path rust_indexer/Cargo.toml              # 引擎定向单测
```
