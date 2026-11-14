现有工具支持可选操作去重、任务交接、引用证据和 Rust feature 选择，full 工具数量仍为 9。这些能力独立实现，未引入外部 ProjectForge 的 daemon、预设覆盖或 vendor 代码。

**一次批量修改与可查询回执。**

```js
ff_edit({
  path: "src/store.ts", match: "literal",
  steps: [{find: "oldA", replaceWith: "newA"}, {find: "oldB", replaceWith: "newB"}],
  reason: "修复两个独立分支", receipt: "diff", operationId: "fix-store-1"
})
```

`operationId` 可用于 ff_edit 的编辑、ff_file 的写操作、ff_rollback 的实际回退，以及 ff_project 的变更。省略时无需额外调用。同一会话和调用工作区中，相同 ID、工具和参数返回原始结果，不再次写入；不同参数或其他会话不能复用该 ID。ID 为 1–80 个 ASCII 字母、数字或 `_ . : -`。

超时或断连后使用 `ff_history({operationId:"fix-store-1"})`。状态区分 running、committed、completed、rejected、unknown。文件提交通过现有账本关联；项目最近一次带 ID 的变更把关联信息与项目一起原子保存。没有确定回执时，重复请求拒绝重新执行；unknown 不是“没有写入”。需要检查当前文件、项目和历史后再决定下一步，不能自动换 ID 重试。后来的带 ID 项目变更可能覆盖最近项目关联，此时未完成的旧回执仍保守地显示 unknown。

去重保存在当前私有工作区存储中；清除该存储也会清除去重记录。它遵循现有单宿主写入锁约束，不提供分布式事务。原始文件事务的恢复继续由账本负责。

回执超过统一字节预算时，返回 `receiptComplete:false` 和完整 `operationReceiptRef`。使用 `ff_history({detail:"receipt",receiptRef:operationReceiptRef})` 并按 cursor 取完所有 JSON 片段；归档为 `{version:1,kind:"tool-receipt",tool,value}`。不得把首页或截断展示当作完整证据。

**可选任务归属与接力。**

日常计划继续使用 todo_write 镜像，不需要重建任务。仅需要跨会话接力的任务，在 `ff_project action=task_add/task_update` 中设置 `coordinated:true`。任务页返回 coordination 的 owner、revision、依赖数和证据是否存在；完整依赖与证据用 `get detail=record taskId=...` 读取。

对协调任务的变更仍检查项目 revision，并检查 taskRevision。施工时带 projectId/taskId 即可在提交前认领未占用任务，编辑回执的 taskContext 返回认领后的项目和任务版本。认领发生在文件提交之前；失败或进程中断可能保留认领，不能据此断言文件已修改。可用 release 显式释放。

`action=task_update` 的 taskAction 支持：

- claim：认领已经就绪的任务；普通施工无需预先调用。
- handoff：提供 expectedOwner、taskRevision、reason；接手会话默认为调用者，也可由原 owner 指定 targetSessionId。拒绝旧 owner/版本及无关会话代交接。
- release：当前 owner 提供 reason，任务恢复 pending。
- complete：当前 owner 提供 evidence `{summary,check}`，完成任务。
- advance：同次调用完成当前任务，并通过 nextTaskId、nextTaskRevision 认领下一项。

dependencies 只能引用同项目的协调任务，拒绝环；前置任务必须 done 且有完成证据。evidence 明确记录为 reported，不代表编译器或测试自动认证。协调任务的状态由以上转换控制，Todo 镜像不会越过该状态机；未启用协调的任务保持原来的镜像行为。普通文本编辑的语法默认策略保持原契约，构建/类型正确性仍由项目编译器与测试验证。

**管理界面入口与测试。**

打开台账并选择工程：

- 「计划」：点击任务展开操作，普通任务通过「编辑 → 启用协作」加入协调；随后可分配执行会话、交接、编辑前置依赖、填写完成依据，或完成并让原执行会话领取下一项。「查看依据」展示保存的结论、检查方式、提交者和时间。
- 顶部「… → 操作记录」：列出当前工程带 operationId 的请求；可按 ID 查询、打开关联批次、分段读取完整回执。切换到「工作区全部施工」可查看当前工作区的全部操作记录。
- 仍保留「计划、施工线、文件、详情、Git」五个主页，页签显示任务/批次/文件计数；计划显示完成进度，施工线支持即时关键词筛选。文件与参与者的增删行数来自历史快照，无法统计的变更明确标记。说明通过可键盘操作的信息图标展开；完成、交接、取消及人工验收保留后果提示。

管理界面可以分配和管理任务，但不会冒充模型会话：交接操作者和完成依据提交者记为「管理界面」，任务 owner 仍为选中的会话。选择项来自当前工作区宿主会话及既有任务/Todo 中已登记的会话；并发变更仍检查工程和任务版本，失败保留表单输入，不自动覆盖新版本。

「请求取消」需要再次确认，只向当前宿主内仍活动的操作发送 AbortSignal；执行代码在取消检查点停止。已提交的文件和项目改动不会回滚，最终状态可能仍是「已提交」。进程中断后无法确认的结果显示「待核对」，不能据此换 ID 重复提交。未带 operationId 的旧请求没有操作记录，普通施工仍在「变更」页查看。

列表和回执续页均校验内容快照；状态或正文变化后拒绝拼接旧页，可刷新记录或重新读取回执。未载完的回执明确标记，不计为完整证据。

可用两个同工作区会话测试：先创建两项协调任务，设置第二项依赖第一项；将第一项分配给会话 A，再交给 B，填写依据并领取第二项。第一项应显示完成依据，第二项 owner 应是 B。打开表单后从另一会话更新工程，再提交旧表单，应收到版本冲突且草稿仍在。操作取消应选择正在执行、带 operationId 的请求；已结束的请求不提供取消按钮。

**引用候选合并在 ff_symbols 中。**

```js
ff_symbols({view:"references",path:"src/math.ts",symbol:"calc",glob:"src/**/*.ts"})
```

path 指向定义文件，symbol 为精确声明名，扫描范围为当前工作区；支持 limit/cursor。结果区分 import-binding、code-lexical、dispatch-key、non-code，带文件、行列、短预览及对应源哈希。直接相对路径的 JS/TS named import 可识别别名；遮蔽作用域中的同名变量与普通对象属性不会因此升级成导入绑定。

这不是完整 LSP 引用或自动重命名分析：不证明类型、动态分派、默认/命名空间导入和传递 re-export。忽略常见生成目录及根 .gitignore；单次最多 512 个选中文件、8 MiB 文本及 5000 个候选。scanComplete=false 时必须按 glob 缩小并覆盖剩余范围；分页完成也不代表语义覆盖全部可能调用。源文件或清单变化会拒绝旧游标，避免静默混合快照。正文始终可按返回的路径和行号读取。

**Rust 运行配置。**

```js
ff_edit({action:"eval",path:"src/lib.rs",sourceSymbol:"tests::gated",
  package:"my_crate",features:["special"],testTarget:"my_crate"})
```

只运行已有的精确 Cargo 测试，保持 --offline、宿主子进程/沙箱策略与总截止时间。package 必须包含选中的源文件，features 为受限名称数组；不会把它们拼成 shell 命令。成功证据记录实际包和 features。JS/Python 拒绝这些 Rust 专用参数。大结果继续用 resultId/offset 获取，无需重新执行。

回归入口：`pnpm test:absorbed`、`pnpm test:references`、`pnpm test:project-ui` 以及现有 `tests/run-symbol-eval.mjs`；前三项已加入完整 test 链。界面行为与导航断言还包含在 `test:repair` 中。
