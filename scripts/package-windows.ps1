#!/usr/bin/env pwsh
# 为当前 Windows 主机编译并打包发布产物：
#   dist/arcanet-node-<version>-<target-triple>.zip
#   dist/SHA256SUMS.txt
[CmdletBinding()]
param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

$CargoToml = Get-Content (Join-Path $Root "Cargo.toml") -Raw
if ($CargoToml -notmatch '(?ms)^\[workspace\.package\]\s*$.*?^version\s*=\s*"([^"]+)"') {
    throw "无法从 Cargo.toml 的 [workspace.package] 中解析 version"
}
$Version = $Matches[1]

$HostTriple = ((& rustc -vV) | Select-String '^host:\s*(.+)$').Matches[0].Groups[1].Value.Trim()
if ($HostTriple -notlike '*windows*') {
    throw "package-windows.ps1 仅用于 Windows 宿主（当前 host: $HostTriple）；Linux 请使用 scripts/package.sh"
}

$Name = "arcanet-node-$Version-$HostTriple"
$Bin = "target\release\arcanet-node.exe"

if (-not $SkipBuild) {
    Write-Host "==> cargo build --release --locked -p arcanet-node -p arcanet-desktop"
    cargo build --release --locked -p arcanet-node -p arcanet-desktop
    if ($LASTEXITCODE -ne 0) { throw "cargo build 失败（exit $LASTEXITCODE）" }
}
if (-not (Test-Path $Bin)) {
    throw "未找到构建产物 $Bin，请先运行 cargo build --release"
}
$DesktopBin = "target\release\arcanet-desktop.exe"
if (-not (Test-Path $DesktopBin)) {
    throw "未找到桌面端产物 $DesktopBin，请先运行 cargo build --release -p arcanet-desktop"
}

$Dist = Join-Path $Root "dist"
$Stage = Join-Path $Dist $Name
$Zip = Join-Path $Dist "$Name.zip"
New-Item -ItemType Directory -Force -Path $Dist | Out-Null
if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null

Copy-Item $Bin $Stage
Copy-Item README.md, LICENSE-MIT, LICENSE-APACHE, CHANGELOG.md $Stage

if (Test-Path $Zip) { Remove-Item -Force $Zip }
Compress-Archive -Path $Stage -DestinationPath $Zip
Remove-Item -Recurse -Force $Stage

# 桌面端发布包：桌面程序与同目录的节点程序一起打包（GUI 的任务执行依赖同目录 arcanet-node）
$DesktopName = "arcanet-desktop-$Version-$HostTriple"
$DesktopStage = Join-Path $Dist $DesktopName
$DesktopZip = Join-Path $Dist "$DesktopName.zip"
if (Test-Path $DesktopStage) { Remove-Item -Recurse -Force $DesktopStage }
New-Item -ItemType Directory -Force -Path $DesktopStage | Out-Null
Copy-Item $DesktopBin $DesktopStage
Copy-Item $Bin $DesktopStage
Copy-Item README.md, LICENSE-MIT, LICENSE-APACHE, CHANGELOG.md $DesktopStage
if (Test-Path $DesktopZip) { Remove-Item -Force $DesktopZip }
Compress-Archive -Path $DesktopStage -DestinationPath $DesktopZip
Remove-Item -Recurse -Force $DesktopStage

# 重新生成 dist/ 下所有发布包的校验和
$ChecksumFile = Join-Path $Dist "SHA256SUMS.txt"
$Lines = Get-ChildItem $Dist -File |
    Where-Object { $_.Extension -in '.zip', '.gz' } |
    Sort-Object Name |
    ForEach-Object {
        $Hash = (Get-FileHash -Path $_.FullName -Algorithm SHA256).Hash.ToLower()
        "$Hash  $($_.Name)"
    }
# 使用 LF 行尾，保证 Linux / WSL 下 sha256sum -c 可直接校验
$Content = (($Lines -join "`n") + "`n")
[System.IO.File]::WriteAllText($ChecksumFile, $Content, (New-Object System.Text.ASCIIEncoding))

Write-Host ""
Write-Host "打包完成："
Write-Host "  dist\$Name.zip"
Write-Host "  dist\$DesktopName.zip"
Write-Host "  dist\SHA256SUMS.txt"
