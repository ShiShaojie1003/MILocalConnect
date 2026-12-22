<#
.SYNOPSIS
从上游只读同步核心 crates 到 local 分支，不会向任何远端推送。

.DESCRIPTION
流程：检查工作区 -> 只读 fetch upstream -> 列出上游新提交 -> 建立 sync 分支并 merge
-> 将核心 crates 目录恢复为 upstream 版本 -> 重放 patches/core 下的补丁
-> 运行 gate.ps1 门禁 -> 打标签并快进 local 分支。

.PARAMETER SkipGate
跳过 gate.ps1 门禁，仅完成同步与提交。

.PARAMETER KeepSyncBranch
同步成功后保留临时 sync 分支。
#>
param(
    [switch]$SkipGate,
    [switch]$KeepSyncBranch
)

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location -LiteralPath $repoRoot

$UpstreamRemote = "upstream"
$UpstreamBranch = "upstream/main"
$BaseBranch = "local"

# 核心层目录：同步时整块恢复为上游版本
$CorePaths = @(
    "crates/mc-proto",
    "crates/mc-discovery",
    "crates/mc-identity",
    "crates/mc-transport",
    "crates/mc-express",
    "crates/mc-clipboard",
    "crates/mc-ble",
    "crates/mc-core",
    "crates/mc-mirror"
)

function Invoke-Git {
    & git @args
    if ($LASTEXITCODE -ne 0) {
        throw ("git " + ($args -join " ") + " 失败，退出码 " + $LASTEXITCODE)
    }
}

# 1. 前置检查
$dirty = & git status --porcelain
if ($LASTEXITCODE -ne 0) {
    throw "无法读取工作区状态"
}
if ($dirty) {
    throw "工作区不干净，请先提交本地改动后再同步。"
}

$current = (& git rev-parse --abbrev-ref HEAD).Trim()
if ($LASTEXITCODE -ne 0) {
    throw "无法读取当前分支"
}
if ($current -ne $BaseBranch) {
    throw ("请在 " + $BaseBranch + " 分支运行本脚本，当前分支为 " + $current + "。")
}

# 2. 只读拉取上游
Write-Host "[1/6] 只读拉取 $UpstreamRemote ..." -ForegroundColor Cyan
Invoke-Git fetch $UpstreamRemote --prune

$range = $BaseBranch + ".." + $UpstreamBranch
$aheadText = & git rev-list --count $range
if ($LASTEXITCODE -ne 0) {
    throw ("无法比较 " + $UpstreamBranch + "，请确认已设置 upstream 远端。")
}
$ahead = [int]($aheadText | Out-String).Trim()
if ($ahead -eq 0) {
    Write-Host "上游没有新提交，已是最新。" -ForegroundColor Green
    exit 0
}

Write-Host ("[2/6] 上游新增 " + $ahead + " 个提交：") -ForegroundColor Cyan
& git log --oneline $range

# 3. 建立同步分支并合并
$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$dateTag = Get-Date -Format "yyyy-MM-dd"
$syncBranch = "sync/upstream-" + $stamp
Write-Host ("[3/6] 建立 " + $syncBranch + " 并合并 " + $UpstreamBranch) -ForegroundColor Cyan
Invoke-Git switch -c $syncBranch $BaseBranch

& git merge --no-ff $UpstreamBranch -m ("sync: merge " + $UpstreamBranch + " (" + $dateTag + ")")
if ($LASTEXITCODE -ne 0) {
    Write-Host ""
    Write-Host ("合并存在冲突，已停在 " + $syncBranch + " 分支，请手工处理：") -ForegroundColor Yellow
    Write-Host "  1. git status 查看冲突文件，按 docs/local-fork.md 的归属原则解决"
    Write-Host "  2. git add 冲突文件并 git commit 完成合并"
    Write-Host "  3. 按 docs/local-fork.md 第 5 节继续：复位核心目录、重放补丁、跑 gate.ps1"
    Write-Host ("  4. git switch " + $BaseBranch + " && git merge --ff-only " + $syncBranch)
    exit 1
}

# 4. 核心层恢复为上游版本
Write-Host "[4/6] 核心目录恢复为上游版本" -ForegroundColor Cyan
$resetArgs = @("checkout", $UpstreamBranch, "--") + $CorePaths
& git @resetArgs
if ($LASTEXITCODE -ne 0) {
    throw "恢复核心目录失败"
}
& git diff --cached --quiet -- $CorePaths
if ($LASTEXITCODE -ne 0) {
    Invoke-Git commit -m ("sync: reset upstream core crates to " + $UpstreamBranch)
}

# 5. 重放核心补丁
Write-Host "[5/6] 重放 patches/core 补丁" -ForegroundColor Cyan
$patchDir = Join-Path $repoRoot "patches\core"
if (Test-Path -LiteralPath $patchDir) {
    $patches = @(Get-ChildItem -LiteralPath $patchDir -Filter "*.patch" | Sort-Object Name)
    if ($patches.Count -eq 0) {
        Write-Host "  没有补丁文件，跳过。"
    }
    foreach ($patch in $patches) {
        Write-Host ("  apply " + $patch.Name)
        & git apply --3way $patch.FullName
        if ($LASTEXITCODE -ne 0) {
            throw ("补丁重放失败：" + $patch.Name + "。请解决冲突或更新 patches/core 后重试，现场保留在 " + $syncBranch + "。")
        }
    }
    if ($patches.Count -gt 0) {
        $coreChanges = & git status --porcelain -- $CorePaths
        if ($coreChanges) {
            & git add -A -- $CorePaths
            Invoke-Git commit -m "sync: reapply local core patches"
        }
    }
} else {
    Write-Host "  patches/core 不存在，跳过。"
}

# 6. 门禁
if (-not $SkipGate) {
    Write-Host "[6/6] 运行 gate.ps1 门禁" -ForegroundColor Cyan
    $gateScript = Join-Path $repoRoot "gate.ps1"
    if (-not (Test-Path -LiteralPath $gateScript)) {
        throw "找不到 gate.ps1，无法运行门禁。"
    }
    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $gateScript
    if ($LASTEXITCODE -ne 0) {
        throw ("gate.ps1 未通过，现场保留在 " + $syncBranch + "，修复后按 docs/local-fork.md 第 5 节收尾。")
    }
} else {
    Write-Host "[6/6] 已跳过 gate.ps1" -ForegroundColor Yellow
}

# 收尾：打标签、快进 local
Write-Host "收尾：打标签并快进 $BaseBranch" -ForegroundColor Cyan
$tagName = "sync/" + $dateTag
& git tag $tagName
if ($LASTEXITCODE -ne 0) {
    $tagName = "sync/" + $stamp
    Write-Host ("日期标签已存在，改用 " + $tagName) -ForegroundColor Yellow
    Invoke-Git tag $tagName
}
Invoke-Git switch $BaseBranch
Invoke-Git merge --ff-only $syncBranch
if (-not $KeepSyncBranch) {
    Invoke-Git branch -d $syncBranch
}
Write-Host ("同步完成，已打标签 " + $tagName + "。本脚本未推送任何内容。") -ForegroundColor Green
