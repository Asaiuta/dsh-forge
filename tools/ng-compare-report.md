# ng-compare — 旧 forge vs forge-core 能力对比

- 运行时间：2026-11-14T10:59:06.891Z（耗时见 JSON）
- 语料：ng worktree 自身（4055 文件，只读场景）+ 系统临时目录副本（写场景，已清理）
- 旧侧：D:\AI\dsh-plugins\dsh-forge lib/（ff_read/ff_glob 走 src transform-types）
- 新侧：D:\AI\dsh-plugins\dsh-forge-ng\rust_indexer\target\release\dsh_forge_indexer.exe（协议 v2 直连）
- token 计量：js-tiktoken o200k_base；字节 = rendered UTF-8

## 场景矩阵

| # | 场景 | 旧 pass | 旧 calls | 旧 B | 旧 tok | 新 pass | 新 calls | 新 B | 新 tok | Δtok |
|---|---|---|---|---|---|---|---|---|---|---|
| 01 | fuzzy 名称命中/弱命中标注 | pass | 3 | 2623 | 902 | pass | 2 | 941 | 275 | -627 |
| 02 | path glob 含排除 | pass | 2 | 2270 | 803 | pass | 1 | 1088 | 385 | -418 |
| 03 | content fuzzy/plain/regex/multi(2 字面量) | pass | 4 | 11438 | 3199 | pass | 4 | 13671 | 3769 | 570 |
| 04 | 输出四态 content/files/count/summary | pass | 4 | 5160 | 1591 | pass | 4 | 9505 | 2805 | 1214 |
| 05 | 空页缺席诊断 | pass | 3 | 1844 | 691 | pass | 2 | 24 | 8 | -683 |
| 06 | overlay 新鲜度（写后即搜） | pass | 4 | 457 | 130 | pass | 3 | 221 | 65 | -65 |
| 07 | 单文件读整读/续读（90 KiB 文件） | pass | 2 | 97316 | 24400 | pass | 2 | 97318 | 24402 | 2 |
| 08 | 符号读（path#Symbol + ff_symbols） | pass | 2 | 2723 | 704 | pass | 1 | 2632 | 675 | -29 |
| 09 | 批读（1-20 文件） | pass | 1 | 3493 | 975 | pass | 1 | 1151 | 420 | -555 |
| 10 | 单文件 5 处编辑（一批） | pass | 1 | 495 | 172 | pass | 1 | 174 | 59 | -113 |
| 11 | 多文件编辑（旧 N 轮 / 新 1 轮） | pass | 3 | 794 | 228 | pass | 1 | 122 | 41 | -187 |
| 12 | 漂移重锚（expect ±20 行） | pass | 1 | 505 | 143 | pass | 1 | 211 | 56 | -87 |
| 13 | 歧义票据（不写入） | pass | 2 | 539 | 182 | pass | 2 | 381 | 149 | -33 |
| 14 | CAS 拒绝（revision/snapshot 失配） | pass | 4 | 1126 | 337 | pass | 4 | 1023 | 369 | 32 |
| 15 | 语法错误拒绝 | pass | 1 | 17 | 7 | pass | 1 | 220 | 48 | 41 |
| 16 | history 查询 | pass | 2 | 373 | 116 | pass | 2 | 240 | 87 | -29 |
| 17 | rollback dryRun+执行 | pass | 3 | 537 | 144 | pass | 3 | 529 | 163 | 19 |
| 18 | trace dependencies | pass | 2 | 5626 | 1659 | pass | 1 | 1331 | 398 | -1261 |
| 19 | 页幅/cursor 翻页边界 | pass | 6 | 6722 | 2417 | pass | 5 | 6712 | 2415 | -2 |
| 20 | prompt 面（常驻 schema + 引导，o200k） | pass | 0 | 6070 | 6070 | pass | 0 | 0 | 0 | -6070 |

## 结论

- 旧侧 20/20 场景通过。
- 新侧 20/20 场景通过。
- 常驻 prompt（full 11 工具 + 引导，o200k）：旧 6070 tok，新 2413 tok，§0 目标 ≤2,400 tok。

## 场景明细

### 01 fuzzy 名称命中/弱命中标注
- 旧: pass=true calls=3 2623B 902tok 546ms
  - detail: `{"weakAnnotated":true,"fuzzyHit":"tools/ng-compare-report.json"}`
- 新: pass=true calls=2 941B 275tok 85ms
  - detail: `{"fuzzyHit":"tools/ng-compare.mjs"}`

### 02 path glob 含排除
- 旧: pass=true calls=2 2270B 803tok 117ms
  - detail: `{"included":30,"withoutExclusion":31}`
- 新: pass=true calls=1 1088B 385tok 21ms
  - detail: `{"included":30}`

### 03 content fuzzy/plain/regex/multi(2 字面量)
- 旧: pass=true calls=4 11438B 3199tok 107ms
  - detail: `{"fuzzy":30,"plain":22,"regex":28,"multi":30}`
- 新: pass=true calls=4 13671B 3769tok 201ms
  - detail: `{"fuzzy":36,"plain":22,"regex":28,"multi":43}`

### 04 输出四态 content/files/count/summary
- 旧: pass=true calls=4 5160B 1591tok 130ms
  - detail: `{"files":46,"counts":46,"totalMatched":115}`
- 新: pass=true calls=4 9505B 2805tok 200ms
  - detail: `{"files":44,"totalMatched":108}`

### 05 空页缺席诊断
- 旧: pass=true calls=3 1844B 691tok 135ms
  - detail: `{"scopeNote":true,"globShapeNote":true,"absentNote":true}`
- 新: pass=true calls=2 24B 8tok 82ms
  - detail: `{"scopeNote":true,"absentNote":true}`

### 06 overlay 新鲜度（写后即搜）
- 旧: pass=true calls=4 457B 130tok 365ms
  - detail: `{"freshVisible":true,"staleShadowed":true}`
- 新: pass=true calls=3 221B 65tok 125ms
  - detail: `{"freshVisible":true,"staleShadowed":true}`

### 07 单文件读整读/续读（90 KiB 文件）
- 旧: pass=true calls=2 97316B 24400tok 156ms
  - detail: `{"totalLines":1483,"pages":2}`
- 新: pass=true calls=2 97318B 24402tok 206ms
  - detail: `{"pages":2,"revision":"bf25ce1b8879"}`

### 08 符号读（path#Symbol + ff_symbols）
- 旧: pass=true calls=2 2723B 704tok 116ms
  - detail: `{"symbolLines":"73-120"}`
- 新: pass=true calls=1 2632B 675tok 32ms
  - detail: `{"symbol":"createSearchTool"}`

### 09 批读（1-20 文件）
- 旧: pass=true calls=1 3493B 975tok 14ms
  - detail: `{"items":4,"renderedBytes":3493}`
- 新: pass=true calls=1 1151B 420tok 8ms
  - detail: `{"items":3}`

### 10 单文件 5 处编辑（一批）
- 旧: pass=true calls=1 495B 172tok 124ms
  - detail: `{"batch":1,"applied":5}`
- 新: pass=true calls=1 174B 59tok 46ms
  - detail: `{"applied":5}`

### 11 多文件编辑（旧 N 轮 / 新 1 轮）
- 旧: pass=true calls=3 794B 228tok 312ms
  - detail: `{"calls":3,"note":"single-file tool: N files cost N rounds"}`
- 新: pass=true calls=1 122B 41tok 71ms
  - detail: `{"calls":1,"note":"files+steps batch: 1 round"}`

### 12 漂移重锚（expect ±20 行）
- 旧: pass=true calls=1 505B 143tok 5121ms
  - detail: `{"drift":16}`
- 新: pass=true calls=1 211B 56tok 42ms
  - detail: `{"drift":16}`

### 13 歧义票据（不写入）
- 旧: pass=true calls=2 539B 182tok 162ms
  - detail: `{"ticket":true,"candidates":2}`
- 新: pass=true calls=2 381B 149tok 63ms
  - detail: `{"ticket":true}`

### 14 CAS 拒绝（revision/snapshot 失配）
- 旧: pass=true calls=4 1126B 337tok 433ms
  - detail: `{"rounds":4,"note":"CAS needs a trace capture round (snapshotId), not a read receipt"}`
- 新: pass=true calls=4 1023B 369tok 47ms
  - detail: `{"rounds":3,"note":"read receipt carries revision: zero extra rounds"}`

### 15 语法错误拒绝
- 旧: pass=true calls=1 17B 7tok 63ms
  - detail: `{"refused":true}`
- 新: pass=true calls=1 220B 48tok 56ms
  - detail: `{"refused":true}`

### 16 history 查询
- 旧: pass=true calls=2 373B 116tok 138ms
  - detail: `{"items":1}`
- 新: pass=true calls=2 240B 87tok 55ms
  - detail: `{"items":1}`

### 17 rollback dryRun+执行
- 旧: pass=true calls=3 537B 144tok 193ms
  - detail: `{"planStatus":"plan","appliedStatus":"applied"}`
- 新: pass=true calls=3 529B 163tok 66ms
  - detail: `{"planStatus":"plan","appliedStatus":"applied"}`

### 18 trace dependencies
- 旧: pass=true calls=2 5626B 1659tok 1739ms
  - detail: `{"depsText":"## Trace file:rust_indexer/src/main.rs\n- rust 静态文件依赖；构建元数据仅读取，不执行构建命令、宏或包加载器。\n### 依赖（21） / 被依赖（1）\n- → `rust_indexer/src/absence.rs` · L20 · rust_mod · certain/r"}`
- 新: pass=true calls=1 1331B 398tok 65ms
  - detail: `{"renderedHead":"rust_indexer/src/main.rs (rust)\n  absence -> rust_indexer/src/absence.rs\n  budget -> rust_indexer/src/budget.rs\n  candidates -> rust_indexer/src/candidates.rs\n "}`

### 19 页幅/cursor 翻页边界
- 旧: pass=true calls=6 6722B 2417tok 148ms
  - detail: `{"pages":6,"hits":150,"page1Bytes":1307}`
- 新: pass=true calls=5 6712B 2415tok 81ms
  - detail: `{"pages":5,"hits":150}`

### 20 prompt 面（常驻 schema + 引导，o200k）
- 旧: pass=true calls=0 6070B 6070tok 2045ms
  - detail: `{"schemas":11,"nativeTokens":5693,"ptcTsTokens":7991,"ptcPyTokens":9482,"guidanceTokens":377,"residentTokens":6070,"residentBytes":6070,"metrics":{"native":5693,"ptcTypescript":7991,"ptcPython":9482,"guidance":377}}`
- 新: pass=true calls=0 0B 0tok 247ms
  - detail: `{"schemas":6,"nativeTokens":2181,"guidanceTokens":232,"residentTokens":2413,"residentBytes":10985}`
