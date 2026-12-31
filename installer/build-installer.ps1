# Builds dist\MILocalConnect-<version>-windows-x86_64-setup.exe with NSIS.
# The standalone release exe must already exist in dist\.
param(
    [string]$Version = ""
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $Version) {
    $line = Select-String -Path (Join-Path $root "apps\desktop-gpui\Cargo.toml") -Pattern '^version = "([^"]+)"$' | Select-Object -First 1
    if (-not $line) { throw "could not read version from apps/desktop-gpui/Cargo.toml" }
    $Version = $line.Matches[0].Groups[1].Value
}
$source = Join-Path $root "dist\MILocalConnect-$Version-windows-x86_64.exe"
if (-not (Test-Path -LiteralPath $source)) {
    throw "missing standalone exe: $source"
}

$candidates = @(
    (Join-Path ${env:ProgramFiles(x86)} "NSIS\makensis.exe"),
    (Join-Path $env:ProgramFiles "NSIS\makensis.exe"),
    "makensis.exe"
)
$makensis = $candidates | Where-Object {
    if ($_ -eq "makensis.exe") { Get-Command $_ -ErrorAction SilentlyContinue } else { Test-Path -LiteralPath $_ }
} | Select-Object -First 1
if (-not $makensis) { throw "makensis.exe not found; install NSIS" }

& $makensis "/DVERSION=$Version" (Join-Path $PSScriptRoot "MILocalConnect.nsi")
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$out = Join-Path $root "dist\MILocalConnect-$Version-windows-x86_64-setup.exe"
$hash = (Get-FileHash -LiteralPath $out -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -LiteralPath "$out.sha256" -Value "$hash  $(Split-Path -Leaf $out)" -Encoding ascii
Write-Host "Installer: $out"
Write-Host "SHA256: $hash"
