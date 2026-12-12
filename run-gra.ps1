#requires -Version 5.1
param(
    [switch]$Once,
    [switch]$DueOnly
)
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8

$RootDir = $PSScriptRoot
Set-Location $RootDir

$ConfigPath = Join-Path $RootDir "config\gra.toml"
$DataDir = Join-Path $RootDir "data"
$TmpDir = Join-Path $RootDir "tmp"
$GraExe = Join-Path $RootDir "gra\target\release\gra.exe"
$FetcherProfile = Join-Path $RootDir "fetcher\browser_profile"

New-Item -ItemType Directory -Force -Path $DataDir, $TmpDir | Out-Null

if (-not (Test-Path $ConfigPath)) {
    Write-Error "Missing config file: $ConfigPath"
    exit 1
}

if (-not (Test-Path $GraExe)) {
    Write-Host "Release binary not found. Building GRA..." -ForegroundColor Yellow
    Push-Location (Join-Path $RootDir "gra")
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path $FetcherProfile)) {
    Write-Warning "browser_profile not found at $FetcherProfile."
    Write-Warning "Run: .\fetcher\.venv\Scripts\python.exe .\fetcher\fetch.py --login"
}

$env:GRA_ROOT = $RootDir
if ($Once) {
    Write-Host "Running one-shot GRA check with config $ConfigPath ..." -ForegroundColor Green
    $ArgsList = @("--config", $ConfigPath, "check-all")
    if ($DueOnly) {
        $ArgsList += "--due-only"
    }
    & $GraExe @ArgsList
    exit $LASTEXITCODE
}

Write-Host "Starting GRA with config $ConfigPath ..." -ForegroundColor Green
& $GraExe --config $ConfigPath
exit $LASTEXITCODE
