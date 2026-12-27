# Builds dist\AuraLens-<version>.msi from dist\AuraLens.exe (run build.bat first).
# WiX 5 is fetched into target\wix the first time.
param([string]$Exe = 'dist\AuraLens.exe', [string]$Version, [string]$Out)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
if (-not $Version) { $Version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "([^"]+)"').Groups[1].Value }
if (-not $Out) { $Out = "dist\AuraLens-$Version.msi" }
$wix = 'target\wix\wix.exe'
if (-not (Test-Path $wix)) {
    dotnet tool install wix --version 5.0.2 --tool-path target\wix
    if ($LASTEXITCODE) { throw 'Could not install WiX (it needs the .NET SDK)' }
}
& $wix extension add WixToolset.UI.wixext/5.0.2
if ($LASTEXITCODE) { throw 'Could not add the WiX UI extension' }
& $wix build installer\AuraLens.wxs -ext WixToolset.UI.wixext -arch x64 -d "Version=$Version" -d "Exe=$Exe" -pdbtype none -o $Out
if ($LASTEXITCODE) { throw 'Building the MSI failed' }
Write-Host "Done: $Out"
