# MILocalConnect - Windows 网络放行脚本
#
# 以管理员身份运行一次即可：
#   powershell -ExecutionPolicy Bypass -File tools\windows\setup-firewall.ps1
#
# 作用：
#   1. 把 Wi-Fi/以太网从「公用网络」切换为「专用网络」（公用网络会拦掉入站发现）
#   2. 放行 mcl.exe / MILocalConnect.exe 的入站连接
#   3. 放行 mDNS 的 UDP 5353
#   4. 放行 KCP / Express / 剪贴板通道使用的动态端口段
#   5. 放行 LocalSend 的 UDP/TCP 53317（手机→电脑的传输请求通过 HTTPS TCP 到达）

$ErrorActionPreference = 'Stop'

$repoRoot = Resolve-Path (Join-Path $PSScriptRoot '..\..')
$log = Join-Path $env:TEMP 'mcl-firewall-setup.log'
function W($m) { $m | Tee-Object -FilePath $log -Append }

W "=== MILocalConnect 网络放行 ==="
W "仓库: $repoRoot"

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    W "[错误] 需要管理员权限：请右键 PowerShell 选择「以管理员身份运行」后再执行本脚本"
    exit 1
}

# 1. 切换当前活动网络为专用
Get-NetConnectionProfile | ForEach-Object {
    if ($_.NetworkCategory -ne 'Private' -and $_.IPv4Connectivity -ne 'NoTraffic') {
        try {
            Set-NetConnectionProfile -InterfaceAlias $_.InterfaceAlias -NetworkCategory Private
            W "[OK] $($_.InterfaceAlias) ($($_.Name)) 已切换为专用网络"
        } catch {
            W "[警告] $($_.InterfaceAlias) 切换失败: $_"
        }
    } else {
        W "[跳过] $($_.InterfaceAlias) 已是专用网络或未连接"
    }
}

# 2. 放行程序入站
$runningExes = @(Get-Process MILocalConnect -ErrorAction SilentlyContinue |
    Where-Object { $_.Path } | ForEach-Object { $_.Path })
$exes = @($runningExes) + @(
    (Join-Path $repoRoot 'target\release\mcl.exe'),
    'C:\mcl-target\release\MILocalConnect.exe',
    'C:\mcl-target\debug\MILocalConnect.exe',
    (Join-Path $repoRoot 'apps\desktop-gpui\target\release\MILocalConnect.exe'),
    (Join-Path $repoRoot 'apps\desktop-gpui\target\debug\MILocalConnect.exe'),
    (Join-Path $repoRoot 'dist\MILocalConnect.exe'),
    (Join-Path $repoRoot 'dist\MILocalConnect\MILocalConnect.exe')
) | Select-Object -Unique
$i = 0
foreach ($exe in $exes) {
    if (Test-Path $exe) {
        $name = "MILocalConnect-exe-$i"
        Remove-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue
        New-NetFirewallRule -DisplayName $name -Direction Inbound -Program (Resolve-Path $exe).Path -Action Allow -Profile Any -Enabled True | Out-Null
        W "[OK] 已放行: $exe"
        $i++
    }
}
if ($i -eq 0) { W "[警告] 未找到 MILocalConnect.exe 或 mcl.exe，请先完成 Windows 构建" }

# 3. mDNS
Remove-NetFirewallRule -DisplayName "MILocalConnect-mDNS" -ErrorAction SilentlyContinue
New-NetFirewallRule -DisplayName "MILocalConnect-mDNS" -Direction Inbound -Protocol UDP -LocalPort 5353 -Action Allow -Profile Any -Enabled True | Out-Null
W "[OK] 已放行 UDP 5353 (mDNS)"

# 4. LocalSend：手机发送传输请求走 HTTPS(TCP) 53317，局域网发现/注册走 UDP 53317。
foreach ($rule in @(
    @{ Name = 'MILocalConnect-LocalSend-TCP'; Protocol = 'TCP'; Port = '53317' },
    @{ Name = 'MILocalConnect-LocalSend-UDP'; Protocol = 'UDP'; Port = '53317' }
)) {
    Remove-NetFirewallRule -DisplayName $rule.Name -ErrorAction SilentlyContinue
    New-NetFirewallRule -DisplayName $rule.Name -Direction Inbound -Protocol $rule.Protocol -LocalPort $rule.Port -Action Allow -Profile Any -Enabled True | Out-Null
    W "[OK] 已放行 $($rule.Protocol) $($rule.Port) (LocalSend)"
}

# 5. 动态端口段（KCP / Express / 二级通道）
Remove-NetFirewallRule -DisplayName "MILocalConnect-dynamic" -ErrorAction SilentlyContinue
Remove-NetFirewallRule -DisplayName "MILocalConnect-dynamic-tcp" -ErrorAction SilentlyContinue
New-NetFirewallRule -DisplayName "MILocalConnect-dynamic" -Direction Inbound -Protocol UDP -LocalPort 1024-65535 -Action Allow -Profile Private -Enabled True | Out-Null
New-NetFirewallRule -DisplayName "MILocalConnect-dynamic-tcp" -Direction Inbound -Protocol TCP -LocalPort 1024-65535 -Action Allow -Profile Private -Enabled True | Out-Null
W "[OK] 已放行动态端口段 (UDP+TCP, 专用网络)"

W "=== 完成 ==="
Write-Host ""
Write-Host "下一步：重新启动 MILocalConnect，然后手机打开 LocalSend / 小米互传发送文件（LocalSend 端口 53317 已放行）。" -ForegroundColor Green
