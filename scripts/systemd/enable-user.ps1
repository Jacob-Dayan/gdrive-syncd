#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Enable gdrive-syncd for the current Linux user via systemd --user.
.DESCRIPTION
    Reloads the user systemd daemon, verifies the unit exists and configuration
    is initialized, enables the unit to start on user login (and immediately
    unless -NoStart is passed), and optionally enables lingering.
#>
[CmdletBinding()]
param(
    [string]$Unit = 'gdrive-syncd.service',
    [switch]$NoStart,
    [switch]$Linger,
    [switch]$SkipChecks,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$DefaultUnit = 'gdrive-syncd.service'

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName [OPTIONS]

Enable gdrive-syncd for the current user via 'systemctl --user' so it starts
automatically on user login (and immediately unless -NoStart is set).

Options:
  -Unit <NAME>     systemd user unit name (default: $DefaultUnit)
  -NoStart         Enable for future logins without starting immediately
  -Linger          Also enable user lingering (runs at boot and after logout)
  -SkipChecks      Skip config.toml / token_cache.json pre-flight checks
  -Help            Show this help message and exit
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

if ([string]::IsNullOrWhiteSpace($Unit)) {
    throw '-Unit must not be empty'
}
if (-not (Get-Command systemctl -ErrorAction SilentlyContinue)) {
    throw 'required command not found: systemctl'
}

if ((-not $SkipChecks) -and ($Unit -eq $DefaultUnit)) {
    $ConfigHome = if (-not [string]::IsNullOrEmpty($env:XDG_CONFIG_HOME)) {
        $env:XDG_CONFIG_HOME
    } else {
        Join-Path $HOME '.config'
    }
    $DataHome = if (-not [string]::IsNullOrEmpty($env:XDG_DATA_HOME)) {
        $env:XDG_DATA_HOME
    } else {
        Join-Path $HOME '.local/share'
    }

    $ConfigFile = Join-Path $ConfigHome 'gdrive-syncd/config.toml'
    $TokenFile = Join-Path $DataHome 'gdrive-syncd/token_cache.json'

    if (-not (Test-Path -Path $ConfigFile -PathType Leaf)) {
        throw "config file not found at $ConfigFile (run 'gdrive-syncd init' first, or pass -SkipChecks)"
    }

    $hasCustomTokenPath = Select-String -Path $ConfigFile -Pattern '^\s*token_cache_path\s*=' -Quiet
    if ((-not $hasCustomTokenPath) -and (-not (Test-Path -Path $TokenFile -PathType Leaf))) {
        throw "OAuth token cache not found at $TokenFile (run 'gdrive-syncd auth' first, or pass -SkipChecks)"
    }
}

& systemctl --user daemon-reload *> $null
if ($LASTEXITCODE -ne 0) {
    throw 'systemctl --user daemon-reload failed; is your user systemd session running?'
}

& systemctl --user cat $Unit *> $null
if ($LASTEXITCODE -ne 0) {
    throw "unit '$Unit' not found in user systemd search path (run './scripts/install/install-user.ps1' or './scripts/install/install-system.ps1' first)"
}

if ($NoStart) {
    Write-Host "Enabling $Unit for future logins..."
    & systemctl --user enable $Unit
} else {
    Write-Host "Enabling and starting $Unit..."
    & systemctl --user enable --now $Unit
}
if ($LASTEXITCODE -ne 0) {
    throw "systemctl --user enable failed with exit code $LASTEXITCODE"
}

if ($Linger) {
    if (-not (Get-Command loginctl -ErrorAction SilentlyContinue)) {
        throw 'required command not found: loginctl'
    }
    $TargetUser = if (-not [string]::IsNullOrEmpty($env:USER)) {
        $env:USER
    } else {
        (& id -un).Trim()
    }
    Write-Host "Enabling lingering for user $TargetUser..."
    & loginctl enable-linger $TargetUser *> $null
    if ($LASTEXITCODE -ne 0) {
        Invoke-Privileged @('loginctl', 'enable-linger', $TargetUser)
    }
}

$EnabledState = (& systemctl --user is-enabled $Unit 2>$null)
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($EnabledState)) { $EnabledState = 'unknown' }
$ActiveState = (& systemctl --user is-active $Unit 2>$null)
if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($ActiveState)) { $ActiveState = 'inactive' }

Write-Host ''
Write-Host "Enabled $Unit."
Write-Host "  is-enabled: $EnabledState"
Write-Host "  is-active:  $ActiveState"
if (-not $Linger) {
    Write-Host ''
    Write-Host 'Tip: to keep syncing when logged out, re-run with -Linger (or run: sudo loginctl enable-linger "$USER").'
}
Write-Host ''
Write-Host 'View logs with:'
Write-Host "  journalctl --user -u $Unit -f"
