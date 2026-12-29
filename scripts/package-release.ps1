#requires -Version 7.0
<#
.SYNOPSIS
    Builds Rustmote release artifacts (Windows x64 zip and Android arm64-v8a APK).

.DESCRIPTION
    Uses plain cargo (never sets CARGO_TARGET_DIR or --target-dir). Builds only:
    no tests, clippy or other checks are executed here. Artifacts and SHA-256
    files are written to -OutDir (default: dist/).

.EXAMPLE
    pwsh ./scripts/package-release.ps1 -Version 0.1.0
    pwsh ./scripts/package-release.ps1 -SkipAndroid -Version 0.1.0
    pwsh ./scripts/package-release.ps1 -SkipWindows -Version 0.1.0
#>
[CmdletBinding()]
param(
    [string]$Version = '',
    [switch]$SkipWindows,
    [switch]$SkipAndroid,
    [string]$OutDir = 'dist'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo
$onWindows = ($env:OS -eq 'Windows_NT')

function Assert-PlainCargo {
    if (-not [string]::IsNullOrEmpty($env:CARGO_TARGET_DIR)) {
        throw "CARGO_TARGET_DIR is set ('$env:CARGO_TARGET_DIR'). Rustmote release builds MUST use plain cargo."
    }
    $cargoConfig = Join-Path $repo '.cargo/config.toml'
    if ((Test-Path $cargoConfig) -and (Select-String -Path $cargoConfig -Pattern 'target-dir' -Quiet)) {
        throw '.cargo/config.toml sets target-dir. Remove it; Rustmote release builds MUST use plain cargo.'
    }
}

function Resolve-Version {
    param([string]$Requested)
    $value = $Requested.Trim()
    if ([string]::IsNullOrEmpty($value)) {
        $manifest = Get-Content -Path (Join-Path $repo 'Cargo.toml') -Raw
        if ($manifest -match '(?ms)^\[workspace\.package\]\s*\n(?:[^\[]*?)version\s*=\s*"([^"]+)"') {
            $value = $Matches[1]
        } else {
            throw 'Could not read version from Cargo.toml; pass -Version explicitly.'
        }
    }
    if ($value.StartsWith('v') -or $value.StartsWith('V')) {
        $value = $value.Substring(1)
    }
    if ($value -notmatch '^[0-9A-Za-z][0-9A-Za-z.\-+]*$') {
        throw "Invalid release version '$value'"
    }
    return $value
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
        throw 'ANDROID_HOME (or ANDROID_NDK_HOME) must be set to build the Android release APK.'
    }
    $ndkRoot = Join-Path $sdk 'ndk'
    if (-not (Test-Path $ndkRoot)) {
        throw "No Android NDK directory found under $ndkRoot"
    }
    $ndk = Get-ChildItem -Path $ndkRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
    if (-not $ndk) {
        throw "No Android NDK installed under $ndkRoot"
    }
    return $ndk.FullName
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

function Write-Checksum {
    param([string]$Path)
    $hash = (Get-FileHash -Path $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    $name = Split-Path -Leaf $Path
    Set-Content -Path "$Path.sha256" -Value "$hash  $name" -Encoding ascii
    $sizeMb = (Get-Item $Path).Length / 1MB
    Write-Host ("artifact: {0} ({1:N2} MB) sha256={2}" -f $name, $sizeMb, $hash)
}

Assert-PlainCargo
if ($SkipWindows -and $SkipAndroid) {
    throw 'Nothing to build: both -SkipWindows and -SkipAndroid were specified.'
}

$version = Resolve-Version -Requested $Version
$outPath = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $repo $OutDir }
New-Item -ItemType Directory -Path $outPath -Force | Out-Null
Write-Host "Rustmote release v$version -> $outPath"

if (-not $SkipWindows) {
    if (-not $onWindows) {
        throw 'The Windows release package can only be built on Windows; pass -SkipWindows on other hosts.'
    }
    Invoke-Step 'cargo build --release -p rustmote-ui-nsh' {
        cargo build --release -p rustmote-ui-nsh
    }
    $exe = Join-Path $repo 'target\release\rustmote-ui-nsh.exe'
    if (-not (Test-Path $exe)) {
        throw "Windows release binary not found at $exe"
    }
    $stage = Join-Path $outPath '_stage-windows'
    if (Test-Path $stage) {
        Remove-Item -Path $stage -Recurse -Force
    }
    New-Item -ItemType Directory -Path $stage | Out-Null
    Copy-Item -Path $exe -Destination (Join-Path $stage 'rustmote.exe')
    Copy-Item -Path (Join-Path $repo 'README.md') -Destination $stage
    $zip = Join-Path $outPath "rustmote-windows-x64-v$version.zip"
    if (Test-Path $zip) {
        Remove-Item -Path $zip -Force
    }
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -CompressionLevel Optimal
    Remove-Item -Path $stage -Recurse -Force
    Write-Checksum -Path $zip
}

if (-not $SkipAndroid) {
    $env:ANDROID_NDK_HOME = Resolve-AndroidNdk
    Invoke-Step 'cargo ndk -t arm64-v8a release (rustmote-android-bridge)' {
        cargo ndk -t arm64-v8a -o (Join-Path $repo 'android/app/src/main/jniLibs') build --release -p rustmote-android-bridge
    }
    $androidDir = Join-Path $repo 'android'
    Push-Location $androidDir
    try {
        if ($onWindows) {
            Invoke-Step 'gradlew assembleRelease' { .\gradlew.bat --no-daemon assembleRelease --console=plain }
        } else {
            Invoke-Step 'gradlew assembleRelease' { ./gradlew --no-daemon assembleRelease --console=plain }
        }
    } finally {
        Pop-Location
    }
    $apkDir = Join-Path $repo 'android/app/build/outputs/apk/release'
    $apk = Join-Path $apkDir 'app-release.apk'
    if (-not (Test-Path $apk)) {
        $apk = Join-Path $apkDir 'app-release-unsigned.apk'
    }
    if (-not (Test-Path $apk)) {
        throw "Android release APK not found under $apkDir"
    }
    $dest = Join-Path $outPath "rustmote-android-arm64-v8a-v$version.apk"
    Copy-Item -Path $apk -Destination $dest -Force
    Write-Checksum -Path $dest
}

Write-Host 'package-release: done'
