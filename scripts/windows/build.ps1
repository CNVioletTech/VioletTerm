# Builds the Windows version with the GNU toolchain, everything inside one folder.
# Layout: <Root>\src (source), \cargo, \rustup, \mingw64, \shaders (from compile-shaders.ps1), \target
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File build.ps1 [-Cargo 'build --release'] [-Root C:\ssh-tool-build]
[CmdletBinding(PositionalBinding = $false)]
param([string]$Cargo = 'build --release', [string]$Root = 'C:\ssh-tool-build')
$env:RUSTUP_HOME = "$Root\rustup"
$env:CARGO_HOME = "$Root\cargo"
$env:CARGO_TARGET_DIR = "$Root\target"
$env:GPUI_SHADERS_DIR = "$Root\shaders"
# GCC and windres mishandle non-ASCII paths, so keep temporary files out of the user profile.
$env:TEMP = "$Root\tmp"; $env:TMP = "$Root\tmp"
$env:PATH = "$Root\cargo\bin;$Root\mingw64\bin;$env:PATH"
Set-Location "$Root\src"
cmd /c "cargo $Cargo 2>&1"
exit $LASTEXITCODE
