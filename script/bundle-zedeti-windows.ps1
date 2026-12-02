<#
.SYNOPSIS
    Build an unsigned, per-user x64 MSI from the Zedeti release binaries.
.EXAMPLE
    cargo build --release --package zed --package cli
    dotnet tool install wix --version 5.0.2 --tool-path "$env:TEMP/zedeti-build-tools/wix-5.0.2"
    ./script/bundle-zedeti-windows.ps1
.NOTES
    Run from Windows with the .NET 8 runtime. Cargo's Zed build script stages
    conpty.dll and OpenConsole.exe alongside the binaries. The packager caches
    AMD AGS 6.3.0 and its license alongside them for graphics driver detection.
#>
[CmdletBinding()]
param(
    [string]$BuildDirectory = "$PSScriptRoot/../target/release",
    [string]$Output = "$PSScriptRoot/../target/Zedeti-GitGraph-x64.msi",
    [string]$WixPath = "$env:TEMP/zedeti-build-tools/wix-5.0.2/wix.exe",
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string]$Version
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath "$PSScriptRoot/..").Path
$build = (Resolve-Path -LiteralPath $BuildDirectory).Path
if (-not (Test-Path -LiteralPath $WixPath -PathType Leaf)) {
    throw 'Install WiX with: dotnet tool install wix --version 5.0.2 --tool-path "$env:TEMP/zedeti-build-tools/wix-5.0.2"'
}
foreach ($file in @('zed.exe', 'cli.exe', 'conpty.dll', 'OpenConsole.exe')) {
    if (-not (Test-Path -LiteralPath "$build/$file" -PathType Leaf)) {
        throw "Missing release input $build/$file"
    }
}

if (-not $Version) {
    $manifest = Get-Content -LiteralPath "$repo/crates/zed/Cargo.toml" -Raw
    $match = [regex]::Match($manifest, '(?m)^version\s*=\s*"(\d+\.\d+\.\d+)"')
    if (-not $match.Success) {
        throw 'Set -Version to a three-part MSI product version.'
    }
    $Version = $match.Groups[1].Value
}

$outputPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
$wixArguments = @(
    'build', "$PSScriptRoot/bundle-zedeti-windows.wxs",
    '-arch', 'x64',
    '-pdbtype', 'none',
    '-d', "BuildDirectory=$build",
    '-d', "LicenseFile=$repo/LICENSE-GPL",
    '-d', "IconFile=$repo/crates/zed/resources/windows/app-icon.ico",
    '-d', "Version=$Version",
    '-o', $outputPath
)
function Get-AgsFile([string]$name, [string]$source, [string]$hash) {
    $path = Join-Path $build $name
    if (-not (Test-Path -LiteralPath $path)) {
        Invoke-WebRequest "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/v6.3.0/$source" -OutFile $path
    }
    if ((Get-FileHash -LiteralPath $path).Hash -ne $hash) {
        throw "Incorrect SHA256 for $path"
    }
    return $path
}
$ags = Get-AgsFile 'amd_ags_x64.dll' 'ags_lib/lib/amd_ags_x64.dll' 'B27B070CA39DC37984FB3DDE0187515D36094E72CB881D7A99BD1055BEFD8DA2'
$agsLicense = Get-AgsFile 'AMD-AGS-LICENSE.txt' 'LICENSE.txt' '23A6E8FC35DE67D8C703134A6539736317438A5D9F90AB9CA9D04236EBF6AC81'
$wixArguments += @('-d', "AmdGpuServices=$ags", '-d', "AmdLicense=$agsLicense")

& $WixPath @wixArguments
if ($LASTEXITCODE -ne 0) {
    throw "WiX failed with exit code $LASTEXITCODE."
}
Write-Output $outputPath
