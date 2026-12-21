#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Uninstall gdrive-syncd system-wide on Linux.
.DESCRIPTION
    Disables the global systemd user unit if enabled, removes the system-wide
    unit file and binary (elevating via sudo/doas only when non-root), and
    optionally disables lingering for a specified user. Per-user config, state
    databases, token caches, and synced files are preserved.
#>
[CmdletBinding()]
param(
    [string]$Prefix = '/usr/local',
    [string]$BinDir,
    [string]$SystemdDir,
    [string]$Unit = 'gdrive-syncd.service',
    [switch]$NoSystemd,
    [string]$DisableLingerUser,
    [switch]$DryRun,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName [OPTIONS]

Uninstall gdrive-syncd system-wide on Linux (disables the global user unit,
removes the system-wide unit file, and removes the binary). Per-user config,
state databases, token caches, and synced files are preserved.

Options:
  -Prefix <PATH>              Installation prefix (default: /usr/local)
  -BinDir <PATH>              Override binary directory (default: <prefix>/bin)
  -SystemdDir <PATH>          Override systemd user unit dir (default: <prefix>/lib/systemd/user)
  -Unit <NAME>                systemd user unit name (default: gdrive-syncd.service)
  -NoSystemd                  Skip disabling/removing the systemd unit
  -DisableLingerUser <USER>   Also run 'loginctl disable-linger USER'
  -DryRun                     Show actions without making changes
  -Help                       Show this help message and exit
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

function Invoke-Privileged {
    param([Parameter(Mandatory)][string[]]$CommandArgs)

    if ($DryRun) {
        Write-Host "[dry-run] $($CommandArgs -join ' ')"
        return
    }

    $uid = (& id -u).Trim()
    if ($uid -eq '0') {
        $cmd = $CommandArgs[0]
        $rest = $CommandArgs[1..($CommandArgs.Length - 1)]
        & $cmd @rest
    } elseif (Get-Command sudo -ErrorAction SilentlyContinue) {
        & sudo @CommandArgs
    } elseif (Get-Command doas -ErrorAction SilentlyContinue) {
        & doas @CommandArgs
    } else {
        throw "root privileges required for '$($CommandArgs -join ' ')' (install sudo/doas or run as root)"
    }

    if ($LASTEXITCODE -ne 0) {
        throw "privileged command failed with exit code $LASTEXITCODE"
    }
}

$CleanPrefix = $Prefix.TrimEnd('/')
if ([string]::IsNullOrEmpty($CleanPrefix)) { $CleanPrefix = '/' }

$TargetBinDir = if ([string]::IsNullOrWhiteSpace($BinDir)) { Join-Path $CleanPrefix 'bin' } else { $BinDir }
$TargetSystemdDir = if ([string]::IsNullOrWhiteSpace($SystemdDir)) { Join-Path $CleanPrefix 'lib/systemd/user' } else { $SystemdDir }
$BinaryPath = Join-Path $TargetBinDir 'gdrive-syncd'
$UnitPath = Join-Path $TargetSystemdDir $Unit
$Removed = $false

if (-not $NoSystemd) {
    if (Get-Command systemctl -ErrorAction SilentlyContinue) {
        $globalState = (& systemctl --global is-enabled $Unit 2>$null)
        if ($globalState -eq 'enabled' -or $globalState -eq 'enabled-runtime') {
            Write-Host "Disabling $Unit globally..."
            try { Invoke-Privileged @('systemctl', '--global', 'disable', $Unit) } catch { Write-Host "Note: $_" }
        } else {
            if ([string]::IsNullOrWhiteSpace($globalState)) { $globalState = 'none' }
            Write-Host "Note: $Unit is not globally enabled (state: $globalState)."
        }
    }

    if (Test-Path -Path $UnitPath) {
        Write-Host "Removing $UnitPath..."
        Invoke-Privileged @('rm', '-f', $UnitPath)
        $Removed = $true
    } else {
        Write-Host "Unit file not found (skipped): $UnitPath"
    }
}

if (-not [string]::IsNullOrWhiteSpace($DisableLingerUser)) {
    if (-not (Get-Command loginctl -ErrorAction SilentlyContinue)) {
        throw 'required command not found: loginctl'
    }
    & id $DisableLingerUser *> $null
    if ($LASTEXITCODE -ne 0) {
        throw "user not found: $DisableLingerUser"
    }
    Write-Host "Disabling lingering for user $DisableLingerUser..."
    Invoke-Privileged @('loginctl', 'disable-linger', $DisableLingerUser)
}

if (Test-Path -Path $BinaryPath) {
    Write-Host "Removing $BinaryPath..."
    Invoke-Privileged @('rm', '-f', $BinaryPath)
    $Removed = $true
} else {
    Write-Host "Binary not found (skipped): $BinaryPath"
}

Write-Host ''
if ($DryRun) {
    Write-Host 'Dry run complete; no changes were made.'
} elseif ($Removed) {
    Write-Host 'Uninstalled gdrive-syncd system-wide.'
} else {
    Write-Host 'Nothing to remove.'
}

Write-Host ''
Write-Host 'Per-user configs, state databases, token caches, and synced files were preserved.'
Write-Host 'To remove user config/data (without deleting synced files), run:'
Write-Host '  ./scripts/clean/clean-user.ps1     (for current user)'
Write-Host '  ./scripts/clean/clean-system.ps1   (for specified/all users)'
