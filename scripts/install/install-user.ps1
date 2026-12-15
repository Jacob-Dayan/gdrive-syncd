#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Build and install gdrive-syncd for the current Linux user.
.DESCRIPTION
    Compiles the release binary (unless -SkipBuild is set), installs it to the
    user's binary directory, and installs the systemd --user service unit.
#>
[CmdletBinding()]
param(
    [string]$BinDir,
    [string]$SystemdDir,
    [switch]$SkipBuild,
    [switch]$NoSystemd,
    [switch]$Enable,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Expand-HomePath {
    param([Parameter(Mandatory)][string]$PathValue)
    if ($PathValue -eq '~') {
        return $HOME
    }
    if ($PathValue.StartsWith('~/')) {
        return Join-Path $HOME $PathValue.Substring(2)
    }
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

if ($Help) {
    $scriptName = Split-Path -Leaf $PSCommandPath
    @"
Usage: ./$scriptName [OPTIONS]

Build and install gdrive-syncd for the current user.

Options:
  -BinDir <PATH>      Target directory for binary (default: $DefaultBinDir)
  -SystemdDir <PATH>  Target directory for user unit (default: $DefaultSystemdDir)
  -SkipBuild          Skip 'cargo build --release' and install existing target/release/gdrive-syncd
  -NoSystemd          Skip installing the systemd --user service unit
  -Enable             Run 'systemctl --user enable --now gdrive-syncd.service' after install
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

$TargetBinDir = if ([string]::IsNullOrWhiteSpace($BinDir)) {
    $DefaultBinDir
} else {
    Expand-HomePath $BinDir
}

$TargetSystemdDir = if ([string]::IsNullOrWhiteSpace($SystemdDir)) {
    $DefaultSystemdDir
} else {
    Expand-HomePath $SystemdDir
}

$RepoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$BinarySrc = Join-Path $RepoRoot 'target/release/gdrive-syncd'
$UnitSrc = Join-Path $RepoRoot 'contrib/systemd/gdrive-syncd.service'

if (-not $SkipBuild) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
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

if (-not (Test-Path -Path $BinarySrc -PathType Leaf)) {
    throw "release binary not found at $BinarySrc (run without -SkipBuild)"
}
if (-not (Get-Command install -ErrorAction SilentlyContinue)) {
    throw 'required command not found: install'
}

$BinaryDst = Join-Path $TargetBinDir 'gdrive-syncd'
Write-Host "Installing binary to $BinaryDst..."
& install -Dm755 $BinarySrc $BinaryDst
if ($LASTEXITCODE -ne 0) {
    throw "install binary failed with exit code $LASTEXITCODE"
}

if (-not $NoSystemd) {
    if (-not (Test-Path -Path $UnitSrc -PathType Leaf)) {
        throw "systemd unit template not found at $UnitSrc"
    }

    $DefaultHomeBin = Join-Path $HOME '.local/bin'
    $ExecLine = if ($TargetBinDir -eq $DefaultHomeBin) {
        'ExecStart=%h/.local/bin/gdrive-syncd daemon --journald'
    } else {
        "ExecStart=$BinaryDst daemon --journald"
    }

    $UnitLines = Get-Content -Path $UnitSrc | ForEach-Object {
        if ($_ -like 'ExecStart=*') { $ExecLine } else { $_ }
    }

    $TmpUnit = [System.IO.Path]::GetTempFileName()
    try {
        $Utf8NoBom = [System.Text.UTF8Encoding]::new($false)
        [System.IO.File]::WriteAllLines($TmpUnit, $UnitLines, $Utf8NoBom)

        $UnitDst = Join-Path $TargetSystemdDir 'gdrive-syncd.service'
        Write-Host "Installing systemd --user unit to $UnitDst..."
        & install -Dm644 $TmpUnit $UnitDst
        if ($LASTEXITCODE -ne 0) {
            throw "install systemd unit failed with exit code $LASTEXITCODE"
        }
    } finally {
        Remove-Item -Path $TmpUnit -Force -ErrorAction SilentlyContinue
    }

    if (Get-Command systemctl -ErrorAction SilentlyContinue) {
        & systemctl --user daemon-reload *> $null
        if ($LASTEXITCODE -eq 0) {
            if ($Enable) {
                & systemctl --user enable --now gdrive-syncd.service
                if ($LASTEXITCODE -ne 0) {
                    throw "systemctl --user enable failed with exit code $LASTEXITCODE"
                }
            }
        } elseif ($Enable) {
            throw 'systemctl --user daemon-reload failed; is your user systemd session running?'
        } else {
            Write-Host 'Note: skipped systemctl --user daemon-reload (user session not active).'
        }
    }
}

Write-Host ''
Write-Host 'Installed gdrive-syncd successfully.'

$PathEntries = ($env:PATH -split ':')
if ($PathEntries -notcontains $TargetBinDir) {
    Write-Host ''
    Write-Host "Warning: $TargetBinDir is not in your PATH."
    Write-Host 'Add it in PowerShell ($PROFILE):'
    Write-Host "  `$env:PATH = `"$TargetBinDir`:`$env:PATH`""
}

$ConfigFile = Join-Path $ConfigHome 'gdrive-syncd/config.toml'
Write-Host ''
Write-Host 'Next step:'
if (-not (Test-Path -Path $ConfigFile -PathType Leaf)) {
    Write-Host "  $BinaryDst init"
} elseif ((-not $NoSystemd) -and (-not $Enable)) {
    Write-Host '  systemctl --user enable --now gdrive-syncd.service'
} else {
    Write-Host "  $BinaryDst status"
}
