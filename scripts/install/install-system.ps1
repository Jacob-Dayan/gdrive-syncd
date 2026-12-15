#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Build and install gdrive-syncd system-wide on Linux.
.DESCRIPTION
    When invoked as a regular user, builds the release binary first using the
    user's toolchain and elevates via sudo/doas only for installing the binary
    and system-wide systemd user unit.
#>
[CmdletBinding()]
param(
    [string]$Prefix = '/usr/local',
    [string]$BinDir,
    [string]$SystemdDir,
    [switch]$SkipBuild,
    [switch]$NoSystemd,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName [OPTIONS]

Build and install gdrive-syncd system-wide on Linux.
When run as a regular user, builds as the current user first and elevates via
sudo/doas only for the installation step.

Options:
  -Prefix <PATH>      Installation prefix (default: /usr/local)
  -BinDir <PATH>      Override binary directory (default: <prefix>/bin)
  -SystemdDir <PATH>  Override systemd user unit dir (default: <prefix>/lib/systemd/user)
  -SkipBuild          Skip 'cargo build --release' and install existing target/release/gdrive-syncd
  -NoSystemd          Skip installing the system-wide systemd --user unit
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
        throw 'root privileges required to install into system directories (install sudo/doas or run as root)'
    }

    if ($LASTEXITCODE -ne 0) {
        throw "privileged command failed with exit code $LASTEXITCODE"
    }
}

$CleanPrefix = $Prefix.TrimEnd('/')
if ([string]::IsNullOrEmpty($CleanPrefix)) {
    $CleanPrefix = '/'
}

$TargetBinDir = if ([string]::IsNullOrWhiteSpace($BinDir)) {
    Join-Path $CleanPrefix 'bin'
} else {
    $BinDir
}

$TargetSystemdDir = if ([string]::IsNullOrWhiteSpace($SystemdDir)) {
    Join-Path $CleanPrefix 'lib/systemd/user'
} else {
    $SystemdDir
}

$RepoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$BinarySrc = Join-Path $RepoRoot 'target/release/gdrive-syncd'
$UnitSrc = Join-Path $RepoRoot 'contrib/systemd/gdrive-syncd.service'

if (-not $SkipBuild) {
    $uid = (& id -u).Trim()
    $sudoUser = $env:SUDO_USER
    if (($uid -eq '0') -and (-not [string]::IsNullOrEmpty($sudoUser)) -and ($sudoUser -ne 'root')) {
        $passwdLine = (& getent passwd $sudoUser 2>$null)
        $sudoHome = if ($passwdLine) { ($passwdLine -split ':')[5] } else { '' }
        $buildPath = if (-not [string]::IsNullOrEmpty($sudoHome)) {
            "$sudoHome/.cargo/bin`:$env:PATH"
        } else {
            $env:PATH
        }

        $origPath = $env:PATH
        try {
            $env:PATH = $buildPath
            if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
                throw "cargo not found for $sudoUser; run './scripts/install/$(Split-Path -Leaf $PSCommandPath)' without sudo or pass -SkipBuild"
            }
        } finally {
            $env:PATH = $origPath
        }

        Write-Host "Building gdrive-syncd release binary as $sudoUser..."
        Push-Location $RepoRoot
        try {
            & sudo -u $sudoUser env "PATH=$buildPath" cargo build --release
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release failed with exit code $LASTEXITCODE"
            }
        } finally {
            Pop-Location
        }
    } else {
        if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
            if ($uid -eq '0') {
                throw "cargo not found in root PATH; run './scripts/install/$(Split-Path -Leaf $PSCommandPath)' as a regular user (it will sudo only for install) or pass -SkipBuild"
            }
            throw 'required command not found: cargo'
        }
        Write-Host 'Building gdrive-syncd release binary...'
        Push-Location $RepoRoot
        try {
            & cargo build --release
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release failed with exit code $LASTEXITCODE"
            }
        } finally {
            Pop-Location
        }
    }
}

if (-not (Test-Path -Path $BinarySrc -PathType Leaf)) {
    throw "release binary not found at $BinarySrc (run without -SkipBuild)"
}
if (-not (Get-Command install -ErrorAction SilentlyContinue)) {
    throw 'required command not found: install'
}

$BinaryDst = Join-Path $TargetBinDir 'gdrive-syncd'
Write-Host "Installing binary to $BinaryDst..."
Invoke-Privileged @('install', '-Dm755', $BinarySrc, $BinaryDst)

if (-not $NoSystemd) {
    if (-not (Test-Path -Path $UnitSrc -PathType Leaf)) {
        throw "systemd unit template not found at $UnitSrc"
    }

    $ExecLine = "ExecStart=$BinaryDst daemon --journald"
    $UnitLines = Get-Content -Path $UnitSrc | ForEach-Object {
        if ($_ -like 'ExecStart=*') { $ExecLine } else { $_ }
    }

    $TmpUnit = [System.IO.Path]::GetTempFileName()
    try {
        $Utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        [System.IO.File]::WriteAllLines($TmpUnit, $UnitLines, $Utf8NoBom)

        $UnitDst = Join-Path $TargetSystemdDir 'gdrive-syncd.service'
        Write-Host "Installing system-wide systemd --user unit to $UnitDst..."
        Invoke-Privileged @('install', '-Dm644', $TmpUnit, $UnitDst)
    } finally {
        Remove-Item -Path $TmpUnit -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ''
Write-Host 'Installed gdrive-syncd system-wide.'

$PathEntries = ($env:PATH -split ':')
if ($PathEntries -notcontains $TargetBinDir) {
    Write-Host ''
    Write-Host "Note: $TargetBinDir is not currently in PATH."
}

Write-Host ''
Write-Host 'Each user can now set up their account by running:'
Write-Host '  gdrive-syncd init'
Write-Host '  gdrive-syncd auth'
if (-not $NoSystemd) {
    Write-Host '  systemctl --user daemon-reload && systemctl --user enable --now gdrive-syncd.service'
}
