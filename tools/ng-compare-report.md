# ng-compare — 旧 forge vs forge-core 能力对比

- 运行时间：2026-11-14T10:29:42.318Z（耗时见 JSON）
- 语料：ng worktree 自身（4231 文件，只读场景）+ 系统临时目录副本（写场景，已清理）
- 旧侧：D:\AI\dsh-plugins\dsh-forge lib/（ff_read/ff_glob 走 src transform-types）
- 新侧：D:\AI\dsh-plugins\dsh-forge-ng\rust_indexer\target\release\dsh_forge_indexer.exe（协议 v2 直连）
- token 计量：js-tiktoken o200k_base；字节 = rendered UTF-8

## 场景矩阵

| # | 场景 | 旧 pass | 旧 calls | 旧 B | 旧 tok | 新 pass | 新 calls | 新 B | 新 tok | Δtok |
|---|---|---|---|---|---|---|---|---|---|---|
| 01 | fuzzy 名称命中/弱命中标注 | pass | 3 | 2838 | 945 | pass | 2 | 941 | 275 | -670 |
| 02 | path glob 含排除 | pass | 2 | 2270 | 803 | pass | 1 | 1088 | 385 | -418 |
| 03 | content fuzzy/plain/regex/multi(2 字面量) | pass | 4 | 11542 | 3238 | pass | 4 | 19207 | 5430 | 2192 |
| 04 | 输出四态 content/files/count/summary | pass | 4 | 5148 | 1579 | pass | 4 | 14413 | 4257 | 2678 |
| 05 | 空页缺席诊断 | pass | 3 | 1838 | 691 | FAIL | 0 | 0 | 0 | -691 |
| 06 | overlay 新鲜度（写后即搜） | pass | 4 | 457 | 130 | pass | 3 | 221 | 65 | -65 |
| 07 | 单文件读整读/续读（90 KiB 文件） | pass | 2 | 97316 | 24400 | pass | 2 | 97318 | 24402 | 2 |
| 08 | 符号读（path#Symbol + ff_symbols） | pass | 2 | 2722 | 704 | pass | 1 | 2632 | 675 | -29 |
| 09 | 批读（1-20 文件） | pass | 1 | 3493 | 975 | pass | 1 | 1151 | 420 | -555 |
| 10 | 单文件 5 处编辑（一批） | pass | 1 | 495 | 172 | pass | 1 | 174 | 59 | -113 |
| 11 | 多文件编辑（旧 N 轮 / 新 1 轮） | pass | 3 | 794 | 228 | pass | 1 | 122 | 41 | -187 |
| 12 | 漂移重锚（expect ±20 行） | pass | 1 | 505 | 144 | pass | 1 | 211 | 56 | -88 |
| 13 | 歧义票据（不写入） | pass | 2 | 539 | 184 | pass | 2 | 381 | 146 | -38 |
| 14 | CAS 拒绝（revision/snapshot 失配） | pass | 4 | 1126 | 333 | pass | 4 | 1023 | 365 | 32 |
| 15 | 语法错误拒绝 | pass | 1 | 17 | 7 | pass | 1 | 220 | 48 | 41 |
| 16 | history 查询 | pass | 2 | 373 | 116 | pass | 2 | 240 | 86 | -30 |
| 17 | rollback dryRun+执行 | pass | 3 | 537 | 144 | pass | 3 | 529 | 161 | 17 |
| 18 | trace dependencies | pass | 2 | 5550 | 1636 | pass | 1 | 1290 | 386 | -1250 |
| 19 | 页幅/cursor 翻页边界 | pass | 6 | 6722 | 2417 | pass | 5 | 6712 | 2415 | -2 |
| 20 | prompt 面（常驻 schema + 引导，o200k） | pass | 0 | 6070 | 6070 | pass | 0 | 0 | 0 | -6070 |

## 结论

- 旧侧 20/20 场景通过。
- 新侧 19/20 场景通过；失败：05。
- 常驻 prompt（full 11 工具 + 引导，o200k）：旧 6070 tok，新 2181 tok，§0 目标 ≤2,400 tok。
- 新侧 05 空页缺席诊断: absent-token diagnosis missing: 
lib-ng/index.js.map:4:   "sourcesContent": ["/** The SDK boundary: failures use its exception channel, successful values are lossless JSON. */\nimport { defineTool, type ParameterSchemaSpec, type Val

## 场景明细

### 01 fuzzy 名称命中/弱命中标注
- 旧: pass=true calls=3 2838B 945tok 466ms
  - detail: `{"weakAnnotated":true,"fuzzyHit":"tools/ng-compare.mjs"}`
- 新: pass=true calls=2 941B 275tok 72ms
  - detail: `{"fuzzyHit":"tools/ng-compare.mjs"}`

### 02 path glob 含排除
- 旧: pass=true calls=2 2270B 803tok 118ms
  - detail: `{"included":30,"withoutExclusion":31}`
- 新: pass=true calls=1 1088B 385tok 22ms
  - detail: `{"included":30}`

### 03 content fuzzy/plain/regex/multi(2 字面量)
- 旧: pass=true calls=4 11542B 3238tok 121ms
  - detail: `{"fuzzy":30,"plain":22,"regex":28,"multi":30}`
- 新: pass=true calls=4 19207B 5430tok 176ms
  - detail: `{"fuzzy":50,"plain":22,"regex":28,"multi":43}`

### 04 输出四态 content/files/count/summary
- 旧: pass=true calls=4 5148B 1579tok 282ms
  - detail: `{"files":46,"counts":46,"totalMatched":115}`
- 新: pass=true calls=4 14413B 4257tok 187ms
  - detail: `{"files":57,"totalMatched":134}`

### 05 空页缺席诊断
- 旧: pass=true calls=3 1838B 691tok 248ms
  - detail: `{"scopeNote":true,"globShapeNote":true,"absentNote":true}`
- 新: pass=false calls=0 0B 0tok 87ms
  - error: absent-token diagnosis missing: 
lib-ng/index.js.map:4:   "sourcesContent": ["/** The SDK boundary: failures use its exception channel, successful values are lossless JSON. */\nimport { defineTool, type ParameterSchemaSpec, type Val

### 06 overlay 新鲜度（写后即搜）
- 旧: pass=true calls=4 457B 130tok 1008ms
  - detail: `{"freshVisible":true,"staleShadowed":true}`
- 新: pass=true calls=3 221B 65tok 127ms
  - detail: `{"freshVisible":true,"staleShadowed":true}`

### 07 单文件读整读/续读（90 KiB 文件）
- 旧: pass=true calls=2 97316B 24400tok 290ms
  - detail: `{"totalLines":1483,"pages":2}`
- 新: pass=true calls=2 97318B 24402tok 118ms
  - detail: `{"pages":2,"revision":"bf25ce1b8879"}`

### 08 符号读（path#Symbol + ff_symbols）
- 旧: pass=true calls=2 2722B 704tok 184ms
  - detail: `{"symbolLines":"73-120"}`
- 新: pass=true calls=1 2632B 675tok 26ms
  - detail: `{"symbol":"createSearchTool"}`

### 09 批读（1-20 文件）
- 旧: pass=true calls=1 3493B 975tok 18ms
  - detail: `{"items":4,"renderedBytes":3493}`
- 新: pass=true calls=1 1151B 420tok 9ms
  - detail: `{"items":3}`

### 10 单文件 5 处编辑（一批）
- 旧: pass=true calls=1 495B 172tok 219ms
  - detail: `{"batch":1,"applied":5}`
- 新: pass=true calls=1 174B 59tok 48ms
  - detail: `{"applied":5}`

### 11 多文件编辑（旧 N 轮 / 新 1 轮）
- 旧: pass=true calls=3 794B 228tok 526ms
  - detail: `{"calls":3,"note":"single-file tool: N files cost N rounds"}`
- 新: pass=true calls=1 122B 41tok 77ms
  - detail: `{"calls":1,"note":"files+steps batch: 1 round"}`

### 12 漂移重锚（expect ±20 行）
- 旧: pass=true calls=1 505B 144tok 332ms
  - detail: `{"drift":16}`
- 新: pass=true calls=1 211B 56tok 51ms
  - detail: `{"drift":16}`

### 13 歧义票据（不写入）
- 旧: pass=true calls=2 539B 184tok 618ms
  - detail: `{"ticket":true,"candidates":2}`
- 新: pass=true calls=2 381B 146tok 90ms
  - detail: `{"ticket":true}`

### 14 CAS 拒绝（revision/snapshot 失配）
- 旧: pass=true calls=4 1126B 333tok 490ms
  - detail: `{"rounds":4,"note":"CAS needs a trace capture round (snapshotId), not a read receipt"}`
- 新: pass=true calls=4 1023B 365tok 53ms
  - detail: `{"rounds":3,"note":"read receipt carries revision: zero extra rounds"}`

### 15 语法错误拒绝
- 旧: pass=true calls=1 17B 7tok 73ms
  - detail: `{"refused":true}`
- 新: pass=true calls=1 220B 48tok 26ms
  - detail: `{"refused":true}`

### 16 history 查询
- 旧: pass=true calls=2 373B 116tok 172ms
  - detail: `{"items":1}`
- 新: pass=true calls=2 240B 86tok 55ms
  - detail: `{"items":1}`

### 17 rollback dryRun+执行
- 旧: pass=true calls=3 537B 144tok 221ms
  - detail: `{"planStatus":"plan","appliedStatus":"applied"}`
- 新: pass=true calls=3 529B 161tok 65ms
  - detail: `{"planStatus":"plan","appliedStatus":"applied"}`

### 18 trace dependencies
- 旧: pass=true calls=2 5550B 1636tok 2455ms
  - detail: `{"depsText":"## Trace file:rust_indexer/src/main.rs\n- rust 静态文件依赖；构建元数据仅读取，不执行构建命令、宏或包加载器。\n### 依赖（20） / 被依赖（1）\n- → `rust_indexer/src/absence.rs` · L20 · rust_mod · certain/r"}`
- 新: pass=true calls=1 1290B 386tok 68ms
  - detail: `{"renderedHead":"rust_indexer/src/main.rs (rust)\n  absence -> rust_indexer/src/absence.rs\n  budget -> rust_indexer/src/budget.rs\n  candidates -> rust_indexer/src/candidates.rs\n "}`

### 19 页幅/cursor 翻页边界
- 旧: pass=true calls=6 6722B 2417tok 219ms
  - detail: `{"pages":6,"hits":150,"page1Bytes":1307}`
- 新: pass=true calls=5 6712B 2415tok 98ms
  - detail: `{"pages":5,"hits":150}`

### 20 prompt 面（常驻 schema + 引导，o200k）
- 旧: pass=true calls=0 6070B 6070tok 2591ms
  - detail: `{"schemas":11,"nativeTokens":5693,"ptcTsTokens":7991,"ptcPyTokens":9482,"guidanceTokens":377,"residentTokens":6070,"residentBytes":6070,"metrics":{"native":5693,"ptcTypescript":7991,"ptcPython":9482,"guidance":377}}`
- 新: pass=true calls=0 0B 0tok 437ms
  - detail: `{"schemas":5,"nativeTokens":1952,"guidanceTokens":229,"residentTokens":2181,"residentBytes":9865}`
