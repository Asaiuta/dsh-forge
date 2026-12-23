# 04. 二进制深度静态解构与多格式只读检视方案

> 涉及模块：`rust_indexer/src/{read_v2.rs, read_dispatch.rs}`、`src-ng/tools.ts`，新增 `rust_indexer/src/binary/{mod.rs, pe.rs, elf.rs, wasm.rs, entropy.rs, demangle.rs}`  
> 对标基线：`VCPChat/rust_projectforge_indexer/src/binary/{mod.rs, pe.rs, elf.rs, wasm.rs, entropy.rs, demangle.rs}`

---

## 1. 现状与核心差距

| 维度 | ProjectForge | `dsh-forge` 现状 | 差距评估 |
|---|---|---|---|
| **办公/表格文档读取** | 主要面向源码与二进制，无内置 DOCX/PDF/CSV 结构化分页读 | `forge_query` 的 `read` primitive 已支持 CSV/TSV/DOCX/PDF，带 revision CAS 与超大记录 `charOffset` 续读 | **`dsh-forge` 明显领先** |
| **二进制只读检视** | 纯 Rust UBAM 二进制静态解构模型：支持 PE32/PE32+ (`.exe`/`.dll`/`.node`)、ELF32/ELF64 (`.so`/可执行体)、WebAssembly (`.wasm`)，提取节表、权限、Shannon 熵异常、导入导出表、符号 Demangle、安全缓解标志（ASLR/DEP/CFG/Canary/RELRO/签名） | `forge_query` 的 `read` primitive 当前支持 `format: "hex"` 原始十六进制分页，二进制结构解析仍是待补能力 | 排查 N-API `.node` 原生插件、Rust/C++ DLL/SO、Wasm 模块符号缺失或加载失败时，只能靠外部 `dumpbin`/`nm`/`objdump` |

---

## 2. 架构设计（零外部工具依赖，不增加新工具数量）

### 2.1 统一入口：复用 `forge_query` 的 `read` primitive，不新增独立工具
- 在 [src-ng/tools.ts](file:///D:/AI/dsh-plugins/dsh-forge/src-ng/tools.ts) 的 `forge_query` `read` 参数中，将 `format` 枚举从 `['text', 'hex']` 扩展为 `['text', 'hex', 'binary']`：
  - `format: "text"`（默认）：源码/文本读取（现有行为不变）。
  - `format: "hex"`：原始字节十六进制转储（现有行为不变）。
  - `format: "binary"`：调用 Rust UBAM 静态解构器，返回结构化摘要（遵循相同的 32 KiB 响应预算，支持按 `offset` / `limit` 对导出表/导入表分页）。
- 同样可在 `forge_query` 的 `read` 默认 `text` 模式检测到 PE/ELF/Wasm 魔数拒绝文本读取时，在 `recover` 提示中直接引导 Agent：`use format="binary" to inspect sections/exports/imports, or format="hex" for raw bytes`。

### 2.2 纯 Rust UBAM 数据模型（`rust_indexer/src/binary/`）
保持纯 Rust 零外部命令行工具依赖（安全、跨平台、无需装 LLVM/Binutils/VS Build Tools），支持用文件头魔数自动识别格式：

| 子模块 | 职责与核心输出 |
|---|---|
| `binary/mod.rs` | 统一抽象结构 `BinaryReport`（`format`, `arch`, `bits`, `endian`, `entryPoint`, `sections`, `imports`, `exports`, `mitigations`, `notes`, `complete`）；文件大小上限硬保护（如读取头部与元数据结构不把 >128 MiB 整个加载进内存，采用受控切片/mmap 或按节偏移读取）。 |
| `binary/pe.rs` | 解析 DOS/COFF/Optional Header（PE32 & PE32+）、节表（名称、RVA、虚拟/原始大小、RWX 权限）、导入目录（DLL + 导入函数列表，支持按序数）、导出目录（符号名 + RVA + Ordinal + Forwarder）、安全标志（`DYNAMIC_BASE`/ASLR、`HIGH_ENTROPY_VA`、`NX_COMPAT`/DEP、`GUARD_CF`/CFG、Authenticode Security Directory 存在性）。 |
| `binary/elf.rs` | 解析 ELF32/ELF64 头与 Program/Section Headers、`.dynsym`/`.symtab` + `.dynstr`/`.strtab`（导出与未定义导入符号）、`DT_NEEDED` 依赖库列表、安全缓解（`PT_GNU_STACK` 不可执行→DEP、`PT_GNU_RELRO` + `BIND_NOW`→Full/Partial RELRO、`__stack_chk_fail`→Stack Canary、`ET_DYN`→PIE/ASLR）。 |
| `binary/wasm.rs` | 解析 Wasm 二进制 section 列表（Type/Import/Function/Table/Memory/Global/Export/Data/Custom 含 `name` 调试段），列出全部导入模块/项与导出函数/内存表。 |
| `binary/entropy.rs` | 对每个节计算 Shannon 熵（0.0–8.0），并按阈值标注 `normal`（<6.5）/ `compressed_or_dense`（6.5–7.2）/ `high_entropy_packed_or_encrypted`（>7.2），快速识别加壳、嵌入资源或加密段。 |
| `binary/demangle.rs` | 轻量纯 Rust 符号反修饰：支持 Itanium C++ (`_Z...`)、Rust v0 (`_R...`) / legacy、MSVC (`?...`) 常见导出名还原，避免满屏修饰符不可读（可选引入轻量 `symbolic-demangle` 或 `rustc-demangle` + 手写薄封装）。 |

### 2.3 有界输出与安全边界
- **只读与预算**：默认返回摘要页（头部 + 全部节表 + 安全缓解 + 前 40 条导入模块摘要 + 前 60 条导出符号），超长导入/导出表通过 `offset` / `limit` 翻页并诚实设置 `complete: false`。
- **防畸形文件攻击**：所有偏移量、RVA→文件偏移转换、字符串表读取均使用 `checked_add` / 边界裁剪与循环次数上限（防止构造畸形 PE/ELF/Wasm 触发 OOM、越界 panic 或死循环）。
- **与 `facts/ffi.rs` 协同（进阶）**：当源码通过 `dlopen` / `Library` / `require('./xxx.node')` 加载本地原生模块时，后续可把 `binary/pe|elf.rs` 的导出表与 `forge_trace` 连通，验证 JS/Python/Rust FFI 调用的目标导出符号在二进制产物中是否真实存在。

---

## 3. 分阶段实施节奏

- **Stage 1**：实现 `binary/{mod.rs, pe.rs, elf.rs, wasm.rs, entropy.rs}` + 接入 `forge_query read(format="binary")`，先覆盖 Windows `.exe`/`.dll`/`.node`、Linux `.so` 与 `.wasm`。
- **Stage 2**：补充 `demangle.rs` 与导入/导出表分页参数；在 `forge_query read` 遇二进制魔数拒绝时输出明确引导。
- **Stage 3（可选）**：与 `facts/ffi.rs` / `forge_trace` 联动，支持从原生插件源码直接校验已编译 `.node`/`.dll`/`.so` 的导出符号匹配度。

---

## 4. 验收清单

- **真实二进制自测**：直接对 `rust_indexer/target/debug/dsh_forge_indexer.exe`（PE32+）与最小构造的 ELF64、Wasm 样本执行 `forge_query read(format="binary")`，校验架构、节表、熵值、导入导出与缓解标志准确。
- **畸形样本健壮性（Fuzz/负例）**：截断文件、非法 RVA、负/超大 section count、循环 forwarder 均必须返回结构化 `EFORMAT`/`EPARAM` 错误，绝不 panic 或超时。
- **预算约束**：导出数千个符号的大型 DLL/SO 输出严格不超过 32 KiB，`complete: false` 与 `nextOffset` 准确可用。

