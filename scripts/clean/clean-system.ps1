#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Remove per-user gdrive-syncd config/data for specified or all regular users on Linux.
.DESCRIPTION
    Deletes ~/.config/gdrive-syncd and/or ~/.local/share/gdrive-syncd for a
    single user (-User) or all regular human users (-AllUsers, UID 1000..65533).
    Synced folders (e.g. ~/GoogleDrive) are never deleted.
#>
[CmdletBinding()]
param(
    [string]$User,
    [switch]$AllUsers,
    [switch]$ConfigOnly,
    [switch]$DataOnly,
    [switch]$DryRun,
    [Alias('y')]
    [switch]$Yes,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName (-User <USER> | -AllUsers) [OPTIONS]

Remove per-user gdrive-syncd configuration (~/.config/gdrive-syncd) and/or state
data (~/.local/share/gdrive-syncd) for specified or all regular users on this
machine. Synced folders (e.g. ~/GoogleDrive) are NEVER deleted.

Options:
  -User <USER>      Target a single user's config/data directories
  -AllUsers         Target all regular human users (UID 1000..65533)
  -ConfigOnly       Remove only config directories
  -DataOnly         Remove only data directories (state.db, token_cache.json)
  -DryRun           Show what would be removed without deleting anything
  -Yes, -y          Skip interactive confirmation prompt
  -Help             Show this help message and exit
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
if ((-not [string]::IsNullOrWhiteSpace($User)) -and $AllUsers) {
    throw 'specify either -User <USER> or -AllUsers, not both'
}
if ([string]::IsNullOrWhiteSpace($User) -and (-not $AllUsers)) {
    throw 'specify -User <USER> or -AllUsers (run with -Help for usage)'
}
if (-not (Get-Command getent -ErrorAction SilentlyContinue)) {
    throw 'required command not found: getent'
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

$Homes = [System.Collections.Generic.List[string]]::new()
if (-not [string]::IsNullOrWhiteSpace($User)) {
    $entry = (& getent passwd $User 2>$null)
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($entry)) {
        throw "user not found: $User"
    }
    $Homes.Add(($entry -split ':')[5])
} else {
    $seen = [System.Collections.Generic.HashSet[string]]::new()
    foreach ($line in (& getent passwd)) {
        $parts = $line -split ':'
        if ($parts.Length -ge 6) {
            [int]$uidNum = 0
            if ([int]::TryParse($parts[2], [ref]$uidNum) -and $uidNum -ge 1000 -and $uidNum -lt 65534) {
                $h = $parts[5]
                if ($seen.Add($h)) {
                    $Homes.Add($h)
                }
            }
        }
    }
}

$Targets = [System.Collections.Generic.List[string]]::new()
foreach ($homeDir in $Homes) {
    $homeClean = $homeDir.TrimEnd('/')
    if ([string]::IsNullOrEmpty($homeClean) -or (-not (Test-Path -Path $homeClean -PathType Container))) {
        continue
    }
    if (-not $DataOnly) {
        $cfg = Join-Path $homeClean '.config/gdrive-syncd'
        if ((Test-Path -Path $cfg) -and $cfg -ne '/' -and $cfg -ne $homeClean) {
            $Targets.Add($cfg)
        }
    }
    if (-not $ConfigOnly) {
        $data = Join-Path $homeClean '.local/share/gdrive-syncd'
        if ((Test-Path -Path $data) -and $data -ne '/' -and $data -ne $homeClean) {
            $Targets.Add($data)
        }
    }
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
Write-Host 'Synced folders (e.g. ~/GoogleDrive) will NOT be touched.'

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
    Invoke-Privileged @('rm', '-rf', '--', $t)
    Write-Host "Removed $t"
}

Write-Host ''
Write-Host 'Cleaned gdrive-syncd config/data successfully.'
