<#
.SYNOPSIS
  Verifies Windows Authenticode signatures (or expected unsigned state) on Praxi-Bot binaries.

.DESCRIPTION
  Checks one or more Windows PE binaries (`*-setup.exe`, `bot-desktop.exe`, `bot.exe`,
  `uninstall.exe`) for Authenticode signature integrity, SHA-2 digest algorithm, certificate
  identity, and timestamping:

    * Default (strict mode, for future production releases):
      - `Get-AuthenticodeSignature` status MUST be `Valid` (trusted Windows certificate chain).
      - Embedded PKCS#7 Authenticode signature digest MUST be SHA-256, SHA-384, or SHA-512 (no SHA-1).
      - An RFC 3161 / Authenticode timestamp MUST be present (unless `-AllowNoTimestamp` is passed).
      - Optional `-ExpectedThumbprint` and `-ExpectedSubject` must match exactly when specified.

    * Rehearsal mode (`-AllowUntrustedRoot`, MUST also pass `-ExpectedThumbprint`):
      - Accepts a self-signed certificate whose X.509 chain fails ONLY with `UntrustedRoot` and
        whose Code Signing EKU (`1.3.6.1.5.5.7.3.3`) and validity dates are valid.
      - Still fails closed on `NotSigned`, `HashMismatch` (tampered bytes), `NotTrusted`,
        `Incompatible`, wrong thumbprint/subject, or SHA-1 / non-SHA-2 digest algorithms.

    * Unsigned release mode (`-ExpectUnsigned`):
      - Fails if ANY target binary carries an Authenticode signature (prevents an ephemeral
        rehearsal certificate from leaking onto an unsigned release tag).

  This script never executes the inspected binaries. See docs/contributing/code-signing.md.

.PARAMETER Path
  One or more Windows PE file paths to inspect.

.PARAMETER AllowUntrustedRoot
  Allow an untrusted self-signed root chain (rehearsal only). Requires `-ExpectedThumbprint`.

.PARAMETER AllowNoTimestamp
  Allow signatures without a timestamp counter-signature (used for hermetic rehearsal builds).

.PARAMETER ExpectUnsigned
  Verify that every listed binary is unsigned (`NotSigned`). Mutually exclusive with signature
  expectation switches.

.PARAMETER ExpectedThumbprint
  Required with `-AllowUntrustedRoot`; optional in strict mode. 40-character hex SHA-1 thumbprint
  that the signing certificate must match.

.PARAMETER ExpectedSubject
  Optional exact X.509 Subject string the signing certificate must match.

.EXAMPLE
  pwsh -NoProfile -File scripts/release/verify-windows-signing.ps1 `
    -Path .\Praxi-Bot_0.1.0_x64-setup.exe, .\bot-desktop.exe, .\bot.exe, .\uninstall.exe

.NOTES
  Works in Windows PowerShell 5.1 and PowerShell 7. Exit code 0 means every file passed;
  exit code 1 means verification failed; exit code 2 means invalid usage/arguments.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0, ValueFromRemainingArguments = $true)]
    [string[]]$Path,
    [switch]$AllowUntrustedRoot,
    [switch]$AllowNoTimestamp,
    [switch]$ExpectUnsigned,
    [string]$ExpectedThumbprint = '',
    [string]$ExpectedSubject = ''
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

$CodeSigningEkuOid = '1.3.6.1.5.5.7.3.3'
$AllowedDigestOids = @{
    '2.16.840.1.101.3.4.2.1' = 'SHA256'
    '2.16.840.1.101.3.4.2.2' = 'SHA384'
    '2.16.840.1.101.3.4.2.3' = 'SHA512'
}

function Stop-Usage([string]$Message) {
    [Console]::Error.WriteLine("verify-windows-signing.ps1: $Message")
    exit 2
}

if ($ExpectUnsigned) {
    if ($AllowUntrustedRoot -or $AllowNoTimestamp -or
        -not [string]::IsNullOrWhiteSpace($ExpectedThumbprint) -or
        -not [string]::IsNullOrWhiteSpace($ExpectedSubject)) {
        Stop-Usage '-ExpectUnsigned cannot be combined with -AllowUntrustedRoot, -AllowNoTimestamp, -ExpectedThumbprint, or -ExpectedSubject.'
    }
}

$normalizedThumbprint = ''
if (-not [string]::IsNullOrWhiteSpace($ExpectedThumbprint)) {
    $normalizedThumbprint = ($ExpectedThumbprint -replace '\s+', '').ToUpperInvariant()
    if ($normalizedThumbprint -notmatch '^[0-9A-F]{40}$') {
        Stop-Usage "-ExpectedThumbprint must be a 40-character hex SHA-1 thumbprint, got '$ExpectedThumbprint'."
    }
}

if ($AllowUntrustedRoot -and -not $normalizedThumbprint) {
    Stop-Usage '-AllowUntrustedRoot requires -ExpectedThumbprint so only the exact rehearsal certificate can be accepted.'
}

function Ensure-SignedCmsLoaded {
    if ([type]::GetType('System.Security.Cryptography.Pkcs.SignedCms, System.Security.Cryptography.Pkcs', $false)) {
        return
    }
    if ([type]::GetType('System.Security.Cryptography.Pkcs.SignedCms, System.Security', $false)) {
        return
    }
    foreach ($asm in @('System.Security.Cryptography.Pkcs', 'System.Security')) {
        try {
            Add-Type -AssemblyName $asm -ErrorAction Stop
            if ([type]::GetType("System.Security.Cryptography.Pkcs.SignedCms, $asm", $false)) {
                return
            }
        } catch {
            continue
        }
    }
    throw 'Could not load System.Security.Cryptography.Pkcs.SignedCms to inspect PE Authenticode digest algorithms.'
}

function Read-ExactBytes([IO.Stream]$Stream, [int]$Count) {
    $buffer = New-Object byte[] $Count
    $offset = 0
    while ($offset -lt $Count) {
        $read = $Stream.Read($buffer, $offset, $Count - $offset)
        if ($read -le 0) {
            throw "Unexpected end of file while reading PE structure ($offset/$Count bytes)."
        }
        $offset += $read
    }
    return $buffer
}

function Get-PeAuthenticodeDigestOids([string]$FilePath) {
    Ensure-SignedCmsLoaded
    $oids = New-Object System.Collections.Generic.List[string]
    $fs = [IO.File]::Open($FilePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        if ($fs.Length -lt 64) {
            throw 'File is smaller than a DOS header.'
        }
        $dos = Read-ExactBytes $fs 64
        if ($dos[0] -ne 0x4D -or $dos[1] -ne 0x5A) {
            throw 'Missing MZ header (not a Windows PE binary).'
        }
        $peOffset = [BitConverter]::ToInt32($dos, 0x3C)
        if ($peOffset -lt 64 -or ($peOffset + 24) -gt $fs.Length) {
            throw "Invalid PE header offset ($peOffset)."
        }

        $null = $fs.Seek($peOffset, [IO.SeekOrigin]::Begin)
        $peSigAndCoff = Read-ExactBytes $fs 24
        if ($peSigAndCoff[0] -ne 0x50 -or $peSigAndCoff[1] -ne 0x45 -or $peSigAndCoff[2] -ne 0 -or $peSigAndCoff[3] -ne 0) {
            throw 'Missing PE signature.'
        }
        $optSize = [BitConverter]::ToUInt16($peSigAndCoff, 20)
        if ($optSize -lt 136 -or ($fs.Position + $optSize) -gt $fs.Length) {
            throw "Invalid PE optional header size ($optSize)."
        }
        $opt = Read-ExactBytes $fs $optSize
        $magic = [BitConverter]::ToUInt16($opt, 0)
        if ($magic -eq 0x10B) {
            $numRvaOff = 92
            $secDirOff = 128
        } elseif ($magic -eq 0x20B) {
            $numRvaOff = 108
            $secDirOff = 144
        } else {
            throw ("Unsupported PE optional header magic 0x{0:X4}." -f $magic)
        }
        if ($opt.Length -lt ($secDirOff + 8)) {
            throw 'PE optional header does not contain a security data directory.'
        }
        $numRva = [BitConverter]::ToUInt32($opt, $numRvaOff)
        if ($numRva -le 4) {
            return @()
        }
        $secOffset = [int64][BitConverter]::ToUInt32($opt, $secDirOff)
        $secSize = [int64][BitConverter]::ToUInt32($opt, $secDirOff + 4)
        if ($secOffset -le 0 -or $secSize -le 0) {
            return @()
        }
        if ($secOffset -lt 0 -or ($secOffset + $secSize) -gt $fs.Length) {
            throw 'PE security directory extends past end of file.'
        }

        $cursor = $secOffset
        $end = $secOffset + $secSize
        while (($cursor + 8) -le $end) {
            $null = $fs.Seek($cursor, [IO.SeekOrigin]::Begin)
            $hdr = Read-ExactBytes $fs 8
            $dwLen = [int64][BitConverter]::ToUInt32($hdr, 0)
            $certType = [BitConverter]::ToUInt16($hdr, 6)
            if ($dwLen -lt 8 -or ($cursor + $dwLen) -gt $end) {
                throw "Malformed WIN_CERTIFICATE entry (dwLength=$dwLen)."
            }
            if ($certType -eq 2) {
                $pkcs7 = Read-ExactBytes $fs ([int]($dwLen - 8))
                $cms = New-Object System.Security.Cryptography.Pkcs.SignedCms
                $cms.Decode($pkcs7)
                foreach ($signerInfo in $cms.SignerInfos) {
                    if ($signerInfo.DigestAlgorithm -and $signerInfo.DigestAlgorithm.Value) {
                        $oids.Add($signerInfo.DigestAlgorithm.Value)
                    }
                }
            }
            $aligned = ($dwLen + 7) -band (-bnot 7)
            $cursor += $aligned
        }
    } finally {
        $fs.Dispose()
    }
    return @($oids.ToArray())
}

function Test-RehearsalCertificateChain([System.Security.Cryptography.X509Certificates.X509Certificate2]$Cert) {
    $now = [DateTime]::Now
    if ($now -lt $Cert.NotBefore -or $now -gt $Cert.NotAfter) {
        return "rehearsal certificate is outside its validity window ($($Cert.NotBefore.ToString('u')) .. $($Cert.NotAfter.ToString('u')))"
    }

    $chain = New-Object System.Security.Cryptography.X509Certificates.X509Chain
    try {
        $chain.ChainPolicy.RevocationMode = [System.Security.Cryptography.X509Certificates.X509RevocationMode]::NoCheck
        $chain.ChainPolicy.VerificationFlags = [System.Security.Cryptography.X509Certificates.X509VerificationFlags]::NoFlag
        $null = $chain.ChainPolicy.ApplicationPolicy.Add((New-Object System.Security.Cryptography.Oid $CodeSigningEkuOid))
        $null = $chain.Build($Cert)

        $disallowed = @()
        foreach ($entry in @($chain.ChainStatus)) {
            if ($entry.Status -ne [System.Security.Cryptography.X509Certificates.X509ChainStatusFlags]::NoError -and
                $entry.Status -ne [System.Security.Cryptography.X509Certificates.X509ChainStatusFlags]::UntrustedRoot) {
                $disallowed += "$($entry.Status) ($($entry.StatusInformation.Trim()))"
            }
        }
        if ($disallowed.Count -gt 0) {
            return "certificate chain has disallowed status(es): $($disallowed -join '; ')"
        }
    } finally {
        $chain.Reset()
    }
    return $null
}

$failures = New-Object System.Collections.Generic.List[string]
$checked = 0

foreach ($rawTarget in $Path) {
    if ([string]::IsNullOrWhiteSpace($rawTarget)) {
        Stop-Usage 'Empty file path passed to verify-windows-signing.ps1.'
    }
    if (-not (Test-Path -LiteralPath $rawTarget -PathType Leaf)) {
        $failures.Add("${rawTarget}: file does not exist")
        continue
    }

    $resolved = (Resolve-Path -LiteralPath $rawTarget).Path
    $leaf = Split-Path -Leaf $resolved
    $checked++

    $sig = Get-AuthenticodeSignature -LiteralPath $resolved

    if ($ExpectUnsigned) {
        if ($sig.Status -eq 'NotSigned' -and $null -eq $sig.SignerCertificate) {
            Write-Host "OK [unsigned]: $leaf"
        } else {
            $thumb = if ($sig.SignerCertificate) { $sig.SignerCertificate.Thumbprint } else { '(none)' }
            $failures.Add("${resolved}: expected unsigned, found Status=$($sig.Status) Thumbprint=$thumb")
        }
        continue
    }

    $fileErrors = New-Object System.Collections.Generic.List[string]

    if ($sig.Status -eq 'NotSigned' -or $null -eq $sig.SignerCertificate) {
        $fileErrors.Add('binary is not Authenticode-signed')
    } elseif ($sig.Status -eq 'HashMismatch') {
        $fileErrors.Add('Authenticode hash mismatch (file contents were modified or corrupted after signing)')
    } elseif (-not $AllowUntrustedRoot) {
        if ($sig.Status -ne 'Valid') {
            $fileErrors.Add("Authenticode status is '$($sig.Status)' (expected 'Valid'): $($sig.StatusMessage)")
        }
    } else {
        if ($sig.Status -notin @('Valid', 'UnknownError')) {
            $fileErrors.Add("Authenticode status '$($sig.Status)' is not acceptable in rehearsal mode: $($sig.StatusMessage)")
        } else {
            $chainErr = Test-RehearsalCertificateChain $sig.SignerCertificate
            if ($chainErr) {
                $fileErrors.Add($chainErr)
            }
        }
    }

    if ($null -ne $sig.SignerCertificate) {
        $actualThumb = $sig.SignerCertificate.Thumbprint.ToUpperInvariant()
        if ($normalizedThumbprint -and $actualThumb -ne $normalizedThumbprint) {
            $fileErrors.Add("certificate thumbprint '$actualThumb' does not match expected '$normalizedThumbprint'")
        }
        if ($ExpectedSubject -and $sig.SignerCertificate.Subject -ne $ExpectedSubject) {
            $fileErrors.Add("certificate subject '$($sig.SignerCertificate.Subject)' does not match expected '$ExpectedSubject'")
        }
        if (-not $AllowNoTimestamp -and $null -eq $sig.TimeStamperCertificate) {
            $fileErrors.Add('signature is missing an RFC 3161 / Authenticode timestamp')
        }
    }

    $digestNames = @()
    if ($null -ne $sig.SignerCertificate) {
        try {
            $oids = @(Get-PeAuthenticodeDigestOids $resolved)
            if ($oids.Count -eq 0) {
                $fileErrors.Add('could not read embedded PKCS#7 Authenticode signer digest algorithm')
            } else {
                foreach ($oid in $oids) {
                    if ($AllowedDigestOids.ContainsKey($oid)) {
                        $digestNames += $AllowedDigestOids[$oid]
                    } else {
                        $fileErrors.Add("disallowed Authenticode digest OID '$oid' (SHA-256 or stronger is required)")
                    }
                }
            }
        } catch {
            $fileErrors.Add("failed to inspect PE Authenticode digest: $($_.Exception.Message)")
        }
    }

    if ($fileErrors.Count -gt 0) {
        $failures.Add("${resolved}: $($fileErrors -join '; ')")
    } else {
        $modeTag = if ($AllowUntrustedRoot) { 'rehearsal' } else { 'strict' }
        $tsTag = if ($sig.TimeStamperCertificate) { 'timestamped' } else { 'no-timestamp' }
        $digestSummary = ($digestNames | Select-Object -Unique) -join ','
        Write-Host "OK [$modeTag, $digestSummary, $tsTag]: $leaf (thumbprint=$($sig.SignerCertificate.Thumbprint))"
    }
}

if ($failures.Count -gt 0) {
    foreach ($failure in $failures) {
        [Console]::Error.WriteLine("FAIL: $failure")
    }
    exit 1
}

Write-Host "Verified $checked file(s) successfully."
exit 0
