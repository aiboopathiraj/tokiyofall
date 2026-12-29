# Build script for Windows 10/11 Desktop Bundle (zero Visual Studio / NuGet deps)
# Usage from PowerShell inside repo root:
#   powershell -ExecutionPolicy Bypass -File apps\windows\build_app.ps1
$ErrorActionPreference = "Stop"

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RootDir = Resolve-Path (Join-Path $ScriptDir "..\..")
$OutDir = Join-Path $RootDir "dist\TokiyoFall-Windows"

Write-Host "[1/3] Building Rust core binary (release)..."
Push-Location $RootDir
try {
    cargo build --release --bin tokiyofall
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

Write-Host "[2/3] Locating built-in .NET Framework csc.exe compiler..."
$CscCandidates = @(
    "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
    "$env:WINDIR\Microsoft.NET\Framework\v4.0.30319\csc.exe"
)
$CscPath = $CscCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $CscPath) {
    $CscCmd = Get-Command csc.exe -ErrorAction SilentlyContinue
    if ($CscCmd) { $CscPath = $CscCmd.Source }
}
if (-not $CscPath) {
    throw "Could not find csc.exe (.NET Framework 4.x). Run directly via: .\target\release\tokiyofall.exe desktop"
}

Write-Host "[3/3] Assembling portable Windows bundle at $OutDir ..."
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
Copy-Item -Force (Join-Path $RootDir "target\release\tokiyofall.exe") (Join-Path $OutDir "tokiyofall.exe")

& $CscPath `
    /nologo `
    /target:winexe `
    /optimize+ `
    /out:(Join-Path $OutDir "TokiyoFall.exe") `
    /r:System.dll `
    /r:System.Drawing.dll `
    /r:System.Windows.Forms.dll `
    /r:System.Web.Extensions.dll `
    (Join-Path $ScriptDir "TokiyoFallWin.cs")

if ($LASTEXITCODE -ne 0) {
    throw "csc.exe compilation failed with exit code $LASTEXITCODE"
}

$EnvExample = Join-Path $RootDir ".env"
if (Test-Path $EnvExample) {
    Copy-Item -Force $EnvExample (Join-Path $OutDir ".env")
}

Write-Host ""
Write-Host "Built Windows desktop bundle successfully:"
Write-Host "  1) Full Tray + Transparent Overlay + Hotkeys (Alt+Space): $OutDir\TokiyoFall.exe"
Write-Host "  2) Direct Desktop HUD Window:                            $OutDir\tokiyofall.exe desktop"
