# HarnessMM 宿主调度器

Forge NG 提供可选的 `dsh-forge-ng/harnessmm` 宿主入口，实现执行图（EDG）、跨工具反馈复用（GDR）和回调替换及证书（CCS）。标准模式和 PTC 共用一个控制器，工具继续由 DSH 原有执行器处理。

默认关闭，可在 **设置 → DSH-Forge → HarnessMM** 切换。当前验证针对 DSH Desktop `2.0.22-next` 所带的 `0.2.2-rc.1` SDK。这里完成的是运行时核心机制，尚未证明真实模型生成图的质量、在线 token 节省或费用收益；也没有执行论文中的离线 RSI 训练、验证选择、上下文压缩或最终回答策略优化。最少轮次的操作和提示词见[低成本验收](#低成本验收)。

## 启用与关闭

先在源码目录执行 `pnpm run check`，通过 DSH 的正常插件更新流程加载本次构建，并重新加载 Forge 组合包、刷新页面一次。新版 bundle 已提供默认关闭的独立调度器行，无需手写 YAML。

1. 打开 **设置 → DSH-Forge**（或 **插件 → dsh-forge → 配置**）。
2. 点击 **HarnessMM**。开关即时保存，工具面和隐藏内置写入等草稿仍等待原来的“保存”。下方**候选选择**也即时保存，可在关闭时预先配置。
3. 若显示 **已保存，等待生效…**，等该提示消失后再开始任务。该提示只表示配置已写入；状态由实际插件挂载服务确认。正常稳定状态不重复显示文字，读屏仍可读取已开启 / 已关闭。加载失败会显示错误。

开关是当前 profile 的设置，同时适用于该 profile 的标准模式和 PTC。切换只重载调度器行，不重载 Forge 工具行。建议在任务之间切换；关闭会撤销作者提示与监听器、丢弃未执行图，不会撤销已完成的文件写入。重新打开设置会读取持久化值。

若开关不可点且提示更新插件，说明宿主尚未加载新版 bundle 的调度器条目。构建源码或刷新客户端本身不等于宿主已更新。若旧试点曾手动 `insert` 同名行，升级时去掉重复插入，保留针对 `dsh-forge-ng-harnessmm` 的配置覆盖。

高级用户可在 profile 的用户 patch 层覆盖现有行（不要再 `insert` 第二份）：

```yaml
- id: dsh-forge-ng-harnessmm
  name: dsh-forge-ng/harnessmm
  config:
    enabled: true
    selector: abstain
```

保持宿主现有的标准/PTC 模式选择，不需要另一套工具配置，也不要重述 `preset-standard`。`selector: abstain` 在多个候选同时就绪时交还原模型；唯一候选直接执行。`selector: model` 使用当前 provider/model 发起一个独立选择请求，明确设置 `reasoningEffort: off`，输出限制为 32 token，只接受 `{"id":"候选ID"}` 或 `{"id":null}`。选择器不能改参数；拒答、错误、截断或额外字段都回退。当前 SDK 在路由不支持显式 `off` 时会在适配器分派前拒绝请求；插件交还主模型，不改用默认推理重试。32 token JSON 选择不是论文的单 token/logprob 选择器，其真实开销仍须计入评估。

选择器按原顺序保留完整的 system/developer/user 文本约束，包括原任务、后续修正及运行时、技能和时间上下文；不再把最后一条运行时消息误当作任务。共享的前驱回执按完整 SHA-256 去重，候选只引用它；动作参数和相关工具 schema 保留完整值。未知用户消息来源、非文本指令、缺少 schema 或总载荷超过 32 KiB 时直接弃权，不截断约束。固定指令和 schema 放在变化回执与候选之前，以保留稳定的请求前缀。

快速开关只修改 `enabled`，候选选择只修改 `selector`，两者都保留配置中的其它字段，不提交或丢弃主设置草稿。设置页显示当前策略：“交还主模型”对应 `abstain`，“模型选择（额外请求）”对应 `model`。为控制成本，保持默认 `abstain`；若以前手动设过 `model`，可直接在设置页改回。费用与多候选行为通过 info 提示说明，支持悬停、键盘聚焦和点击。

此入口将 `@deepseek-ai/dsh-llm` 声明为可选 peer dependency，运行时使用宿主提供的版本并保持外置。DSH 的 `link:` 插件解析器根据 peer 声明选择宿主模块，优先于源码目录的本地版本。请求来源标记是 SDK 实例内的 WeakSet；另一份 SDK 无法识别同一请求，因此不能把 SDK 打包进 Forge。仓库开发依赖固定为原有 `0.2.0-rc.2`；HarnessMM 的宿主验收使用安装版 `0.2.2-rc.1`，入口缺少请求标记和流组装接口时拒绝启用。

如果旧构建报 `ERR_MODULE_NOT_FOUND: Cannot find package '@deepseek-ai/dsh-llm'`，更新后的 `package.json` 已补齐该 peer 声明。源码链接用户完成构建后，退出并重新打开 DSH 一次，再检查开关状态即可；无需手动给插件安装另一版 SDK。仅刷新设置页不能重建宿主的模块解析状态。

## 模型如何提供图

### 压缩后的接续

调度器按完整 checkpoint 内容识别压缩边界，记录 `compaction-boundary` 并丢弃旧执行图。主模型重新读取当前任务、Forge 状态或回执后，可以提交新图；原图的待执行节点不会从摘要恢复。新图仍受原有参数、回执、文件观察和取消检查约束。

`selector: model` 遇到压缩上下文时记录 `compacted-context-requires-reasoning` 并交回主模型，不发送选择请求。这个行为适用于官方压缩及 Blackhole 本地压缩，摘要不能替代完整指令或新增授权。新版 Forge 的外层持久回执通过 `meta.forgeEvidence` 提供批次、任务与操作身份供 Blackhole 本地模式保留；元数据不包含源码正文，PTC 子调用未持久化的回执不会被补造。

插件仅在启用时于系统提示末尾加入作者协议；普通 `forge_edit` / `forge_file` 描述不包含写图要求，关闭后无需重载工具即可撤掉作者提示。协议要求模型在调用工具前检查是否存在参数已经确定的后续动作；有则在普通 assistant 文本块中输出一次 `<forge_edg>JSON</forge_edg>`，并在该响应中调用恰好一个当前工具。根动作必须逐值匹配这个真实工具调用；图不会从用户消息、工具输出、历史文本或 reasoning 块加载。未提供图就按普通模式运行，并记录 `author-skipped: no-text-envelope`。协议也要求保留自然批处理、用户预算和最终验证。措辞和前缀改进已离线验证，尚未证明真实模型的出图率或在线缓存命中率提高。

图使用以下字段，实际完整示例由 `src/harnessmm-plugin.ts` 中的 `AUTHOR_INSTRUCTIONS` 提供：

| 字段 | 契约 |
|---|---|
| `version` | 固定为 `1` |
| `root.action` | 当前调用的 `{name,args}`，参数必须是完整 JSON 对象 |
| `root.accept` | 当前结果的成功条件数组 |
| `nodes` | 1–8 个按依赖顺序排列的未来节点；图最大 64 KiB |
| `id` / `after` | 唯一节点名，以及 `root` 或前面节点的非空依赖列表 |
| `action` | 已确定的 `{name,args}`；不做变量替换或运行时参数生成 |
| `when` | 非空条件数组：`{node,path,equals}`，只能引用声明过的前驱 |
| `accept` | 非空条件数组：`{path,equals}`，定义本节点什么结果可继续复用 |
| `watches` | 0–8 个 `{path,sha256}` 文件条件；必须使用完整 64 位原始字节 SHA-256 |

条件只支持对象自有字段路径和标量相等比较。路径从 SDK 最终结果开始，例如原生构建工具的 `['value','exitCode']`；`isError:false` 只说明工具传输成功，不能替代业务条件。未知值与显式 `null` 不等。传输错误、业务成功条件不符或没有就绪节点都会交还原模型。

NG 作者协议按后续动作的目的设置条件：实际编辑提交检查 `value.status == 'ok'`；实际编辑歧义返回 `ticket`，预览歧义返回 `ambiguous`，两者都没有提交，不能进入依赖提交的后继；预览可检查 `value.status == 'preview'`，但不得当作已落盘。批读需要全部成功时检查 `value.successComplete == true`；逐页处理可检查 `value.failed == 0`，并保留续页语义，不把 `complete:false` 一律当失败。搜索只有在后继依赖精确全量结论时才要求 `value.scanComplete == true`，正文展示截断与扫描完整性不同。构建/测试仍检查真实退出码。控制器不替作者猜测任务目的，也不擅自重写图里的条件。

作者信封保留在原响应与后续上下文中，不删除或改写供应商的流、usage 或 replay state。因此，作者文本及后续重放会产生真实成本，也可能在对话界面显示。语法闭合不等于语义正确；控制器无法证明作者选定的动作适合当前任务。

## 标准模式与 PTC

标准模式的节点对应原生外层工具调用。PTC 节点对应整个 `run_code`，程序内部仍可做条件判断、批处理和数据计算。图不跨 PTC 内部子调用推进，证书只统计省掉的外层模型回调。代码字面量已冻结，不代表内部所有工具参数也在作者阶段确定。

普通 PTC 已经能合并的确定性短链应该继续合并。把一段程序拆成多个节点不会自动带来收益。完整机制针对的是程序返回后仍可省掉的模型回调。

运行流程：

1. 完整、未截断的主 Agent 响应提交图，替换旧图的未执行部分。
2. `tools/result` 提供经过宿主最终校验的真实结果；控制器绑定调用 ID、参数与结果哈希。
3. 下一次主 Agent 的 `llm/stream` 边界检查前驱、条件、文件快照、请求目录和上下文。只有宿主标记过的请求可以被替换；标题生成等辅助调用照常执行。
4. 唯一候选直接选择；多个候选选择 ID 或弃权。选择完成后先预留节点并记录审计，再生成原有工具调用格式，省去此边界的 `next()`。
5. 原有执行链继续处理工具可见性、策略、审批、取消和输出校验。`tools/execute` 在审批后再次核对快照，并在最后一次异步检查后复核实时工作目录及目录服务身份；目录漂移、取消或期间出现新输入时拒绝分派。只有这些检查通过才记录 dispatch，未执行的动作不会获得完成证书。同一个替换调用拒绝重复分派。
6. 已通过分派前检查的动作收到最终工具结果后完成证书绑定。已分派工具的失败仍可证明回调曾被省略，但不会让后续节点继续执行。审批拒绝、未分派、取消或尚未收到结果的预留没有完成证书；其调度事实由 `substitute` 记录。

新用户输入、会话/回合变化、取消、插件卸载、历史末端回退、模型/工具目录/指令变化都会丢弃旧图。模型响应期间到达的新输入也会阻止该响应提交图。状态仅在同一进程、同一 Agent 的一个回合中存活；审计文件从不用于恢复执行，不承诺跨崩溃的 exactly-once。

请求边界将 `workingDirectory.ensure(agent, signal)` 返回的实际目录纳入执行环境指纹，选定动作保存目录及目录服务身份，分派前重新读取核对；不使用仅反映初始目录的 session header。目录服务不可用或返回无效目录时透传正常模型请求，不提交或复用执行图。该检查覆盖选择后、审批等待期间的目录变化；它不把任意外部进程和后续工具内部执行纳入同一事务。

文件快照检查仅支持能够确认共享本地路径的 DSH 文件系统，单文件上限 8 MiB。检查失败或 provider 不支持时交还模型。快照在选择时和分派前各检查一次，但不把任意外部进程、后续工具执行和检查包在同一个文件系统事务里。

## 查看审计

每个回合一个独占 JSONL 文件，位置为 `${DSH_FORGE_DATA_DIR}/harnessmm/<会话ID哈希>/`；未设置环境变量时为 `~/.dsh/forge/harnessmm/`。文件含作者图、字面参数、工具结果、快照检查、选择器输入及返回、原模型回调转发、原始 usage 和证书；这是私有执行记录。每条记录带前一条哈希并同步落盘，写入失败立即停止继续复用。

从源码目录校验证书与记录链：

```powershell
node --experimental-transform-types scripts/verify-harnessmm.mjs '实际审计文件.jsonl'
```

校验器按独立图实例重建 author → 前驱回执 → selection watch → substitute → dispatch watch → dispatch → 本次回执 → certificate 的顺序。它检查图 schema/哈希、原作者回调、前驱成功条件、两阶段完整快照、调用 ID、请求指纹、执行模式和失效边界；相同内容的两次作者图不能借用彼此的回执。删除分派记录或仅保留选择阶段快照会校验失败。升级前没有实例 ID 和分派绑定的旧证书不能通过新的严格校验，不会自动补写证据。

`closed:false` 表示没有正常关闭记录，不能当成完整回合报告。普通 SDK 会给合成工具消息沿用当前模型路由；判断是否真的转发模型调用，应看此处的 `substitute`/`slow-start` 及独立适配器/供应商记录，不应直接数对话中的 assistant 步骤。哈希链只检查日志内部一致性，不是外部签名或供应商证明。

若另有独立采集的本回合完整适配器入口记录，可追加 `--requests requests.json`。文件为 `[{"role":"slow","requestHash":"..."}, ...]`；只有主 Agent 请求标为 `slow`，其他请求使用其他 role。指纹算法见 `src/harnessmm-context.ts`：对 provider、model、原始 messages 和 tools 做规范 JSON 哈希，不是 HTTP 字节哈希。校验器比较主调用的指纹及次数，并确认所有替换请求均未进入这份记录。记录完整性必须由采集方保证，不能从 HarnessMM 日志反向生成后称为独立证据。输出 `requestLedgerCompared` 表示是否进行了这项比对；本地宿主回归已使用独立适配器入口记录验证。

日志中的回调次数不是供应商 HTTP 请求总数。适配器内部重试、其他插件发起的独立请求、缓存计价和不完整 usage 需要结合宿主/供应商原始记录核算。控制器不伪造零 token usage，也不将 PTC 子调用计作旁路。

## 验证与当前结果

```powershell
pnpm run check
pnpm run test:settings
pnpm run test:harnessmm
$env:DSH_FORGE_HARNESSMM_MODULES = '实际提取目录\node_modules\@deepseek-ai'
pnpm run test:harnessmm:host
$env:DSH_FORGE_HOST_MODULES = '包含原生执行器及搜索工具的当前安装版提取目录\node_modules'
node tests/run-augment-host.mjs
```

核心契约测试不需要宿主或网络，已纳入默认测试及 CI。`pnpm test` 运行 NG 回归与 HarnessMM 核心/运行时回归，需要已构建的 sidecar；`scripts-ng/harnessmm.mjs` 通过真实 NG sidecar、SDK 结果规范化与实际 `installHarness` 事件链验证提交、歧义、预览、批读和读取去重。这里的主模型响应是本地固定流，不产生上游请求。旧版完整 AgentLoop 宿主回归仍使用 `ff_*` 工具，保留为独立的宿主生命周期证据，不能替代 NG 联合验证。宿主测试必须显式提供模块路径，缺失时失败，不会静默跳过。它使用真实 Cordis、AgentLoop、LLM 流协议、原生执行器、Node PTC 子进程、文件系统、Forge 读写和本地构建/测试；模型是本地固定响应适配器，没有上游请求。可用 `DSH_FORGE_HARNESSMM_REPORT` 指定一个尚不存在的 JSON 文件保存原始轨迹。

原生增强差分测试也固定到 `0.2.2-rc.1` 的批次执行 API，显式安装 `NativeToolExecutor`。grep 回归除检查上游 logger 能读取真实 `content`，还断言增强路径实际执行、没有静默回退。无 renderer、空渲染和渲染异常只回退一次；已完成的原生写入保留原结果对象，不会因补渲染而重试。

已验证的成功场景如下。次数是本地适配器实际入口次数，最后一次用于最终回复，不能解释为真实模型的性能预测：

| 执行条件 | 主模型适配器入口 | 完成证书 |
|---|---:|---:|
| 标准基线 | 5 | 0 |
| 标准 + HarnessMM | 2 | 3 |
| 普通 PTC 已合并整段工作 | 2 | 0 |
| 同一普通 PTC + HarnessMM | 2 | 0 |
| PTC 分成四个外层程序 + HarnessMM（机制验证） | 2 | 3 |

标准基线在这个固定驱动器中逐步调用工具；这不是标准模式的最优策略。原生同消息批量调用仍然可用，并有独立回归覆盖。以上数值证明控制流发生了替换，不能当成标准/PTC 的公平在线性能排名。

还覆盖构建/测试失败、权限拒绝、只读、文件漂移、审批阶段后漂移、取消、写入后异常、用户插话、作者途中插话、无效/截断作者输出、选择器弃权/非法返回、辅助模型调用隔离，以及构建后的插件实际挂载与落盘审计。

设置验收包含 10 项纯配置检查、17 项真实 Cordis HTTP 检查、11 项真实 TSX 状态/事件场景；宿主用同一个配置处理器驱动构建后的插件，验证关闭→开启→关闭→开启及提示段撤销，然后完成真实工具链和证书验证。这里的配置编辑器持久化接口由本地适配器替代，插件生命周期为真实 Cordis；不是对运行中桌面 profile 的部署或浏览器视觉验收。

源码链接解析另有 `pnpm run test:harnessmm:link`：设置 `DSH_FORGE_HARNESSMM_MODULES` 为包含 `dsh-app-boot` 的安装版模块目录后运行。它使用真实 `PluginPackages` 解析器与临时链接 profile，覆盖缺少 peer 时复现加载失败、标准/PTC 无本地 SDK 时完成启停与回调替换，以及不兼容本地 SDK 不遮蔽宿主 SDK。脚本的 `--expose-internals` 仅用于让普通 Node 测试进程运行宿主解析器；无需更改桌面启动参数，也不发送上游请求。

## 低成本验收

**先运行本地检查，在线最多两次起步，不为故障场景再付模型费用。** 本地测试覆盖开关、回退、取消和两种执行器，模型是固定响应适配器，上游请求为零。本机已提取的宿主目录可直接使用：

```powershell
Set-Location -LiteralPath 'D:\AI\dsh-plugins\dsh-forge'
pnpm run check
pnpm run test:settings
pnpm run test:harnessmm
$env:DSH_FORGE_HARNESSMM_MODULES = 'D:\AI\dsh-plugins\_scratch\harnessmm-full-host-20261107\node_modules\@deepseek-ai'
pnpm run test:harnessmm:host
```

开关本身不用发消息：将工具面改为未保存状态，切换 HarnessMM，确认草稿保留、状态最终生效；再切回并重新打开设置确认持久化。这几次点击没有模型调用。

若要观察在线行为，使用下方同一份真实代码验收任务。先选你常用的模式，关/开各一次；只有还需要比较另一模式才补两次：

| 运行 | 宿主模式 | HarnessMM | 用途 |
|---|---|---|---|
| A | 标准 | 关闭 | 标准基线 |
| B | 标准 | 开启 | 与 A 比较 |
| C | PTC | 关闭 | PTC 基线 |
| D | PTC | 开启 | 与 C 比较 |

每个条件只运行一次，**一个模式 2 次，完整四臂 4 次**。这是单任务可行性观察，不是统计显著的性能结论。若你主要使用 PTC，可以先 C/D；看到没有收益就停止，不必为了凑证书重跑。

固定同一源码与构建、工作目录、模型/provider、推理档位、工具面、权限和输出上限。每次新建空会话，使用相同提示词；不要带入上一次回复。先本地构建好，不在轮间改源码。记录实际缓存命中，单次观测不能消除供应商缓存和网络波动。默认或低推理档、最终回复不超过 200 字即可；宿主若支持，可固定输出上限 4096 token。作者图也占输出，若截断应记录失败，不自动提高预算重跑。工具调用上限是提示约束，不是供应商账单硬限额；已有账户费用上限可作为额外停止条件。

### 可复制提示词

四个条件使用完全相同的提示词，标准模式和 PTC 由宿主界面选择，不在提示词里模拟。任务是验收本次真实设置变更，不需要构造测试仓库、请求探针、手写 EDG 或故意拆散 PTC 程序。

```text
验收当前工作区 dsh-forge 的 HarnessMM 快速开关，只审查，不修改源码。

确认三件事：
1. 切换 HarnessMM 不会提交或丢失尚未保存的工具面/隐藏内置写入设置。
2. 开启失败不会显示为“已开启”；保存成功与实际挂载分别处理。
3. 关闭再开启不会残留或重复注册作者提示与监听器。

只查看以下文件的相关函数，总计最多 220 行：
src/client/index.tsx（ForgeSettingsPage）
src/http-plugin.ts（createConfigHandler）
src/harnessmm-plugin.ts（apply 和安装/卸载逻辑）

构建产物已提前准备好。以下检查各执行一次，任一失败即停止并报告：
node tests/run-config-api.mjs
node tests/run-config-http.mjs
node tests/run-settings-client.mjs

预算：至多 6 次外层工具调用；允许自然批处理，PTC 不要人为拆成多个程序。
不遍历仓库，不安装依赖，不调用其他模型，不跑全量测试，不自动修复或重试。
如有可确定的后续步骤，遵循当前插件协议；条件不成立就按正常流程报告。
最终最多 200 字，列出问题与位置、三项检查的退出码；未覆盖的生命周期行为如实注明。
不要根据自己的感觉宣称省了 token 或费用。达到预算仍无结论就报告现有证据并停止。
```

上述在线任务不重复运行整套宿主回归。其第 3 项的真实生命周期证据由已运行的本地宿主测试提供；模型只做有范围的源码复核。没有作者图时调度器自然透传，不能仅凭这份提示词保证出现替换。

### 每次只记录这些证据

任务完成后记录验收是否通过、供应商总费用（或输入/缓存/输出/推理 token）、耗时、`slowCallbacksForwarded`、`selectorCalls`、`certificates`。只在任务质量一致时比较费用；费用缺失就填“未知”，不能把回调数换算成收费。

在宿主实际数据目录找到本次会话/回合的 JSONL，再离线运行[审计校验器](#查看审计)。例如默认数据目录下按时间列出候选记录，确认会话对应关系后取文件路径：

```powershell
Get-ChildItem -LiteralPath "$env:USERPROFILE\.dsh\forge\harnessmm" -Filter '*.jsonl' -Recurse -File |
  Sort-Object LastWriteTime -Descending | Select-Object -First 5 FullName, LastWriteTime
```

若宿主设置了 `DSH_FORGE_DATA_DIR`，应改用那个目录下的 `harnessmm`。关闭组通常没有 HarnessMM 日志，基线费用使用供应商/宿主记录，不要求关闭组生成证书。

- `valid:true`、`closed:true`、`certificates > 0`：本地事件一致地记录了回调替换、分派和工具结果；不保证工具业务成功、任务正确或供应商账单减少。独立请求记录比对另看 `requestLedgerCompared`。
- `certificates:0`：可能没有作者图、图被拒绝、条件不满足，或 PTC 已合并工作。结合 `author` / `author-rejected` / `invalidate` 记录判断，**不要自动再跑一轮**。
- `selectorCalls` 在默认 `abstain` 配置应为 0。若大于 0，检查是否遗留了 `selector:model`。
- `closed:false` 或校验失败：记录不完整或不一致，不能列为完整成功回合。先离线定位，不让模型替你重试。

省略回调不等于必然省钱：作者图和后续上下文重放有成本，原本已合并的 PTC 尤其可能没有增益。达到验收条件即可结束，不为获得正收益而增加试验次数。

相关实现：`src/harnessmm-graph.ts`、`src/harnessmm.ts`、`src/harnessmm-audit.ts`、`src/harnessmm-context.ts`、`src/harnessmm-plugin.ts`。论文依据：[EDG/GDR/CCS](https://arxiv.org/html/2610.32813v1#S4.SS1)；[核心与配套优化的区别](https://arxiv.org/html/2610.32813v1#A4.SS5)。此前 `experiments/guarded-continuation/` 的 P0 协议和原始结果保留原样，不能用它替代这里的运行时验证。

## 论文机制覆盖对照（2026-11-14 逐项核对）

| 论文机制（arXiv 2610.32813） | 实现 | 状态 |
|---|---|---|
| EDG 有界无环图（≤8 节点、拓扑有序、字面参数、64 KiB） | `harnessmm-graph.ts validateGraph` | ✅ |
| 公共执行守卫（只消费已观察回执） | `matches` over `state.receipts`（controller.choose/observe） | ✅ |
| GDR 跨工具转换保留图 | controller state + consumed/receipts 累积；宿主测试 staged PTC 3 证书 | ✅ |
| CCS 回调替换 + 证书 κ（图哈希/决策 ID/前驱回执/精确参数/工具回执/被省回调 ID） | `observe` 的 certificate 事件 + `choose` 的 substitute 预留 | ✅ |
| 证书 omission 审计（N_slow 差 ≥1、请求账本比对） | 哈希链 JSONL + `verifyAudit --requests`（requestLedgerCompared） | ✅ |
| 类型化选择器：唯一就绪节点零 token 直选 | `ready.length === 1 ? ready[0].id : select(...)` | ✅ |
| 慢路径回退（弃权/空图/守卫不满足/新语义决策） | 全部失效路径 invalidate 后交还 next() | ✅ |
| 执行算法六步（边界注册→回执摄取→就绪集→选择→执行+证书→回退/再授权） | plugin 事件环 + controller | ✅ |
| 字面闭合（语法检查 + 候选成员审计）；语义闭合另行评分 | args 字面 JSON + `available.has(name)`；schema 校验留在宿主分派 | ✅ |
| 参数不可变（作者后冻结；选择器无参数接口；分派前比对） | `frozen(graph)` + beforeDispatch/observe 的 canonical 比对 | ✅ |
| 依赖尊重执行（完成映射、无环、每节点实例至多一次分派） | `after ⊆ receipts`、拓扑校验、`dispatched`/`consumed` 集合 | ✅ |
| 选择器约束（省略轨迹/慢理由；非规范观察先弃权；回执哈希绑定） | `selectorPayload` 省略 assistant/tool；未知来源与 >32 KiB 弃权；前驱按 SHA-256 去重 | ✅（见偏差①） |
| 运行时准入阈值（Eq.3 的运行时化：多候选要求 n − selectorCap > threshold；单候选确定性提交；n=上一真实慢调用 usage，未知放行并记录） | plugin choose 门 + `lastSlowUsage` + `admissionThresholdTokens`（默认 1024） | ✅（对齐官方桌面插件） |
| 被替换轮次的合成 thinking 块（思考模式端点拒绝无配对 reasoning 的工具调用轮） | `SYNTHETIC_THINKING` reasoning 块 + `synthetic-thinking` 审计事件 | ✅（对齐官方桌面插件） |
| 选择器路由覆盖（思考网关只收思考请求，需独立 provider/model） | `selectorProvider`/`selectorModel` 配置，空=复用边界请求路由 | ✅（对齐官方桌面插件） |
| 失效边界（新输入/压缩/取消/换向/卸载/历史回退/surface 变化） | compactionFingerprint + confirmHistory + 全部 invalidate 路径 | ✅ |
| 宿主权限/动作空间不扩大；证书只证 omission | `available` 取自当前请求工具面；分派走原链并在审批后复核 | ✅ |
| 选择器单 token 解码 + logprob | 32 token `{"id":...}` JSON 请求 | ⚠️ 偏差① |
| 提高出图率的作者杠杆 | 仅启用时注入完整作者协议与 NG 业务条件示例；普通工具 schema 不携带 EDG 要求，开关与提示生命周期一致 | ✅ |
| C_removed > C_introduced / 完整任务记账 / break-even | usage 全记入审计；四臂比较协议已写入本文档 | ⚠️ 待在线四臂 |
| 20/20/60 划分、McNemar/自助法、机制消融 | 评测方法论，非运行时代码；enabled=false 臂 + ineligible-envelope 回归覆盖部分消融 | ⚠️ 待在线 |
| RSI 离线自改进循环 | 未实现（作者提示仅人工离线修订一次） | ❌ 有意不做 |
| QA terminal / coding action bank / visual 配套适配器 | 未移植；DSH 集成用通用机制 + Forge 原生工具面承担 coding 路径 | ❌ 有意不做 |

偏差说明：① 论文选择器是单 token + logprob 的 Jev 式读取；当前宿主 SDK 不暴露 logprob，实现用 32-token JSON 选择请求并全额计费入审计（`usage` 事件）。② 论文选择器省略技能目录等约束文本；DSH 实现按原顺序保留全部 system/developer/user 指令（约束保全优先于选择器 token 节省），技能/时间上下文一并保留。
