# 本地分支与上游同步规范

> 适用场景：本仓库基于 `CakeAL/mi-connect-lite` 做本地深度重构（更名、UI、打包），
> 同时希望核心协议 crates 能持续整块吸收上游更新，且**不向原仓库发送任何写入或互动**。

## 1. 红线

- 对原仓库 `CakeAL/mi-connect-lite` **只做只读 `fetch`**：不 push、不提 PR / Issue / 评论、不 Fork、不点 Star / Watch。
- 所有分支与标签只在本地存在，是否备份到自己的仓库由你决定（见第 7 节）。
- 远端已做推送保护：

```sh
git remote set-url --push upstream no_push
git remote set-url --push origin no_push
```

`git push` 会直接失败，`git fetch` 正常。以后若要推送到你自己的仓库，再恢复 push 地址即可。

## 2. 分支模型

| 分支 / 标签 | 用途 |
| --- | --- |
| `main` | 上游镜像，不落本地提交（只在同步时 `--ff-only` 跟进） |
| `local` | 长期本地开发分支，**所有本地提交都在这里** |
| `sync/upstream-*` | 每轮同步的临时分支，合并冲突或门禁失败时保留现场 |
| `sync/YYYY-MM-DD` 标签 | 每轮同步成功的检查点，便于对比与回滚 |

## 3. 三层边界

| 层 | 目录 | 规则 |
| --- | --- | --- |
| 产品层（自由重构） | `apps/desktop-gpui/`、`macos/`、`scripts/`、`tools/`、`docs/`、`README.md`、`CHANGELOG.md`、打包与 CI 配置 | 随便改：UI、显示名、图标、目录名、可执行名、Bundle ID |
| 边界层（谨慎改） | `crates/mc-ffi`、`crates/mc-daemon` | 尽量只加不改：新函数、新子命令、新 crate；C ABI / FFI 符号名保持稳定 |
| 核心层（跟随上游） | `crates/mc-proto`、`mc-discovery`、`mc-identity`、`mc-transport`、`mc-express`、`mc-clipboard`、`mc-ble`、`mc-core`、`mc-mirror` | 默认只读；同步时整块恢复为上游版本，本地方差放进 `patches/core/*.patch` |

**命名规则**

- 可以改：应用显示名、窗口标题、图标、目录名（如 `MILocalConnect`）、可执行文件名、打包产物名、文档文案。
- 不要改：`crates/mc-*` 的包名、公开模块路径、`#[no_mangle]` 符号、`libmc_ffi.a` / `mc_ffi.h` 命名、workspace members 路径。这些一旦改名，上游每次改动核心都要手工逐行移植。
- `crates/` 里的品牌描述文字（如 `description = "... for MILocalConnect ..."`）属于产品层文案，同步时被上游覆盖属预期，不建补丁。

**提交纪律**：一个提交只碰一层。改 UI 的提交别顺手带 `crates/` 改动，改核心的单独成提交。

## 4. 一键同步

在 `local` 分支、工作区干净时运行：

```powershell
powershell -ExecutionPolicy Bypass -File scripts/sync-upstream.ps1
# 跳过门禁快速同步
powershell -ExecutionPolicy Bypass -File scripts/sync-upstream.ps1 -SkipGate
```

脚本只读 `fetch upstream`，流程：

1. 检查工作区必须干净、当前必须在 `local` 分支；
2. `git fetch upstream --prune`，列出 `local..upstream/main` 的上游新提交；无新提交则直接退出；
3. 从 `local` 建立 `sync/upstream-<时间>` 分支，`git merge --no-ff upstream/main`；
4. 将核心层 9 个目录恢复为 `upstream/main` 版本；
5. 若 `patches/core/*.patch` 存在则依次 `git apply --3way` 重放；
6. 运行 `gate.ps1` 门禁（`-SkipGate` 可跳过）；
7. 打标签 `sync/YYYY-MM-DD`（重名则用带时间的标签），快进 `local`，删除临时分支。

脚本**永远不会 push**。`-KeepSyncBranch` 可用于保留临时分支。

## 5. 人工处理冲突

脚本在 merge 冲突或门禁失败时会停在 `sync/upstream-*` 分支，不丢现场。

**冲突归属原则**

- 产品层冲突：保留本地实现；上游新增的功能点手工搬进你的 UI。
- 边界层冲突：接口签名以上游为准，适配本地调用方；不要回退上游的 ABI 修复。
- 根共享文件（`Cargo.toml`、`Cargo.lock`、`README.md`、`AGENTS.md`）：人工合，两边内容都保留；`Cargo.lock` 冲突可先取上游版本，再让 cargo 自动补齐本地依赖。
- 核心层冲突不需要手工解：合并完成后直接由脚本第 4 步整块复位。

**手工续跑**（合并冲突解决后，在 `sync/upstream-*` 分支上）：

```sh
git add <已解决的文件>
git commit                                   # 完成 merge 提交
for p in crates/mc-proto crates/mc-discovery crates/mc-identity crates/mc-transport \
         crates/mc-express crates/mc-clipboard crates/mc-ble crates/mc-core crates/mc-mirror; do
  git checkout upstream/main -- "$p"
done
git add -A -- crates && git diff --cached --quiet || git commit -m "sync: reset upstream core crates to upstream/main"
# 重放 patches/core/*.patch（git apply --3way ...）并按需提交
powershell -ExecutionPolicy Bypass -File gate.ps1
git switch local && git merge --ff-only sync/upstream-<时间>
git tag sync/<日期>
```

## 6. 核心层本地方差（补丁规则）

优先保持核心层**零本地改动**。确有必须修的 bug 或行为差异时：

1. 只做最小改动，不顺手重命名或格式化；
2. 导出为补丁：

```sh
git diff upstream/main -- crates/mc-proto/src/platform.rs > patches/core/001-device-name.patch
```

3. 同步时脚本会用 `git apply --3way` 重放；上游已包含同样修复导致补丁失效时，直接删除或改写该补丁。

边界层（`mc-daemon`、`mc-ffi`）的本地改动正常提交在 `local` 上，随 merge 一起解决冲突，不放进 `patches/core/`。

## 7. 备份自己的提交（不碰原仓库）

- 纯本地备份：`git bundle create ../milocalconnect-local.bundle local`（可放 U 盘或网盘）。
- 远端备份：建一个**独立的私有仓库**（不要 Fork 原仓库），再把 `origin` 的 fetch/push 指向它；原仓库继续只作为 `upstream` 只读源。
