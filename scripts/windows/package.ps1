# 打出 Windows 正式版安装包（.exe）和绿色压缩包（.zip），不含 selftest。
# 用法：powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\package.ps1 [-Root C:\ssh-tool-build] [-Nsis C:\ssh-tool-build\nsis]
[CmdletBinding(PositionalBinding = $false)]
param(
    [string]$Root = 'C:\ssh-tool-build',
    [string]$Nsis = 'C:\ssh-tool-build\nsis',
    [switch]$SkipBuild
)
$ErrorActionPreference = 'Stop'
$src = "$Root\src"
$dist = "$Root\dist"
New-Item -ItemType Directory -Force $dist | Out-Null

$cargoToml = Get-Content "$src\Cargo.toml" -Raw -Encoding UTF8
$verMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
if (-not $verMatch.Success) { throw '读不到 Cargo.toml 里的版本号' }
$version = $verMatch.Groups[1].Value

if (-not $SkipBuild) {
    & "$PSScriptRoot\build.ps1" -Cargo 'build --release --offline --locked' -Root $Root
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$exe = "$Root\target\release\violetterm.exe"
if (-not (Test-Path $exe)) { throw "找不到 $exe" }

# 确认没有把 selftest 编译进正式版
$text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($exe))
if ($text.Contains('SSH_TOOL_SELFTEST') -or $text.Contains('VIOLETTERM_SELFTEST')) { throw '正式版里带进了 selftest 代码' }

# 1. 便携压缩包（zip）
$zip = "$dist\VioletTerm-$version-x64-portable.zip"
$stage = "$Root\tmp\portable-stage"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Force $stage | Out-Null
Copy-Item $exe "$stage\violetterm.exe"
Copy-Item "$src\LICENSE" "$stage\LICENSE"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path "$stage\*" -DestinationPath $zip -CompressionLevel Optimal
Remove-Item $stage -Recurse -Force
Write-Host "PORTABLE $zip ($([math]::Round((Get-Item $zip).Length / 1MB, 2)) MB)"

# 2. NSIS 安装包（setup.exe）
$makensis = Get-ChildItem -Path $Nsis -Filter 'makensis.exe' -Recurse -ErrorAction SilentlyContinue | Sort-Object { $_.FullName.Length } | Select-Object -First 1
if (-not $makensis) {
    $cmd = Get-Command makensis.exe -ErrorAction SilentlyContinue
    if ($cmd) { $makensis = Get-Item $cmd.Source }
}
if (-not $makensis) { throw "找不到 makensis.exe（查了 $Nsis 和 PATH）" }

$setup = "$dist\VioletTerm-$version-x64-setup.exe"
if (Test-Path $setup) { Remove-Item $setup -Force }
& $makensis.FullName "/INPUTCHARSET" "UTF8" "/DVERSION=$version" "/DEXE_PATH=$exe" "/DOUT_FILE=$setup" "$src\scripts\windows\installer.nsi"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host "INSTALLER $setup ($([math]::Round((Get-Item $setup).Length / 1MB, 2)) MB)"
