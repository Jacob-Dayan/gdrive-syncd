#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Uninstall gdrive-syncd for the current Linux user.
.DESCRIPTION
    Disables and stops the user systemd service, removes the unit file, and
    removes the binary. Config, state database, token cache, and synced files
    are preserved.
#>
[CmdletBinding()]
param(
    [string]$BinDir,
    [string]$SystemdDir,
    [string]$Unit = 'gdrive-syncd.service',
    [switch]$NoSystemd,
    [switch]$DryRun,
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

$DefaultBinDir = if (-not [string]::IsNullOrEmpty($env:XDG_BIN_HOME)) {
    $env:XDG_BIN_HOME
} else {
    Join-Path $HOME '.local/bin'
}

$ConfigHome = if (-not [string]::IsNullOrEmpty($env:XDG_CONFIG_HOME)) {
    $env:XDG_CONFIG_HOME
} else {
    Join-Path $HOME '.config'
}
$DefaultSystemdDir = Join-Path $ConfigHome 'systemd/user'
$DefaultUnit = 'gdrive-syncd.service'

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName [OPTIONS]

Uninstall gdrive-syncd for the current user (stops/disables the user systemd
unit, removes the unit file, and removes the binary). Config, state DB, token
cache, and synced files are preserved.

Options:
  -BinDir <PATH>      Directory containing binary (default: $DefaultBinDir)
  -SystemdDir <PATH>  Directory containing user unit (default: $DefaultSystemdDir)
  -Unit <NAME>        systemd user unit name (default: $DefaultUnit)
  -NoSystemd          Skip disabling/removing the systemd --user unit
  -DryRun             Show actions without making changes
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
if ([string]::IsNullOrWhiteSpace($Unit)) {
    throw '-Unit must not be empty'
}

$TargetBinDir = if ([string]::IsNullOrWhiteSpace($BinDir)) { $DefaultBinDir } else { Expand-HomePath $BinDir }
$TargetSystemdDir = if ([string]::IsNullOrWhiteSpace($SystemdDir)) { $DefaultSystemdDir } else { Expand-HomePath $SystemdDir }
$BinaryPath = Join-Path $TargetBinDir 'gdrive-syncd'
$UnitPath = Join-Path $TargetSystemdDir $Unit
$Removed = $false

if (-not $NoSystemd) {
    if (Get-Command systemctl -ErrorAction SilentlyContinue) {
        if ($DryRun) {
            Write-Host "[dry-run] systemctl --user disable --now $Unit"
        } else {
            & systemctl --user disable --now $Unit *> $null
            if ($LASTEXITCODE -eq 0) {
                Write-Host "Disabled and stopped $Unit."
            } else {
                Write-Host "Note: $Unit was not active/enabled (or user systemd session is inactive)."
            }
        }
    }

    if (Test-Path -Path $UnitPath) {
        Write-Host "Removing $UnitPath..."
        if ($DryRun) {
            Write-Host "[dry-run] rm -f $UnitPath"
        } else {
            Remove-Item -Path $UnitPath -Force
        }
        $Removed = $true
    } else {
        Write-Host "Unit file not found (skipped): $UnitPath"
    }

    if (Get-Command systemctl -ErrorAction SilentlyContinue) {
        if ($DryRun) {
            Write-Host '[dry-run] systemctl --user daemon-reload'
        } else {
            & systemctl --user daemon-reload *> $null
        }
    }
}

if (Test-Path -Path $BinaryPath) {
    Write-Host "Removing $BinaryPath..."
    if ($DryRun) {
        Write-Host "[dry-run] rm -f $BinaryPath"
    } else {
        Remove-Item -Path $BinaryPath -Force
    }
    $Removed = $true
} else {
    Write-Host "Binary not found (skipped): $BinaryPath"
}

Write-Host ''
if ($DryRun) {
    Write-Host 'Dry run complete; no changes were made.'
} elseif ($Removed) {
    Write-Host 'Uninstalled gdrive-syncd for the current user.'
} else {
    Write-Host 'Nothing to remove.'
}

Write-Host ''
Write-Host 'Config, state database, token cache, and synced files were preserved.'
Write-Host 'To remove config/data (without deleting synced files), run:'
Write-Host '  ./scripts/clean/clean-user.ps1'
