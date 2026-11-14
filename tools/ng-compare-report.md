# ng-compare — 旧 forge vs forge-core 能力对比

- 运行时间：2026-11-14T11:18:18.180Z（耗时见 JSON）
- 语料：ng worktree 自身（4058 文件，只读场景）+ 系统临时目录副本（写场景，已清理）
- 旧侧：D:\AI\dsh-plugins\dsh-forge lib/（ff_read/ff_glob 走 src transform-types）
- 新侧：D:\AI\dsh-plugins\dsh-forge-ng\rust_indexer\target\release\dsh_forge_indexer.exe（协议 v2 直连）
- token 计量：js-tiktoken o200k_base；字节 = rendered UTF-8

## 场景矩阵

| # | 场景 | 旧 pass | 旧 calls | 旧 B | 旧 tok | 新 pass | 新 calls | 新 B | 新 tok | Δtok |
|---|---|---|---|---|---|---|---|---|---|---|
| 01 | fuzzy 名称命中/弱命中标注 | pass | 3 | 2623 | 902 | pass | 2 | 941 | 275 | -627 |
| 02 | path glob 含排除 | pass | 2 | 2270 | 803 | pass | 1 | 1088 | 385 | -418 |
| 03 | content fuzzy/plain/regex/multi(2 字面量) | pass | 4 | 11370 | 3179 | pass | 4 | 13671 | 3769 | 590 |
| 04 | 输出四态 content/files/count/summary | pass | 4 | 5169 | 1577 | pass | 4 | 9530 | 2811 | 1234 |
| 05 | 空页缺席诊断 | pass | 3 | 1814 | 693 | pass | 2 | 24 | 8 | -685 |
| 06 | overlay 新鲜度（写后即搜） | pass | 4 | 457 | 130 | pass | 3 | 221 | 65 | -65 |
| 07 | 单文件读整读/续读（90 KiB 文件） | pass | 2 | 97350 | 24391 | pass | 2 | 97352 | 24393 | 2 |
| 08 | 符号读（path#Symbol + ff_symbols） | pass | 2 | 2723 | 704 | pass | 1 | 2632 | 675 | -29 |
| 09 | 批读（1-20 文件） | pass | 1 | 3585 | 1013 | pass | 1 | 1243 | 451 | -562 |
| 10 | 单文件 5 处编辑（一批） | pass | 1 | 495 | 172 | pass | 1 | 174 | 59 | -113 |
| 11 | 多文件编辑（旧 N 轮 / 新 1 轮） | pass | 3 | 794 | 228 | pass | 1 | 122 | 41 | -187 |
| 12 | 漂移重锚（expect ±20 行） | pass | 1 | 505 | 142 | pass | 1 | 211 | 56 | -86 |
| 13 | 歧义票据（不写入） | pass | 2 | 539 | 186 | pass | 2 | 381 | 139 | -47 |
| 14 | CAS 拒绝（revision/snapshot 失配） | pass | 4 | 1126 | 336 | pass | 4 | 1023 | 369 | 33 |
| 15 | 语法错误拒绝 | pass | 1 | 17 | 7 | pass | 1 | 220 | 48 | 41 |
| 16 | history 查询 | pass | 2 | 373 | 116 | pass | 2 | 240 | 87 | -29 |
| 17 | rollback dryRun+执行 | pass | 3 | 537 | 144 | pass | 3 | 529 | 163 | 19 |
| 18 | trace dependencies | pass | 2 | 5626 | 1659 | pass | 1 | 1331 | 398 | -1261 |
| 19 | 页幅/cursor 翻页边界 | pass | 6 | 6722 | 2417 | pass | 5 | 6712 | 2415 | -2 |
| 20 | prompt 面（常驻 schema + 引导，o200k） | pass | 0 | 6070 | 6070 | pass | 0 | 0 | 0 | -6070 |

## 结论

- 旧侧 20/20 场景通过。
- 新侧 20/20 场景通过。
- 常驻 prompt（full 11 工具 + 引导，o200k）：旧 6070 tok，新 2853 tok，§0 目标 ≤2,400 tok。

## 场景明细

### 01 fuzzy 名称命中/弱命中标注
- 旧: pass=true calls=3 2623B 902tok 787ms
  - detail: `{"weakAnnotated":true,"fuzzyHit":"tools/ng-compare-report.json"}`
- 新: pass=true calls=2 941B 275tok 79ms
  - detail: `{"fuzzyHit":"tools/ng-compare.mjs"}`

### 02 path glob 含排除
- 旧: pass=true calls=2 2270B 803tok 241ms
  - detail: `{"included":30,"withoutExclusion":31}`
- 新: pass=true calls=1 1088B 385tok 21ms
  - detail: `{"included":30}`

### 03 content fuzzy/plain/regex/multi(2 字面量)
- 旧: pass=true calls=4 11370B 3179tok 138ms
  - detail: `{"fuzzy":30,"plain":22,"regex":28,"multi":30}`
- 新: pass=true calls=4 13671B 3769tok 182ms
  - detail: `{"fuzzy":36,"plain":22,"regex":28,"multi":43}`

### 04 输出四态 content/files/count/summary
- 旧: pass=true calls=4 5169B 1577tok 239ms
  - detail: `{"files":46,"counts":46,"totalMatched":115}`
- 新: pass=true calls=4 9530B 2811tok 212ms
  - detail: `{"files":44,"totalMatched":108}`

### 05 空页缺席诊断
- 旧: pass=true calls=3 1814B 693tok 274ms
  - detail: `{"scopeNote":true,"globShapeNote":true,"absentNote":true}`
- 新: pass=true calls=2 24B 8tok 95ms
  - detail: `{"scopeNote":true,"absentNote":true}`

### 06 overlay 新鲜度（写后即搜）
- 旧: pass=true calls=4 457B 130tok 618ms
  - detail: `{"freshVisible":true,"staleShadowed":true}`
- 新: pass=true calls=3 221B 65tok 127ms
  - detail: `{"freshVisible":true,"staleShadowed":true}`

### 07 单文件读整读/续读（90 KiB 文件）
- 旧: pass=true calls=2 97350B 24391tok 212ms
  - detail: `{"totalLines":1475,"pages":2}`
- 新: pass=true calls=2 97352B 24393tok 127ms
  - detail: `{"pages":2,"revision":"06556683fb88"}`

### 08 符号读（path#Symbol + ff_symbols）
- 旧: pass=true calls=2 2723B 704tok 342ms
  - detail: `{"symbolLines":"73-120"}`
- 新: pass=true calls=1 2632B 675tok 28ms
  - detail: `{"symbol":"createSearchTool"}`

### 09 批读（1-20 文件）
- 旧: pass=true calls=1 3585B 1013tok 26ms
  - detail: `{"items":4,"renderedBytes":3585}`
- 新: pass=true calls=1 1243B 451tok 9ms
  - detail: `{"items":3}`

### 10 单文件 5 处编辑（一批）
- 旧: pass=true calls=1 495B 172tok 336ms
  - detail: `{"batch":1,"applied":5}`
- 新: pass=true calls=1 174B 59tok 48ms
  - detail: `{"applied":5}`

### 11 多文件编辑（旧 N 轮 / 新 1 轮）
- 旧: pass=true calls=3 794B 228tok 476ms
  - detail: `{"calls":3,"note":"single-file tool: N files cost N rounds"}`
- 新: pass=true calls=1 122B 41tok 74ms
  - detail: `{"calls":1,"note":"files+steps batch: 1 round"}`

### 12 漂移重锚（expect ±20 行）
- 旧: pass=true calls=1 505B 142tok 177ms
  - detail: `{"drift":16}`
- 新: pass=true calls=1 211B 56tok 44ms
  - detail: `{"drift":16}`

### 13 歧义票据（不写入）
- 旧: pass=true calls=2 539B 186tok 352ms
  - detail: `{"ticket":true,"candidates":2}`
- 新: pass=true calls=2 381B 139tok 89ms
  - detail: `{"ticket":true}`

### 14 CAS 拒绝（revision/snapshot 失配）
- 旧: pass=true calls=4 1126B 336tok 1289ms
  - detail: `{"rounds":4,"note":"CAS needs a trace capture round (snapshotId), not a read receipt"}`
- 新: pass=true calls=4 1023B 369tok 48ms
  - detail: `{"rounds":3,"note":"read receipt carries revision: zero extra rounds"}`

### 15 语法错误拒绝
- 旧: pass=true calls=1 17B 7tok 144ms
  - detail: `{"refused":true}`
- 新: pass=true calls=1 220B 48tok 30ms
  - detail: `{"refused":true}`

### 16 history 查询
- 旧: pass=true calls=2 373B 116tok 368ms
  - detail: `{"items":1}`
- 新: pass=true calls=2 240B 87tok 66ms
  - detail: `{"items":1}`

### 17 rollback dryRun+执行
- 旧: pass=true calls=3 537B 144tok 429ms
  - detail: `{"planStatus":"plan","appliedStatus":"applied"}`
- 新: pass=true calls=3 529B 163tok 82ms
  - detail: `{"planStatus":"plan","appliedStatus":"applied"}`

### 18 trace dependencies
- 旧: pass=true calls=2 5626B 1659tok 2688ms
  - detail: `{"depsText":"## Trace file:rust_indexer/src/main.rs\n- rust 静态文件依赖；构建元数据仅读取，不执行构建命令、宏或包加载器。\n### 依赖（21） / 被依赖（1）\n- → `rust_indexer/src/absence.rs` · L20 · rust_mod · certain/r"}`
- 新: pass=true calls=1 1331B 398tok 66ms
  - detail: `{"renderedHead":"rust_indexer/src/main.rs (rust)\n  absence -> rust_indexer/src/absence.rs\n  budget -> rust_indexer/src/budget.rs\n  candidates -> rust_indexer/src/candidates.rs\n "}`

### 19 页幅/cursor 翻页边界
- 旧: pass=true calls=6 6722B 2417tok 186ms
  - detail: `{"pages":6,"hits":150,"page1Bytes":1307}`
- 新: pass=true calls=5 6712B 2415tok 98ms
  - detail: `{"pages":5,"hits":150}`

### 20 prompt 面（常驻 schema + 引导，o200k）
- 旧: pass=true calls=0 6070B 6070tok 2753ms
  - detail: `{"schemas":11,"nativeTokens":5693,"ptcTsTokens":7991,"ptcPyTokens":9482,"guidanceTokens":377,"residentTokens":6070,"residentBytes":6070,"metrics":{"native":5693,"ptcTypescript":7991,"ptcPython":9482,"guidance":377}}`
- 新: pass=true calls=0 0B 0tok 336ms
  - detail: `{"schemas":10,"nativeTokens":2613,"guidanceTokens":240,"residentTokens":2853,"residentBytes":13082}`
