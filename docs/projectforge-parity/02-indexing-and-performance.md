# 02. 进程内解析缓存、持久化索引与 Trigram 预筛方案

> 涉及模块：`rust_indexer/Cargo.toml`、`rust_indexer/src/{main.rs, search_v2.rs, symbols_v2.rs, query.rs, static_query.rs, govern.rs}`，新增 `rust_indexer/src/{persist_index.rs, watcher.rs}`  
> 对标基线：`VCPChat/rust_projectforge_indexer/src/{persist_index.rs, watcher.rs, scan.rs}`

---

## 1. 现状与核心差距

### 当前实现状态（2026-12-21）

已新增有界的 sidecar 进程内解析缓存 `rust_indexer/src/source_index.rs`。它按调用方提供的文件路径、语言、修改时间纳秒和文件大小复用规范化源码、Tree-sitter 语法树、符号树与内容修订号。缓存最多保留 1,024 个文件，按估算权重控制在约 64 MiB，并以 LRU 淘汰。缓存已接入 `symbols` 的 outline/definitions、`q.unit`、`q.unitCallers`、`q.slice` 和 `stageEdit` 的语法节点定位。账本统一写入、删除和重命名边界会主动失效对应缓存项，并阻止与写入并发的旧解析结果重新进入缓存。`symbols` 的 references 保持词法读取路径，避免为引用扫描额外建立 AST。

这是阶段 A 的进程内解析缓存子集。Trace 复用缓存解析树并按需缓存 facts，调用入口用源码修订 SHA-256 校验与请求字节快照一致。Trigram 倒排表、搜索候选裁剪、持久化和目录监听尚未实现。Query 仍执行目录遍历与文件 stat。Forge 写入主动失效可处理同大小同时间戳的自有写入；一般 AST Query 的外部编辑仍依赖 `mtime_ns + size`。容量按源码、解析树和 facts 序列化长度估算，64 MiB 不是严格 RSS 上限，进行中查询持有的 `Arc` 不受驱逐即时控制。

| 能力 | ProjectForge | `dsh-forge` 现状 | 实战差距 |
|---|---|---|---|
| **AST / Facts 缓存** | SQLite WAL 持久化索引，重启 sidecar 可水合。 | outline/definitions、unit、unitCallers、slice、stageEdit 与 Trace 复用进程内 AST。Trace facts 按需提取并缓存，账本写入主动失效；sidecar 重启后清空，搜索与 references 仍未接入。 | 没有跨重启水合、搜索预筛和外部目录监听。首次触达仍逐项 stat，未有真实仓库性能基准。 |
| **内容搜索预筛** | 按 root 分片的内存 `TrigramIndex`（`HashMap<[u8; 3], Vec<u32>>`），超限大文件标记 `always_match`（零假阴性）。 | `search_v2.rs` 每次调用都全量 `ignore::WalkBuilder` + `grep-searcher` 逐文件扫描。 | 字面量/标识符搜索与 `unitCallers` / `write_impact` 缺乏毫秒级候选预筛。 |
| **文件变更感知** | OS 级后台目录监听（Windows `ReadDirectoryChangesW`），只重索引脏路径；脏路径超 2048 触发安全全量校验。 | 无文件监听；每次调用都全量遍历目录树。 | 在同一工作区高频交互时，重复 `stat` 与目录遍历开销浪费显著。 |

---

## 2. 架构设计（轻量、零假阴性、按需水合）

`dsh-forge` 的侧车进程是常驻 NDJSON 守护进程（`src-ng/sidecar.ts`），非常适合维护**按 workspace root 分片的内存索引 + 落盘持久化缓存**。

### 2.1 存储选型：`redb` 或 `rusqlite (bundled)`（推荐 `rusqlite` WAL）
- 存放位置：复用现有 `ledger::store_for(root).dir`（即 `~/.dsh/forge/snapshots/<workspaceKey>/index.db`），与 `ledger.jsonl` 解耦，删掉 `index.db` 随时可无损重建。
- **表结构**（精简版，单表即可满足全部需求）：
  ```sql
  CREATE TABLE IF NOT EXISTS idx_files (
      rel_path     TEXT PRIMARY KEY,
      mtime_ns     INTEGER NOT NULL,
      size         INTEGER NOT NULL,
      lang         TEXT NOT NULL,
      has_error    INTEGER NOT NULL DEFAULT 0,
      symbols_json BLOB,      -- zstd/gzip 压缩或原始 JSON（symbols + exports）
      facts_json   BLOB,      -- imports/exports/bridge facts
      trigrams     BLOB       -- 排序去重后的 [u8; 3] 扁平字节数组；NULL 表示 always_match
  );
  CREATE TABLE IF NOT EXISTS idx_meta (
      key   TEXT PRIMARY KEY,
      value TEXT NOT NULL
  );
  ```
- **Schema 版本自愈**：`idx_meta` 记录 `schema_version` 与 `extractor_version`；任一版本号变化时直接重建 `idx_files`，避免旧缓存污染新语法提取逻辑。

### 2.2 内存 `WorkspaceIndex` 与 `TrigramIndex`
在 `rust_indexer` 侧车顶层维护 `IndexRegistry`（`HashMap<String /* canonical_root */, WorkspaceIndex>`，LRU 最多常驻 4 个工作区）：

```rust
pub struct WorkspaceIndex {
    pub root: PathBuf,
    pub generation: u64,
    pub files: Vec<IndexedFile>,           // file_id -> 路径、mtime_ns、size、lang、outline、facts
    pub path_to_id: HashMap<String, u32>,
    pub trigrams: HashMap<[u8; 3], Vec<u32>>,
    pub always_match: Vec<u32>,            // >131,072 trigrams 或不可提取文件，确保零假阴性
    pub watcher: Option<DirWatcher>,
}
```

- **零假阴性保证**：
  1. 单文件去重后 trigram 超过 `131_072`（如压缩后的 bundle.js）→ 不写入倒排表，直接挂入 `always_match`。
  2. 大小写归一化：将所有 ASCII 字母转小写后再提取 3-byte trigram，这样 `case_insensitive` 与大小写敏感搜索共用同一张倒排表，节省一半内存。
  3. 仅当查询包含至少一个长度 >= 3 字节的必现字面量片段（复用 `absence.rs` 现有的 `literal_needle` 提取器！）时启用 Trigram 交集预筛；纯正则无字面量锚点（如 `.*`）或 <3 字节查询直接回退全量扫描。
  4. **最终结果永远由真实文件内容复核**：Trigram 仅做候选文件集合剪枝，真正行号与匹配文本仍以当前磁盘字节为准，绝不会因为索引陈旧返回幻觉行号。

### 2.3 后台增量文件监听（`watcher.rs`）
- **Windows**：直接用 `windows-sys` 调用 `ReadDirectoryChangesW`（`rust_indexer` 已经在 `Cargo.toml` 间接依赖了 `windows-sys`，无需重型 crate），监听 `FILE_NAME | DIR_NAME | LAST_WRITE | SIZE`，后台线程过滤 `.git` / `node_modules` / `target` / `.dsh` 等忽略目录，写入 `Mutex<WatchDelta>`。
- **macOS / Linux**：初期可先走轻量 `notify` crate，或通过目录 `mtime` 快速增量校验兜底，保证全平台编译通过。
- **同步时机（Lazy Sync-on-Query，无竞态）**：
  - 后台线程**不直接修改索引**，只往 `dirty_paths` 集合投递变更路径（超过 `2048` 条置 `needs_full_rescan = true`）。
  - 每次读/搜/查请求进入时，先 `drain()` 脏路径：
    - 仅 `stat` 脏路径（典型场景 1~5 个文件，耗时 <1ms），对变化文件重新解析并增量更新内存 + 批量事务落盘 SQLite；
    - 自身 `forge_edit*` / `forge_replace` / `forge_file` / `forge_rollback` 提交成功后，**主动调用 `index.mark_dirty(changed_paths)`**，彻底消除 OS 监听投递延迟导致的“刚写完立刻查看到旧索引”窗口！

---

## 3. 各上游模块的接入收益

| 上游模块 | 接入方式 | 预期收益 |
|---|---|---|
| `search_v2.rs`（字面量/正则含锚点搜索） | 用 `absence::literal_needle` 抽最长字面量 → `trigram_candidates()` 剪枝 → 仅对候选文件跑 `grep-searcher` | 5,000+ 文件仓库中常见搜索从 150–400ms 降至 **5–25ms** |
| `symbols_v2.rs` / `query.rs` (`symbols`, `outline`, `refs`) | 直接读取内存缓存的 `Outline`；`refs` 先用符号名走 Trigram 预筛再跑词法边界确认 | outline/definitions 已复用 AST 与符号缓存；references 仍全量词法扫描。 | 命中缓存时避免重新解析已触达文件；首次解析、目录遍历和 references 扫描未加速。预期时延需基准测量。 |
| `static_query.rs` (`unit`, `unitCallers`, `slice`, `stageEdit`) | 复用 AST、符号与 facts，并用目标函数名/属性名走 Trigram 预筛替代全仓读盘 | unit、unitCallers、slice 与 stageEdit 节点定位已复用解析缓存；候选文件遍历和内容过滤仍照常执行，未使用 Trigram。 | 重复访问已缓存文件时省去源码读取和 AST 构建；缓存冷启动仍需解析，扫描覆盖范围不变。 |
| `govern.rs` Trace | 复用缓存 AST 并按需缓存 facts；每次请求校验源码快照修订 | 重复请求可跳过解析与重复提取，但仍读取文件验证快照 | 首次请求仍付出提取成本，未测量冷/热延迟 |
| `write_impact.rs`（编辑 P1） | 写入后秒查导出符号调用方与反向依赖测试文件 | 稳定控制在 **<50ms**，可放心默认开启 |

---

## 4. 分阶段实施步骤

1. **阶段 A（进程内解析缓存 + 主动失效）**：常用 Query 复用 AST/符号，Trace facts 按需复用解析树并缓存提取结果；账本提交、删除、恢复与重命名已主动失效。TrigramIndex、搜索预筛和外部编辑器变更监听未实现，性能收益未基准验证。
2. **阶段 B（SQLite WAL 持久化水合）**：尚未开始。评估并引入持久化索引后，再测量重启水合和增量元数据校验时间，不把 50ms 目标当作已实现结果。
3. **阶段 C（OS 后台目录监听）**：尚未开始。接入 `watcher.rs` 处理外部编辑器/Git 切换分支等变更；超 2048 脏路径自动降级一次全量 `stat` 对账。

---

## 5. 验收清单

- **零假阴性差分测试**：随机生成/选取仓库，对 `search_v2`、`symbols_v2`、`refs`、`unitCallers` 跑「有索引 vs 禁用索引」双轨结果严格比对，必须 100% 一致。
- **写后即查一致性**：`forge_edit` 修改符号名后紧跟 `forge_query symbols` / `refs`，不得返回旧符号或漏掉新符号（不依赖 OS watcher 延迟）。
- **外部修改与删除感知**：外部进程修改、重命名、删除文件及切换 Git 分支后，索引自动同步且不返回已删除文件。
- **预算与恢复**：删除或损坏 `index.db` 时自动重建不报错；超 131k trigram 的 minified 文件正确落入 `always_match` 且能搜出内容。
