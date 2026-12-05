<#
.SYNOPSIS
  Build and verify SilkWarp v5 Native Windows binaries, sw_ffi.dll, and v5 Desktop UI.
#>
param(
    [switch]$RunBench
)

$ErrorActionPreference = "Stop"
$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
$env:PATH = "$userPath;$env:PATH"

$v5Root = Split-Path -Parent $PSScriptRoot
Push-Location $v5Root
try {
    Write-Host "[1/4] Running Rust workspace unit & C-ABI tests..." -ForegroundColor Cyan
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[2/4] Running strict clippy checks..." -ForegroundColor Cyan
    cargo clippy --workspace --all-targets -- -D warnings
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[3/4] Building Windows Release native binaries & sw_ffi.dll..." -ForegroundColor Cyan
    cargo build --release --workspace
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    Write-Host "[4/4] Building v5 Lightweight Desktop UI..." -ForegroundColor Cyan
    Push-Location (Join-Path $v5Root "apps\desktop-ui")
    try {
        if (-not (Test-Path "node_modules")) {
            npm install --no-audit --no-fund
        }
        npm run build
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }

    if ($RunBench) {
        Write-Host "`nRunning 4s real hardware HEVC loopback benchmark..." -ForegroundColor Green
        $hostProc = Start-Process -FilePath ".\target\release\sw-host.exe" `
            -ArgumentList @("--bind", "127.0.0.1:49160", "--codec", "hevc", "--fps", "60", "--bitrate-kbps", "20000", "--oneshot", "--no-input-inject") `
            -PassThru -NoNewWindow
        Start-Sleep -Milliseconds 600
        & ".\target\release\sw-client.exe" --connect "127.0.0.1:49160" --codec hevc --fps 60 --bitrate-kbps 20000 --bench-seconds 4
        if (-not $hostProc.HasExited) { Stop-Process -Id $hostProc.Id -Force -ErrorAction SilentlyContinue }
    }

    Write-Host "`n[OK] SilkWarp v5 Windows build complete." -ForegroundColor Green
    Get-ChildItem target\release\sw-host.exe, target\release\sw-client.exe, target\release\sw_ffi.dll, target\release\libsw_ffi.a -ErrorAction SilentlyContinue |
        Select-Object Name, @{N='SizeMB';E={[math]::Round($_.Length/1MB,2)}}
} finally {
    Pop-Location
}
