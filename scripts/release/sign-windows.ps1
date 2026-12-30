<#
.SYNOPSIS
  Provider-neutral per-file Windows Authenticode signing hook (rehearsal-only in PR 1).

.DESCRIPTION
  Signs one or more Windows PE files (.exe, .dll, or NSIS temporary uninstaller files) using the
  Windows SDK signtool.exe. Currently supports ONLY `-Mode rehearsal` with an ephemeral
  self-signed certificate stored in Cert:\CurrentUser\My; `-Mode release` and `-Mode off` fail
  closed on purpose.

  This hook does NOT assume synchronous per-file signing for future production releases. When a
  signing provider is chosen later, a synchronous provider may wire into a runtime `signCommand`,
  whereas an asynchronous batch provider (such as SignPath) should sign in dedicated workflow
  stages outside Tauri's per-file `signCommand` callback. Before any real signing credential is
  introduced, signing must move to a dedicated tag-only job behind a protected GitHub Environment.
  See docs/contributing/code-signing.md.

.PARAMETER Path
  One or more file paths to sign (accepts Tauri's `%1` positional argument).

.PARAMETER Mode
  Signing mode (`rehearsal`, `release`, or `off`). Defaults to `$env:PRAXI_CODESIGN_MODE` or `off`.
  Only `rehearsal` is active; `release` and `off` fail closed.

.PARAMETER CertThumbprint
  40-character hex SHA-1 thumbprint of the rehearsal certificate in `Cert:\CurrentUser\$CertStore`.
  Defaults to `$env:PRAXI_REHEARSAL_CERT_THUMBPRINT`.

.PARAMETER CertStore
  CurrentUser certificate store name containing the rehearsal certificate. Default: `My`.

.PARAMETER DigestAlgorithm
  File digest algorithm passed to signtool (`/fd` and `/td`). Allowed: `SHA256`, `SHA384`,
  `SHA512`. Default: `SHA256`.

.PARAMETER TimestampUrl
  Optional RFC 3161 timestamp server URL (`/tr`). Left empty in rehearsal so PR and weekly runs
  stay hermetic and do not depend on an external TSA.

.PARAMETER SignToolPath
  Optional explicit path to `signtool.exe`. When omitted, searches PATH and Windows 10/11 Kits.

.PARAMETER LogPath
  Optional file path where each signed file path is appended (`<mode><TAB><path>`). Defaults to
  `$env:PRAXI_CODESIGN_LOG`.

.EXAMPLE
  pwsh -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/release/sign-windows.ps1 `
    -Mode rehearsal .\target\release\bot-desktop.exe

.NOTES
  Works in Windows PowerShell 5.1 and PowerShell 7. Exit code 0 means every file was signed;
  exit code 1 means signing was refused or failed; exit code 2 means invalid arguments.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0, ValueFromRemainingArguments = $true)]
    [string[]]$Path,
    [string]$Mode = $(if ($env:PRAXI_CODESIGN_MODE) { $env:PRAXI_CODESIGN_MODE } else { 'off' }),
    [string]$CertThumbprint = $env:PRAXI_REHEARSAL_CERT_THUMBPRINT,
    [string]$CertStore = 'My',
    [string]$DigestAlgorithm = 'SHA256',
    [string]$TimestampUrl = '',
    [string]$SignToolPath = '',
    [string]$LogPath = $env:PRAXI_CODESIGN_LOG
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

function Stop-Codesign([string]$Message, [int]$Code = 1) {
    [Console]::Error.WriteLine("sign-windows.ps1: $Message")
    exit $Code
}

function Resolve-SignTool([string]$ExplicitPath) {
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            Stop-Codesign "Specified SignToolPath does not exist: '$ExplicitPath'." 1
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).Path
    }

    $onPath = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if ($onPath) {
        return $onPath.Source
    }

    $kitsRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    if (Test-Path -LiteralPath $kitsRoot -PathType Container) {
        foreach ($arch in @('x64', 'x86')) {
            $candidates = @(
                Get-ChildItem -LiteralPath $kitsRoot -Directory -ErrorAction SilentlyContinue |
                    Where-Object { $_.Name -match '^\d+\.\d+\.\d+\.\d+$' } |
                    Sort-Object { [version]$_.Name } -Descending |
                    ForEach-Object { Join-Path $_.FullName "$arch\signtool.exe" } |
                    Where-Object { Test-Path -LiteralPath $_ -PathType Leaf }
            )
            if ($candidates.Count -gt 0) {
                return $candidates[0]
            }
        }
    }

    $ack = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\App Certification Kit\signtool.exe'
    if (Test-Path -LiteralPath $ack -PathType Leaf) {
        return $ack
    }

    Stop-Codesign 'signtool.exe was not found on PATH or under Windows Kits 10. Install the Windows SDK Signing Tools or pass -SignToolPath.' 1
}

$normalizedMode = ([string]$Mode).Trim().ToLowerInvariant()
switch ($normalizedMode) {
    'rehearsal' { }
    'release' {
        Stop-Codesign (
            'Production Windows code signing (-Mode release) is not configured yet. ' +
            'Do not assume synchronous per-file signCommand signing before a provider is chosen; ' +
            'wire the chosen provider in a dedicated tag-only job behind a protected environment ' +
            '(docs/contributing/code-signing.md).'
        ) 1
    }
    'off' {
        Stop-Codesign (
            'Windows code signing is disabled (-Mode off). Refusing to sign without an active ' +
            'signing mode; omit signCommand for unsigned builds (docs/contributing/code-signing.md).'
        ) 1
    }
    default {
        Stop-Codesign "Unsupported -Mode '$Mode'. Expected 'rehearsal' (or 'release' once a provider is configured)." 2
    }
}

$digest = ([string]$DigestAlgorithm).Trim().ToUpperInvariant()
if ($digest -notin @('SHA256', 'SHA384', 'SHA512')) {
    Stop-Codesign "Unsupported -DigestAlgorithm '$DigestAlgorithm'. Allowed values: SHA256, SHA384, SHA512." 2
}

$thumb = (([string]$CertThumbprint) -replace '\s+', '').ToUpperInvariant()
if ($thumb -notmatch '^[0-9A-F]{40}$') {
    Stop-Codesign (
        'Rehearsal signing requires a 40-character hex -CertThumbprint ' +
        '(or PRAXI_REHEARSAL_CERT_THUMBPRINT) pointing to an ephemeral CurrentUser certificate.'
    ) 1
}

if ([string]::IsNullOrWhiteSpace($CertStore) -or $CertStore -notmatch '^[A-Za-z0-9_.-]+$') {
    Stop-Codesign "Invalid -CertStore '$CertStore'." 2
}

$timestamp = ([string]$TimestampUrl).Trim()
if ($timestamp -and $timestamp -notmatch '^https?://\S+$') {
    Stop-Codesign "Invalid -TimestampUrl '$TimestampUrl'. Expected an http:// or https:// URL." 2
}

$signTool = Resolve-SignTool $SignToolPath
$utf8NoBom = New-Object System.Text.UTF8Encoding $false

foreach ($rawTarget in $Path) {
    if ([string]::IsNullOrWhiteSpace($rawTarget)) {
        Stop-Codesign 'Empty file path passed to sign-windows.ps1.' 2
    }
    $candidate = $rawTarget
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        $unquoted = $rawTarget.Trim('"')
        if ($unquoted -ne $rawTarget -and (Test-Path -LiteralPath $unquoted -PathType Leaf)) {
            $candidate = $unquoted
        } else {
            Stop-Codesign "File to sign does not exist: '$rawTarget'." 1
        }
    }

    $item = Get-Item -LiteralPath $candidate
    if ($item.Length -le 0) {
        Stop-Codesign "File to sign is empty: '$($item.FullName)'." 1
    }
    $resolved = $item.FullName

    $signArgs = @('sign', '/sha1', $thumb, '/s', $CertStore, '/fd', $digest)
    if ($timestamp) {
        $signArgs += @('/tr', $timestamp, '/td', $digest)
    }
    $signArgs += $resolved

    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $signTool @signArgs 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }

    foreach ($line in @($output)) {
        if ($null -ne $line) {
            Write-Host ([string]$line)
        }
    }
    if ($exitCode -ne 0) {
        Stop-Codesign "signtool failed with exit code $exitCode while signing '$resolved'." 1
    }

    if (-not [string]::IsNullOrWhiteSpace($LogPath)) {
        $logDir = Split-Path -Parent $LogPath
        if ($logDir -and -not (Test-Path -LiteralPath $logDir -PathType Container)) {
            New-Item -ItemType Directory -Force -Path $logDir | Out-Null
        }
        [IO.File]::AppendAllText($LogPath, "$normalizedMode`t$resolved`n", $utf8NoBom)
    }
}

exit 0
