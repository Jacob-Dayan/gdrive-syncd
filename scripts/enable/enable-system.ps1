#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Enable gdrive-syncd globally for all users on this Linux machine.
.DESCRIPTION
    Verifies the unit exists in the system-wide systemd user unit search path,
    runs 'systemctl --global enable' (elevating via sudo/doas if needed), and
    optionally enables lingering for a specified user.
#>
[CmdletBinding()]
param(
    [string]$Unit = 'gdrive-syncd.service',
    [string]$LingerUser,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$DefaultUnit = 'gdrive-syncd.service'

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName [OPTIONS]

Enable gdrive-syncd globally for all users on this machine via
'systemctl --global enable' so it starts automatically on user login.

Options:
  -Unit <NAME>          systemd user unit name (default: $DefaultUnit)
  -LingerUser <USER>    Also enable lingering for USER (runs at boot and after logout)
  -Help                 Show this help message and exit
"@ | Write-Host
    exit 0
}

$isLinuxPlatform = [System.Runtime.InteropServices.RuntimeInformation]::IsOSPlatform(
    [System.Runtime.InteropServices.OSPlatform]::Linux
)
if (-not $isLinuxPlatform) {
    throw 'gdrive-syncd is supported on Linux only.'
}

function Invoke-Privileged {
    param([Parameter(Mandatory)][string[]]$CommandArgs)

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

function Test-SystemWideUnit {
    param([Parameter(Mandatory)][string]$UnitName)

    $searchDirs = @(
        '/etc/systemd/user',
        '/usr/local/share/systemd/user',
        '/usr/share/systemd/user',
        '/usr/local/lib/systemd/user',
        '/usr/lib/systemd/user'
    )
    foreach ($dir in $searchDirs) {
        if (Test-Path -Path (Join-Path $dir $UnitName) -PathType Leaf) {
            return $true
        }
    }
    return $false
}

if ([string]::IsNullOrWhiteSpace($Unit)) {
    throw '-Unit must not be empty'
}
if (-not (Get-Command systemctl -ErrorAction SilentlyContinue)) {
    throw 'required command not found: systemctl'
}

if (-not (Test-SystemWideUnit -UnitName $Unit)) {
    throw "unit '$Unit' not found in system-wide user unit directories (run './scripts/install/install-system.ps1' first)"
}

Write-Host "Enabling $Unit globally for all users on login..."
Invoke-Privileged @('systemctl', '--global', 'enable', $Unit)

if (-not [string]::IsNullOrWhiteSpace($LingerUser)) {
    if (-not (Get-Command loginctl -ErrorAction SilentlyContinue)) {
        throw 'required command not found: loginctl'
    }
    & id $LingerUser *> $null
    if ($LASTEXITCODE -ne 0) {
        throw "user not found: $LingerUser"
    }
    Write-Host "Enabling lingering for user $LingerUser..."
    Invoke-Privileged @('loginctl', 'enable-linger', $LingerUser)
}

$EnabledState = (& systemctl --global is-enabled $Unit 2>$null)
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($EnabledState)) { $EnabledState = 'unknown' }

Write-Host ''
Write-Host "Enabled $Unit globally."
Write-Host "  is-enabled (--global): $EnabledState"
Write-Host ''
Write-Host "Note: global enablement applies on each user's next login."
Write-Host 'Each user should ensure they have run:'
Write-Host '  gdrive-syncd init && gdrive-syncd auth'
Write-Host 'And in an already-active session, start it right away with:'
Write-Host "  systemctl --user daemon-reload && systemctl --user start $Unit"
