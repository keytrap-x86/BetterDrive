<#
.SYNOPSIS
    Builds the per-machine enterprise MSI installer for BetterDrive (WiX v4).
.EXAMPLE
    .\windows\msi\build-msi.ps1 -Version 0.3.31 -Arch x64 -BinDir target\x86_64-pc-windows-msvc\release
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [ValidateSet("x64", "arm64")]
    [string]$Arch = "x64",
    [string]$BinDir = "",
    [string]$OutDir = "target\installer"
)

$ErrorActionPreference = "Stop"

if (-not $Version) {
    $meta = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
    $Version = ($meta.packages | Where-Object name -eq "bd-app" | Select-Object -First 1).version
}

if (-not $BinDir) {
    $targetTriple = if ($Arch -eq "arm64") { "aarch64-pc-windows-msvc" } else { "x86_64-pc-windows-msvc" }
    $BinDir = "target\$targetTriple\release"
}

if (-not (Get-Command wix -ErrorAction SilentlyContinue)) {
    Write-Error "WiX Toolset v4 ('wix') is not installed. Install with: dotnet tool install --global wix"
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$outFile = Join-Path $OutDir "BetterDrive-$Version-windows-$Arch.msi"

& wix build "windows\msi\BetterDrive.wxs" `
    -arch $Arch `
    -d "AppVersion=$Version" `
    -d "BinDir=$BinDir" `
    -o $outFile

if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

Write-Host "Ready: $outFile"
