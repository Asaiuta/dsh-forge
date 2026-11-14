# dsh-forge-ng

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Node.js](https://img.shields.io/badge/Node.js-%5E22.19%20%7C%7C%20%3E%3D24-brightgreen.svg)](https://nodejs.org)
[![DeepSeek Harness](https://img.shields.io/badge/DSH-%3E%3D0.2.0--rc.2-orange.svg)](https://github.com/deepseek-ai)

[dsh-forge](https://github.com/Asaiuta/dsh-forge) 的 Rust-first 重写：检索与施工治理引擎整体下沉到 **forge-core sidecar**（Rust, stdio JSON-lines 协议 v2），TS 壳只剩传输与注册。旧版的 fff 检索与 tree-sitter WASM 双引擎被单一 Rust 引擎取代，prompt 常驻税从 6,070 tok 降到 **~2,320 tok**。

> **状态** 重写验证版（基于 dsh-forge v0.2.0 脏树快照 + 全场景对比） · 未发布 npm · MIT · Node `^22.19 || >=24`、DSH `>=0.2.0-rc.2`、Rust 工具链仅构建期需要

## 架构

| 层次 | 职责 | 实现 |
|---|---|---|
| forge-core | 搜索/读取/编辑/守卫/台账/治理的**全部语义与字节预算** | Rust sidecar（`rust_indexer/`，11 语言 tree-sitter、globset、grep-regex、rayon），`cargo test` 111 绿 |
| TS 壳 | 注册 6 常驻工具 + govern 存根、引导段、内置隐藏、设置通道 | `src-ng/` ~800 行，主 bundle 零 fff 依赖 |
| 台账/设置 UI | 五页台账、git gate、操作记录 | 沿用 dsh-forge client（存储格式兼容，Rust 侧写入） |

协议契约见 [docs/ng-rewrite-spec.md](docs/ng-rewrite-spec.md)（协议 v2 全形状、预算、失效语义）。

## 工具面（6 常驻 + 1 存根）

| 工具 | 功能 |
|---|---|
| `forge_search` | `what=name`（模糊文件名）/ `what=path`（glob）/ `what=content`（fuzzy/plain/regex、2-16 字面量 OR）；四态输出；32 KiB 页幅 + cursor |
| `forge_read` | 单文件 64 KiB 窗口 / `path#Symbol` 符号读 / 1-20 文件批读；回执带 revision（CAS 凭证） |
| `forge_edit` | 1-50 步批量编辑（块匹配缩进容差、expect 漂移重锚 ±20、歧义票据、语法拒绝）；`files` 多文件一轮；`revision` CAS |
| `forge_file` | create/remove/move（CAS、no-clobber、台账批次） |
| `forge_symbols` | outline / definitions / references（11 语言） |
| `forge_govern` | 治理入口：任意 action 即选中治理包，4 个完整 schema（history/rollback/trace/project）经宿主条件注册在下一步挂载 |
| （内置隐藏） | hideBuiltinTools 开启时按代理作用域隐藏 read/glob/grep/edit/write |

与旧版（dsh-forge 0.2.0）的同语料对比（20 场景，双侧全过，o200k）：多文件编辑 3→1 轮、trace 2 轮/1,636t → 1 轮/386t、prompt 面 -64%；复跑 `node --experimental-transform-types tools/ng-compare.mjs` 可重现。

## 安装（源码）

```bash
git clone <本仓库> dsh-forge-ng
cd dsh-forge-ng
pnpm install                      # prepare 自动构建 lib/；sidecar 需手动:
cd rust_indexer && cargo build --release && cd ..
pnpm -C ~/.dsh/profiles/desktop install
```

profile `package.json` 依赖 `"dsh-forge-ng": "link:<绝对路径>"`，`dsh.profile.bundles` 登记 `"dsh-forge-ng"`。重启后 `/forge-ng-status` 查看状态。

## 配置（设置 → DSH-Forge-NG）

| 键 | 默认 | 说明 |
|---|---|---|
| `hideBuiltinTools` | `true` | 按代理作用域隐藏可替代的内置 read/glob/grep/edit/write |
| `governPack` | `true` | 注册 forge_govern 存根 |
| `statusCommand` | `true` | 注册 /forge-ng-status |
| `sidecarPath` | 自动 | forge-core 二进制覆盖（默认 rust_indexer/target/release） |

HarnessMM 宿主调度器沿用独立入口，默认关闭（[docs/harnessmm.md](docs/harnessmm.md)）。

## 已知边界

- 治理包动态挂载走宿主 `register(def, {when})` 条件注册契约（选种后下一步生效），已实现并在 mount-check 验证；在线宿主行为待验收。
- http/ledger 设置通道仍由旧模块承载，闭包保留 tree-sitter 懒加载依赖（启动零成本）；fff 检索已全面退役（所有 bundle 零 fff 引用）。
- fuzzy 语义为 forge-core 自建评分（fff 排序引擎不可复刻），在线质量待 eval-quality 复核。
- ledger-rollback.ts 存在两处基线类型告警（快照带入，未触碰）。

## 本地开发

```bash
pnpm run check                    # 构建
node --experimental-transform-types scripts-ng/smoke.mjs        # sidecar 端到端
node --experimental-transform-types scripts-ng/mount-check.mjs  # 构建产物注册面
node --experimental-transform-types tools/ng-compare.mjs        # 新旧全场景对比
cargo test --manifest-path rust_indexer/Cargo.toml              # 引擎定向单测
```
