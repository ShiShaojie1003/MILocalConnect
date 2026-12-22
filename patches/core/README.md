# patches/core

存放核心层（`crates/mc-proto`、`mc-discovery`、`mc-identity`、`mc-transport`、`mc-express`、`mc-clipboard`、`mc-ble`、`mc-core`、`mc-mirror`）必须保留的本地补丁。

- 文件命名：`NNN-简短英文名.patch`，按名称顺序重放。
- 导出方式：`git diff upstream/main -- <核心层文件路径> > patches/core/NNN-name.patch`
- 同步时由 `scripts/sync-upstream.ps1` 在核心目录复位后 `git apply --3way` 重放；上游已包含同样改动导致失效时，直接删除或改写对应补丁。
- 没有补丁时保持空目录即可（仅保留本说明文件）。
