# ng-compare — 旧 forge vs forge-core 能力对比

- 运行时间：2026-11-14T09:12:09.389Z（耗时见 JSON）
- 语料：ng worktree 自身（2013 文件，只读场景）+ 系统临时目录副本（写场景，已清理）
- 旧侧：D:\AI\dsh-plugins\dsh-forge lib/（ff_read/ff_glob 走 src transform-types）
- 新侧：**skipped** — D:\AI\dsh-plugins\dsh-forge-ng\rust_indexer\target\release\dsh_forge_indexer.exe 未构建，等 Rust 交付后联调
- token 计量：js-tiktoken o200k_base；字节 = rendered UTF-8

## 场景矩阵

| # | 场景 | 旧 pass | 旧 calls | 旧 B | 旧 tok | 新 pass | 新 calls | 新 B | 新 tok | Δtok |
|---|---|---|---|---|---|---|---|---|---|---|
| 01 | fuzzy 名称命中/弱命中标注 | pass | 3 | 2841 | 948 | skip | — | — | — | — |
| 02 | path glob 含排除 | pass | 2 | 2270 | 803 | skip | — | — | — | — |
| 03 | content fuzzy/plain/regex/multi(2 字面量) | pass | 4 | 11771 | 3309 | skip | — | — | — | — |
| 04 | 输出四态 content/files/count/summary | pass | 4 | 5148 | 1579 | skip | — | — | — | — |
| 05 | 空页缺席诊断 | pass | 3 | 1838 | 691 | skip | — | — | — | — |
| 06 | overlay 新鲜度（写后即搜） | pass | 4 | 457 | 130 | skip | — | — | — | — |
| 07 | 单文件读整读/续读（90 KiB 文件） | pass | 2 | 97316 | 24400 | skip | — | — | — | — |
| 08 | 符号读（path#Symbol + ff_symbols） | pass | 2 | 2722 | 704 | skip | — | — | — | — |
| 09 | 批读（1-20 文件） | pass | 1 | 3493 | 975 | skip | — | — | — | — |
| 10 | 单文件 5 处编辑（一批） | pass | 1 | 495 | 172 | skip | — | — | — | — |
| 11 | 多文件编辑（旧 N 轮 / 新 1 轮） | pass | 3 | 794 | 228 | skip | — | — | — | — |
| 12 | 漂移重锚（expect ±20 行） | pass | 1 | 505 | 141 | skip | — | — | — | — |
| 13 | 歧义票据（不写入） | pass | 2 | 539 | 178 | skip | — | — | — | — |
| 14 | CAS 拒绝（revision/snapshot 失配） | pass | 4 | 1126 | 339 | skip | — | — | — | — |
| 15 | 语法错误拒绝 | pass | 1 | 17 | 7 | skip | — | — | — | — |
| 16 | history 查询 | pass | 2 | 373 | 116 | skip | — | — | — | — |
| 17 | rollback dryRun+执行 | pass | 3 | 537 | 144 | skip | — | — | — | — |
| 18 | trace dependencies | pass | 2 | 4921 | 1440 | skip | — | — | — | — |
| 19 | 页幅/cursor 翻页边界 | pass | 6 | 6722 | 2417 | skip | — | — | — | — |
| 20 | prompt 面（常驻 schema + 引导，o200k） | pass | 0 | 6070 | 6070 | pass | 0 | 9865 | 2181 | -3889 |

## 结论

- 旧侧 20/20 场景通过。
- 新侧未运行（二进制未构建）；驱动已就绪，二进制交付后同一命令即可联调。
- 常驻 prompt（full 11 工具 + 引导，o200k）：旧 6070 tok，新 2181 tok，§0 目标 ≤2,400 tok。

## 场景明细

### 01 fuzzy 名称命中/弱命中标注
- 旧: pass=true calls=3 2841B 948tok 298ms
  - detail: `{"weakAnnotated":true,"fuzzyHit":"tools/ng-compare.mjs"}`
- 新: skipped

### 02 path glob 含排除
- 旧: pass=true calls=2 2270B 803tok 58ms
  - detail: `{"included":30,"withoutExclusion":31}`
- 新: skipped

### 03 content fuzzy/plain/regex/multi(2 字面量)
- 旧: pass=true calls=4 11771B 3309tok 71ms
  - detail: `{"fuzzy":30,"plain":22,"regex":29,"multi":30}`
- 新: skipped

### 04 输出四态 content/files/count/summary
- 旧: pass=true calls=4 5148B 1579tok 85ms
  - detail: `{"files":46,"counts":46,"totalMatched":115}`
- 新: skipped

### 05 空页缺席诊断
- 旧: pass=true calls=3 1838B 691tok 100ms
  - detail: `{"scopeNote":true,"globShapeNote":true,"absentNote":true}`
- 新: skipped

### 06 overlay 新鲜度（写后即搜）
- 旧: pass=true calls=4 457B 130tok 261ms
  - detail: `{"freshVisible":true,"staleShadowed":true}`
- 新: skipped

### 07 单文件读整读/续读（90 KiB 文件）
- 旧: pass=true calls=2 97316B 24400tok 61ms
  - detail: `{"totalLines":1483,"pages":2}`
- 新: skipped

### 08 符号读（path#Symbol + ff_symbols）
- 旧: pass=true calls=2 2722B 704tok 61ms
  - detail: `{"symbolLines":"73-120"}`
- 新: skipped

### 09 批读（1-20 文件）
- 旧: pass=true calls=1 3493B 975tok 10ms
  - detail: `{"items":4,"renderedBytes":3493}`
- 新: skipped

### 10 单文件 5 处编辑（一批）
- 旧: pass=true calls=1 495B 172tok 98ms
  - detail: `{"batch":1,"applied":5}`
- 新: skipped

### 11 多文件编辑（旧 N 轮 / 新 1 轮）
- 旧: pass=true calls=3 794B 228tok 182ms
  - detail: `{"calls":3,"note":"single-file tool: N files cost N rounds"}`
- 新: skipped

### 12 漂移重锚（expect ±20 行）
- 旧: pass=true calls=1 505B 141tok 117ms
  - detail: `{"drift":16}`
- 新: skipped

### 13 歧义票据（不写入）
- 旧: pass=true calls=2 539B 178tok 124ms
  - detail: `{"ticket":true,"candidates":2}`
- 新: skipped

### 14 CAS 拒绝（revision/snapshot 失配）
- 旧: pass=true calls=4 1126B 339tok 240ms
  - detail: `{"rounds":4,"note":"CAS needs a trace capture round (snapshotId), not a read receipt"}`
- 新: skipped

### 15 语法错误拒绝
- 旧: pass=true calls=1 17B 7tok 42ms
  - detail: `{"refused":true}`
- 新: skipped

### 16 history 查询
- 旧: pass=true calls=2 373B 116tok 75ms
  - detail: `{"items":1}`
- 新: skipped

### 17 rollback dryRun+执行
- 旧: pass=true calls=3 537B 144tok 112ms
  - detail: `{"planStatus":"plan","appliedStatus":"applied"}`
- 新: skipped

### 18 trace dependencies
- 旧: pass=true calls=2 4921B 1440tok 1337ms
  - detail: `{"depsText":"## Trace file:rust_indexer/src/main.rs\n- rust 静态文件依赖；构建元数据仅读取，不执行构建命令、宏或包加载器。\n### 依赖（16） / 被依赖（1）\n- → `rust_indexer/src/absence.rs` · L20 · rust_mod · certain/r"}`
- 新: skipped

### 19 页幅/cursor 翻页边界
- 旧: pass=true calls=6 6722B 2417tok 121ms
  - detail: `{"pages":6,"hits":150,"page1Bytes":1307}`
- 新: skipped

### 20 prompt 面（常驻 schema + 引导，o200k）
- 旧: pass=true calls=0 6070B 6070tok 1450ms
  - detail: `{"schemas":11,"nativeTokens":5693,"ptcTsTokens":7991,"ptcPyTokens":9482,"guidanceTokens":377,"residentTokens":6070,"residentBytes":6070,"metrics":{"native":5693,"ptcTypescript":7991,"ptcPython":9482,"guidance":377}}`
- 新: pass=true calls=0 9865B 2181tok 216ms
  - detail: `{"schemas":5,"nativeTokens":1952,"guidanceTokens":229,"residentTokens":2181,"residentBytes":9865}`
