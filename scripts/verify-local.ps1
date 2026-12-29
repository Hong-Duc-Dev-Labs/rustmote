#requires -Version 7.0
<#
.SYNOPSIS
    Local-only verification for Rustmote. No GitHub Actions test jobs exist.

.DESCRIPTION
    Runs plain cargo (never sets CARGO_TARGET_DIR or --target-dir), the Android
    NDK check, and the Android JVM unit tests locally. Use -Hardware to also run
    the ignored live hardware smoke tests and the latency benchmark (requires an
    interactive desktop, GPU and hardware H.264 MFTs).

.EXAMPLE
    pwsh ./scripts/verify-local.ps1
    pwsh ./scripts/verify-local.ps1 -Hardware
#>
[CmdletBinding()]
param(
    [switch]$Hardware
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo

function Assert-PlainCargo {
    if (-not [string]::IsNullOrEmpty($env:CARGO_TARGET_DIR)) {
        throw "CARGO_TARGET_DIR is set ('$env:CARGO_TARGET_DIR'). Rustmote builds MUST use plain cargo; clear it before running."
    }
    if (-not [string]::IsNullOrEmpty($env:CARGO_BUILD_BUILD_DIR)) {
        throw "CARGO_BUILD_BUILD_DIR is set ('$env:CARGO_BUILD_BUILD_DIR'). Rustmote builds MUST use plain cargo; clear it before running."
    }
    $cargoConfig = Join-Path $repo '.cargo/config.toml'
    if ((Test-Path $cargoConfig) -and
        (Select-String -Path $cargoConfig -Pattern '(?m)^\s*(?:build\.)?(?:target-dir|build-dir)\s*=' -Quiet)) {
        throw ".cargo/config.toml sets target-dir or build-dir. Remove it; Rustmote builds MUST use plain cargo."
    }
}

function Invoke-Step {
    param(
        [string]$Label,
        [scriptblock]$Command
    )
    Write-Host "==> $Label"
    & $Command
    if ($LASTEXITCODE -ne 0) {
        throw "$Label failed with exit code $LASTEXITCODE"
    }
}

function ConvertTo-NdkSortKey {
    param([string]$Name)
    $parts = @([regex]::Matches($Name, '\d+') | ForEach-Object { [long]$_.Value })
    while ($parts.Count -lt 4) {
        $parts += 0L
    }
    return (($parts[0..3] | ForEach-Object { '{0:D12}' -f $_ }) -join '.')
}

function Resolve-AndroidNdk {
    if (-not [string]::IsNullOrEmpty($env:ANDROID_NDK_HOME)) {
        return $env:ANDROID_NDK_HOME
    }
    $sdk = if (-not [string]::IsNullOrEmpty($env:ANDROID_HOME)) {
        $env:ANDROID_HOME
    } elseif (-not [string]::IsNullOrEmpty($env:ANDROID_SDK_ROOT)) {
        $env:ANDROID_SDK_ROOT
    } else {
        ''
    }
    if ([string]::IsNullOrEmpty($sdk)) {
        throw 'ANDROID_HOME (or ANDROID_NDK_HOME) must be set to run the cargo ndk check.'
    }
    $ndkRoot = Join-Path $sdk 'ndk'
    if (-not (Test-Path $ndkRoot)) {
        throw "No Android NDK directory found under $ndkRoot"
    }
    $ndk = Get-ChildItem -Path $ndkRoot -Directory |
        Sort-Object @{ Expression = { ConvertTo-NdkSortKey -Name $_.Name } } -Descending |
        Select-Object -First 1
    if (-not $ndk) {
        throw "No Android NDK installed under $ndkRoot"
    }
    return $ndk.FullName
}

Assert-PlainCargo

$drive = (Get-Item $repo).PSDrive
$freeBefore = (Get-PSDrive -Name $drive.Name).Free
Write-Host ("Disk free before: {0}: {1:N2} GB" -f $drive.Name, ($freeBefore / 1GB))
if ($freeBefore -lt 2GB) {
    throw "Less than 2 GB free on $($drive.Name):. Free disk space before verifying."
}

Invoke-Step 'cargo test --workspace' { cargo test --workspace }
Invoke-Step 'cargo check --workspace --all-targets' { cargo check --workspace --all-targets }
Invoke-Step 'cargo clippy --workspace --all-targets' { cargo clippy --workspace --all-targets }

$ndk = Resolve-AndroidNdk
$env:ANDROID_NDK_HOME = $ndk
Invoke-Step 'cargo ndk -t arm64-v8a check -p rustmote-android-bridge' {
    cargo ndk -t arm64-v8a check -p rustmote-android-bridge
}

$androidDir = Join-Path $repo 'android'
$onWindows = ($env:OS -eq 'Windows_NT')
Push-Location $androidDir
try {
    if ($onWindows) {
        Invoke-Step 'gradlew testDebugUnitTest' { .\gradlew.bat --no-daemon testDebugUnitTest --console=plain }
    } else {
        Invoke-Step 'gradlew testDebugUnitTest' { ./gradlew --no-daemon testDebugUnitTest --console=plain }
    }
} finally {
    Pop-Location
}

if ($Hardware) {
    # hw_smoke includes live desktop/GPU scenarios; serialize them so no two
    # tests contend for the same DXGI/MFT resources on this desktop.
    Invoke-Step 'hw_smoke (ignored, release)' {
        cargo test --release -p rustmote-win-host --test hw_smoke -- --ignored --test-threads=1 --nocapture
    }
    Invoke-Step 'hw_render_smoke (ignored, release)' {
        cargo test --release -p rustmote-ui-nsh --test hw_render_smoke -- --ignored --nocapture
    }
    Invoke-Step 'live_input (ignored, release)' {
        cargo test --release -p rustmote-win-host --test live_input -- --ignored --nocapture
    }
    Invoke-Step 'bench-latency (release)' {
        cargo run --release -p rustmote-bench-latency -- --seconds 10 --report (Join-Path $repo 'dist/bench-latency.json')
    }
}

$freeAfter = (Get-PSDrive -Name $drive.Name).Free
Write-Host ("Disk free after: {0}: {1:N2} GB" -f $drive.Name, ($freeAfter / 1GB))
Write-Host 'verify-local: PASS'
