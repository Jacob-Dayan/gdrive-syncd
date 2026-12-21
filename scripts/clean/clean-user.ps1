#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Remove gdrive-syncd configuration and/or state data for the current Linux user.
.DESCRIPTION
    Deletes ~/.config/gdrive-syncd and/or ~/.local/share/gdrive-syncd (respecting
    XDG paths) after confirmation. Never deletes the local synced folder.
#>
[CmdletBinding()]
param(
    [string]$ConfigDir,
    [string]$DataDir,
    [switch]$ConfigOnly,
    [switch]$DataOnly,
    [switch]$Force,
    [switch]$DryRun,
    [Alias('y')]
    [switch]$Yes,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Expand-HomePath {
    param([Parameter(Mandatory)][string]$PathValue)
    if ($PathValue -eq '~') { return $HOME }
    if ($PathValue.StartsWith('~/')) { return Join-Path $HOME $PathValue.Substring(2) }
    return $PathValue
}

function Assert-SafeTarget {
    param([Parameter(Mandatory)][string]$PathValue)
    $clean = $PathValue.TrimEnd('/')
    $homeClean = $HOME.TrimEnd('/')
    if ([string]::IsNullOrEmpty($clean) -or $clean -eq '/' -or $clean -eq $homeClean) {
        throw "refusing to remove unsafe target path: '$PathValue'"
    }
}

$ConfigHome = if (-not [string]::IsNullOrEmpty($env:XDG_CONFIG_HOME)) { $env:XDG_CONFIG_HOME } else { Join-Path $HOME '.config' }
$DataHome = if (-not [string]::IsNullOrEmpty($env:XDG_DATA_HOME)) { $env:XDG_DATA_HOME } else { Join-Path $HOME '.local/share' }
$DefaultConfigDir = Join-Path $ConfigHome 'gdrive-syncd'
$DefaultDataDir = Join-Path $DataHome 'gdrive-syncd'

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName [OPTIONS]

Remove gdrive-syncd configuration and/or state data for the current user.
Your local synced folder (e.g. ~/GoogleDrive) is NEVER deleted.

Options:
  -ConfigDir <PATH>   Config directory to remove (default: $DefaultConfigDir)
  -DataDir <PATH>     Data directory to remove (default: $DefaultDataDir)
  -ConfigOnly         Remove only config directory
  -DataOnly           Remove only data directory (state.db, token_cache.json)
  -Force              Proceed even if gdrive-syncd.service appears active
  -DryRun             Show what would be removed without deleting anything
  -Yes, -y            Skip interactive confirmation prompt
  -Help               Show this help message and exit
"@ | Write-Host
    exit 0
}

$isLinuxPlatform = [System.Runtime.InteropServices.RuntimeInformation]::IsOSPlatform(
    [System.Runtime.InteropServices.OSPlatform]::Linux
)
if (-not $isLinuxPlatform) {
    throw 'gdrive-syncd is supported on Linux only.'
}
if ($ConfigOnly -and $DataOnly) {
    throw '-ConfigOnly and -DataOnly cannot be used together'
}

$TargetConfigDir = if ([string]::IsNullOrWhiteSpace($ConfigDir)) { $DefaultConfigDir } else { Expand-HomePath $ConfigDir }
$TargetDataDir = if ([string]::IsNullOrWhiteSpace($DataDir)) { $DefaultDataDir } else { Expand-HomePath $DataDir }

if ((-not $Force) -and (-not $DryRun) -and (Get-Command systemctl -ErrorAction SilentlyContinue)) {
    & systemctl --user is-active --quiet gdrive-syncd.service *> $null
    if ($LASTEXITCODE -eq 0) {
        throw "gdrive-syncd.service is currently active (stop it first with 'systemctl --user stop gdrive-syncd.service', or pass -Force)"
    }
}

$Targets = [System.Collections.Generic.List[string]]::new()
if ((-not $DataOnly) -and (Test-Path -Path $TargetConfigDir)) {
    Assert-SafeTarget $TargetConfigDir
    $Targets.Add($TargetConfigDir)
}
if ((-not $ConfigOnly) -and (Test-Path -Path $TargetDataDir)) {
    Assert-SafeTarget $TargetDataDir
    $Targets.Add($TargetDataDir)
}

if ($Targets.Count -eq 0) {
    Write-Host 'Nothing to clean (no matching gdrive-syncd config/data directories found).'
    exit 0
}

Write-Host 'The following gdrive-syncd directories will be permanently removed:'
foreach ($t in $Targets) {
    Write-Host "  $t"
}
Write-Host ''
Write-Host 'Your synced folder (e.g. ~/GoogleDrive) will NOT be touched.'

if ($DryRun) {
    Write-Host ''
    Write-Host 'Dry run complete; no files were deleted.'
    exit 0
}

if (-not $Yes) {
    if ([Console]::IsInputRedirected) {
        throw 'non-interactive stdin detected; re-run with -Yes to confirm deletion'
    }
    Write-Host ''
    $answer = Read-Host 'Proceed? [y/N]'
    if ($answer -notin @('y', 'Y', 'yes', 'YES')) {
        Write-Host 'Aborted.'
        exit 0
    }
}

foreach ($t in $Targets) {
    Remove-Item -Path $t -Recurse -Force
    Write-Host "Removed $t"
}

Write-Host ''
Write-Host 'Cleaned gdrive-syncd config/data successfully.'
