# Install a formal open-compute `ocd` release into PATH on Windows x64.
#
# Authority: GitHub Releases for elliothux/open-compute (immutable assets).
# open-compute.dev may link humans to the same assets; this script downloads
# release.json, SHA256SUMS, and the target executable directly from GitHub
# Releases (or an injectable mirror base). It never creates config, data dirs,
# tokens, or OS services -- use `ocd setup` after install.
#
# Usage (per-user under %LOCALAPPDATA%\OpenCompute\bin):
#   powershell -ExecutionPolicy Bypass -File scripts\install.ps1
#
# System-wide alternative (elevated Administrator required):
#   powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -System
#
# Dry review:
#   powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -Tag v1.2.3 -DryRun
#
# Environment (optional):
#   OPEN_COMPUTE_RELEASE_TAG            exact tag (vX.Y.Z); default = latest stable
#   OPEN_COMPUTE_INSTALL_PREFIX         override install prefix (binary in <prefix>\bin\ocd.exe)
#   OPEN_COMPUTE_RELEASE_DOWNLOAD_BASE  default
#     https://github.com/elliothux/open-compute/releases/download
#   OPEN_COMPUTE_GITHUB_API_BASE        default https://api.github.com
#   OPEN_COMPUTE_INSTALL_DEST           override exact binary destination path
[CmdletBinding()]
param(
    [switch]$System,
    [switch]$DryRun,
    [string]$Tag = "",
    [string]$Version = "",
    [string]$Channel = "stable",
    [string]$InstallPrefix = "",
    [string]$InstallDest = "",
    [string]$DownloadBase = "",
    [string]$ApiBase = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$script:Repo = "elliothux/open-compute"
$script:MaxMetadataBytes = 1048576
$script:MaxBinaryBytes = 536870912

function Fail([string]$Message) {
    throw [System.InvalidOperationException]::new($Message)
}

function Write-Info([string]$Message) {
    [Console]::Error.WriteLine("install.ps1: $Message")
}

function Sanitize-Source([string]$Value) {
    if ([string]::IsNullOrWhiteSpace($Value)) {
        return ""
    }
    try {
        $uri = [System.Uri]$Value
        if ($uri.IsFile) {
            return $uri.AbsoluteUri
        }
        $builder = [System.UriBuilder]::new($uri)
        $builder.UserName = ""
        $builder.Password = ""
        $builder.Query = ""
        $builder.Fragment = ""
        return $builder.Uri.AbsoluteUri.TrimEnd("/")
    } catch {
        return "<invalid-source>"
    }
}

function Test-IsElevated {
    $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [System.Security.Principal.WindowsPrincipal]::new($identity)
    return $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-HostTarget {
    if ([System.Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
        Fail "unsupported operating system (install.ps1 supports Windows x64 only)"
    }
    $arch = ""
    if (-not [string]::IsNullOrEmpty($env:PROCESSOR_ARCHITEW6432)) {
        $arch = $env:PROCESSOR_ARCHITEW6432
    } elseif (-not [string]::IsNullOrEmpty($env:PROCESSOR_ARCHITECTURE)) {
        $arch = $env:PROCESSOR_ARCHITECTURE
    }
    switch ($arch.ToUpperInvariant()) {
        "AMD64" { return "windows-x64" }
        "X64" { return "windows-x64" }
        default { Fail "unsupported Windows CPU '$arch' (official releases: windows-x64 only)" }
    }
}

function Test-StableTag([string]$Value) {
    return $Value -cmatch '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
}

function Parse-StableSemVer([string]$Value) {
    if ($Value -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$') {
        Fail "version is not a stable SemVer X.Y.Z: $Value"
    }
    return [uint64[]]@([uint64]$Matches[1], [uint64]$Matches[2], [uint64]$Matches[3])
}

function Compare-StableSemVer([string]$Left, [string]$Right) {
    $a = Parse-StableSemVer $Left
    $b = Parse-StableSemVer $Right
    for ($i = 0; $i -lt 3; $i++) {
        if ($a[$i] -lt $b[$i]) { return -1 }
        if ($a[$i] -gt $b[$i]) { return 1 }
    }
    return 0
}

function Assert-SafeAbsolutePath([string]$PathValue, [string]$Label) {
    if ([string]::IsNullOrWhiteSpace($PathValue)) {
        Fail "$Label path is empty"
    }
    if ($PathValue -match '[\r\n\0]') {
        Fail "$Label path contains control characters"
    }
    if ($PathValue.StartsWith('\\.\') -or $PathValue.StartsWith('\\?\')) {
        Fail "$Label path must not use a Windows device namespace"
    }
    if ($PathValue -notmatch '^[A-Za-z]:[\\/]') {
        Fail "$Label path must be an absolute drive-letter path"
    }
    $afterDrive = $PathValue.Substring(2)
    if ($afterDrive.Contains(':')) {
        Fail "$Label path must not contain alternate data streams"
    }
    $segments = $afterDrive -split '[\\/]'
    foreach ($segment in $segments) {
        if ($segment -eq '..') {
            Fail "$Label path must not contain parent traversal segments"
        }
    }
    $full = [System.IO.Path]::GetFullPath($PathValue)
    $root = [System.IO.Path]::GetPathRoot($full)
    if ([string]::Equals($full, $root, [System.StringComparison]::OrdinalIgnoreCase)) {
        Fail "$Label path must not be a filesystem root"
    }
    return $full
}

function Assert-NoReparsePoint([string]$PathValue, [string]$Label) {
    $current = [System.IO.Path]::GetFullPath($PathValue)
    $root = [System.IO.Path]::GetPathRoot($current)
    while ($true) {
        if ([System.IO.File]::Exists($current) -or [System.IO.Directory]::Exists($current)) {
            $attrs = [System.IO.File]::GetAttributes($current)
            if (($attrs -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                Fail "refusing reparse point or symlink at $Label path: $current"
            }
        }
        if ([string]::Equals($current, $root, [System.StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $parent = [System.IO.Path]::GetDirectoryName($current)
        if ([string]::IsNullOrEmpty($parent) -or [string]::Equals($parent, $current, [System.StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $current = $parent
    }
}

function Assert-ValidUri([string]$RawUri, [string]$Label) {
    try {
        $uri = [System.Uri]$RawUri
    } catch {
        Fail "$Label is not a valid URI"
    }
    if (-not $uri.IsAbsoluteUri) {
        Fail "$Label must be an absolute URI"
    }
    if ($uri.Scheme -notin @("https", "file")) {
        Fail "$Label scheme must be https or file"
    }
    if ($uri.Scheme -eq "https" -and (-not [string]::IsNullOrEmpty($uri.UserInfo))) {
        Fail "$Label must not embed credentials"
    }
    return $uri
}

function Get-UrlBytes([string]$Url, [string]$DestinationPath, [long]$MaxBytes, [int]$TimeoutSeconds) {
    $uri = Assert-ValidUri $Url "release URL"
    if ($uri.IsFile) {
        $localPath = $uri.LocalPath
        if (-not [System.IO.File]::Exists($localPath)) {
            Fail "local release asset not found: $(Sanitize-Source $Url)"
        }
        $fileAttrs = [System.IO.File]::GetAttributes($localPath)
        if (($fileAttrs -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            Fail "refusing reparse point asset source"
        }
        $info = [System.IO.FileInfo]::new($localPath)
        if ($info.Length -gt $MaxBytes) {
            Fail "release asset exceeds maximum allowed size"
        }
        [System.IO.File]::Copy($localPath, $DestinationPath, $true)
        return
    }

    try {
        [System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor [System.Net.SecurityProtocolType]::Tls12
    } catch {
        # Best effort when running on newer .NET runtimes that manage TLS automatically.
    }
    $request = [System.Net.HttpWebRequest]::Create($uri)
    $request.Method = "GET"
    $request.Timeout = $TimeoutSeconds * 1000
    $request.ReadWriteTimeout = $TimeoutSeconds * 1000
    $request.UserAgent = "open-compute-install"
    $request.AllowAutoRedirect = $true
    $request.MaximumAutomaticRedirections = 5
    $response = $null
    $responseStream = $null
    $outStream = $null
    try {
        $response = $request.GetResponse()
        if ($response.ContentLength -gt $MaxBytes) {
            Fail "release asset exceeds maximum allowed size"
        }
        $responseStream = $response.GetResponseStream()
        $outStream = [System.IO.File]::Create($DestinationPath)
        $buffer = New-Object byte[] 65536
        [long]$total = 0
        while ($true) {
            $read = $responseStream.Read($buffer, 0, $buffer.Length)
            if ($read -le 0) { break }
            $total += $read
            if ($total -gt $MaxBytes) {
                Fail "release asset exceeds maximum allowed size"
            }
            $outStream.Write($buffer, 0, $read)
        }
    } finally {
        if ($null -ne $outStream) { $outStream.Dispose() }
        if ($null -ne $responseStream) { $responseStream.Dispose() }
        if ($null -ne $response) { $response.Dispose() }
    }
}

function Get-Sha256Hex([string]$PathValue) {
    $stream = [System.IO.File]::OpenRead($PathValue)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hash = $sha.ComputeHash($stream)
        return ([System.BitConverter]::ToString($hash)).Replace("-", "").ToLowerInvariant()
    } finally {
        $sha.Dispose()
        $stream.Dispose()
    }
}

function Get-ChecksumEntry([string]$SumsPath, [string]$AssetName) {
    $found = $null
    $lines = [System.IO.File]::ReadAllLines($SumsPath)
    foreach ($line in $lines) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        if ($line -match '^([A-Fa-f0-9]{64})  (\S+)$') {
            $hex = $Matches[1].ToLowerInvariant()
            $name = $Matches[2]
            if ([string]::Equals($name, $AssetName, [System.StringComparison]::Ordinal)) {
                if ($null -ne $found) {
                    Fail "SHA256SUMS contains duplicate entries for $AssetName"
                }
                $found = $hex
            }
        } else {
            Fail "SHA256SUMS contains an invalid line"
        }
    }
    if ($null -eq $found) {
        Fail "SHA256SUMS missing $AssetName"
    }
    return $found
}

function Assert-PeX64([string]$PathValue) {
    $info = [System.IO.FileInfo]::new($PathValue)
    if ($info.Length -lt 64) {
        Fail "downloaded executable is too small to be a valid PE x64 binary"
    }
    $stream = [System.IO.File]::OpenRead($PathValue)
    try {
        $dos = New-Object byte[] 64
        if ($stream.Read($dos, 0, 64) -ne 64) {
            Fail "failed to read PE DOS header"
        }
        if ($dos[0] -ne 0x4D -or $dos[1] -ne 0x5A) {
            Fail "downloaded executable is not a PE binary (missing MZ signature)"
        }
        $peOffset = [System.BitConverter]::ToUInt32($dos, 0x3C)
        if ($peOffset -lt 64 -or ([long]$peOffset + 26) -gt $info.Length) {
            Fail "downloaded executable has an invalid PE header offset"
        }
        $stream.Seek([long]$peOffset, [System.IO.SeekOrigin]::Begin) | Out-Null
        $header = New-Object byte[] 26
        if ($stream.Read($header, 0, 26) -ne 26) {
            Fail "failed to read PE COFF header"
        }
        if ($header[0] -ne 0x50 -or $header[1] -ne 0x45 -or $header[2] -ne 0x00 -or $header[3] -ne 0x00) {
            Fail "downloaded executable has an invalid PE signature"
        }
        $machine = [System.BitConverter]::ToUInt16($header, 4)
        if ($machine -ne 0x8664) {
            Fail "downloaded executable architecture is not x64 (COFF machine 0x$($machine.ToString('x4')))"
        }
        $optSize = [System.BitConverter]::ToUInt16($header, 20)
        if ($optSize -lt 2) {
            Fail "downloaded executable is missing PE optional header"
        }
        $optMagic = [System.BitConverter]::ToUInt16($header, 24)
        if ($optMagic -ne 0x020B) {
            Fail "downloaded executable is not PE32+ (magic 0x$($optMagic.ToString('x4')))"
        }
    } finally {
        $stream.Dispose()
    }
}

function Read-ExistingReceipt([string]$ReceiptPath) {
    if (-not [System.IO.File]::Exists($ReceiptPath)) {
        return $null
    }
    Assert-NoReparsePoint $ReceiptPath "receipt"
    $info = [System.IO.FileInfo]::new($ReceiptPath)
    if ($info.Length -gt 16384) {
        Fail "existing install receipt exceeds the size bound"
    }
    $raw = [System.IO.File]::ReadAllText($ReceiptPath, [System.Text.UTF8Encoding]::new($false))
    try {
        return ($raw | ConvertFrom-Json)
    } catch {
        Fail "existing install receipt JSON is corrupt or invalid"
    }
}

function Assert-DestinationAllowed([string]$DestPath, [string]$ReceiptPath) {
    Assert-NoReparsePoint $DestPath "destination"
    if ([System.IO.Directory]::Exists($DestPath)) {
        Fail "refusing to overwrite directory at $DestPath"
    }
    $receipt = Read-ExistingReceipt $ReceiptPath
    if (-not [System.IO.File]::Exists($DestPath)) {
        if ($null -ne $receipt) {
            $method = [string]$receipt.method
            if ($method -notin @("install.ps1", "manual")) {
                Fail "refusing to modify package-manager-owned install (receipt method=$method)"
            }
            $receiptBin = [string]$receipt.binary_path
            if (-not [string]::IsNullOrEmpty($receiptBin) -and (-not [string]::Equals($receiptBin, $DestPath, [System.StringComparison]::OrdinalIgnoreCase))) {
                Fail "existing receipt owns a different binary path ($receiptBin)"
            }
        }
        return $receipt
    }
    if ($null -eq $receipt) {
        Fail "refusing to overwrite existing $DestPath without a matching install receipt; remove it or set OPEN_COMPUTE_INSTALL_DEST"
    }
    $method = [string]$receipt.method
    if ($method -notin @("install.ps1", "manual")) {
        Fail "refusing to overwrite package-manager-owned install (receipt method=$method)"
    }
    $receiptBin = [string]$receipt.binary_path
    if (-not [string]::IsNullOrEmpty($receiptBin) -and (-not [string]::Equals($receiptBin, $DestPath, [System.StringComparison]::OrdinalIgnoreCase))) {
        Fail "existing receipt owns a different binary path ($receiptBin)"
    }
    return $receipt
}

function Test-DirectoryWritable([string]$DirectoryPath, [string]$Label) {
    if (-not [System.IO.Directory]::Exists($DirectoryPath)) {
        New-Item -ItemType Directory -Path $DirectoryPath -Force | Out-Null
    }
    Assert-NoReparsePoint $DirectoryPath $Label
    $probe = [System.IO.Path]::Combine($DirectoryPath, ".open-compute-install-write.$PID.$([System.Guid]::NewGuid().ToString('N'))")
    try {
        [System.IO.File]::WriteAllBytes($probe, [byte[]]@())
    } catch {
        Fail "cannot write $Label directory: $DirectoryPath"
    } finally {
        if ([System.IO.File]::Exists($probe)) {
            [System.IO.File]::Delete($probe)
        }
    }
}

function Ensure-Directory([string]$DirectoryPath, [string]$Label) {
    if (-not [System.IO.Directory]::Exists($DirectoryPath)) {
        try {
            New-Item -ItemType Directory -Path $DirectoryPath -Force | Out-Null
        } catch {
            Fail "cannot write $Label directory: $DirectoryPath"
        }
    }
    Assert-NoReparsePoint $DirectoryPath $Label
}

function Resolve-ReleaseTag([string]$ExplicitTag, [string]$ExplicitVersion, [string]$SelectedChannel, [string]$ResolvedApiBase, [string]$TempDir) {
    if ($SelectedChannel -ne "stable") {
        Fail "unsupported channel '$SelectedChannel' (official releases support 'stable' only)"
    }
    if (-not [string]::IsNullOrEmpty($ExplicitTag) -and -not [string]::IsNullOrEmpty($ExplicitVersion)) {
        Fail "specify at most one of -Tag or -Version"
    }
    if (-not [string]::IsNullOrEmpty($ExplicitTag)) {
        return $ExplicitTag
    }
    if (-not [string]::IsNullOrEmpty($ExplicitVersion)) {
        if ($ExplicitVersion.StartsWith("v")) {
            return $ExplicitVersion
        }
        return "v$ExplicitVersion"
    }
    $envTag = $env:OPEN_COMPUTE_RELEASE_TAG
    if (-not [string]::IsNullOrEmpty($envTag)) {
        return $envTag
    }
    $latestPath = [System.IO.Path]::Combine($TempDir, "latest.json")
    $apiUrl = "$($ResolvedApiBase.TrimEnd('/'))/repos/$($script:Repo)/releases/latest"
    try {
        Get-UrlBytes $apiUrl $latestPath $script:MaxMetadataBytes 30
    } catch {
        Fail "failed to resolve latest release from GitHub API"
    }
    $body = [System.IO.File]::ReadAllText($latestPath, [System.Text.UTF8Encoding]::new($false))
    $parsed = $body | ConvertFrom-Json
    if ($parsed.draft -eq $true -or $parsed.prerelease -eq $true) {
        Fail "latest release response is a draft or prerelease"
    }
    $resolved = [string]$parsed.tag_name
    if ([string]::IsNullOrEmpty($resolved)) {
        Fail "GitHub latest release response missing tag_name"
    }
    return $resolved
}

function Get-UnixTimeMilliseconds {
    $epoch = [System.DateTimeOffset]::new(1970, 1, 1, 0, 0, 0, [System.TimeSpan]::Zero)
    $now = [System.DateTimeOffset]::UtcNow
    return [uint64][System.Math]::Floor(($now - $epoch).TotalMilliseconds)
}

function Update-UserPath([string]$BinDir, [string]$DefaultUserDest, [string]$DestPath, [switch]$IsSystem) {
    if ($IsSystem) { return }
    if (-not [string]::Equals($DestPath, $DefaultUserDest, [System.StringComparison]::OrdinalIgnoreCase)) { return }
    $current = [System.Environment]::GetEnvironmentVariable("Path", "User")
    if ($null -eq $current) { $current = "" }
    $parts = @($current -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    foreach ($part in $parts) {
        if ([string]::Equals($part.Trim().TrimEnd('\'), $BinDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase)) {
            return
        }
    }
    $updated = if ($parts.Count -gt 0) { ($parts -join ';') + ';' + $BinDir } else { $BinDir }
    [System.Environment]::SetEnvironmentVariable("Path", $updated, "User")
    Write-Info "added $BinDir to user PATH; restart your shell"
}

function Invoke-Main {
    $target = Get-HostTarget

    if ($System -and (-not (Test-IsElevated))) {
        Fail "system-wide install requires an elevated Administrator shell"
    }

    if ([string]::IsNullOrEmpty($DownloadBase)) {
        if (-not [string]::IsNullOrEmpty($env:OPEN_COMPUTE_RELEASE_DOWNLOAD_BASE)) {
            $DownloadBase = $env:OPEN_COMPUTE_RELEASE_DOWNLOAD_BASE
        } else {
            $DownloadBase = "https://github.com/$($script:Repo)/releases/download"
        }
    }
    if ([string]::IsNullOrEmpty($ApiBase)) {
        if (-not [string]::IsNullOrEmpty($env:OPEN_COMPUTE_GITHUB_API_BASE)) {
            $ApiBase = $env:OPEN_COMPUTE_GITHUB_API_BASE
        } else {
            $ApiBase = "https://api.github.com"
        }
    }
    if ([string]::IsNullOrEmpty($InstallPrefix)) {
        $InstallPrefix = $env:OPEN_COMPUTE_INSTALL_PREFIX
    }
    if ([string]::IsNullOrEmpty($InstallDest)) {
        $InstallDest = $env:OPEN_COMPUTE_INSTALL_DEST
    }

    $downloadUri = Assert-ValidUri $DownloadBase "OPEN_COMPUTE_RELEASE_DOWNLOAD_BASE"
    $null = Assert-ValidUri $ApiBase "OPEN_COMPUTE_GITHUB_API_BASE"
    $cleanDownloadBase = $downloadUri.AbsoluteUri.TrimEnd("/")

    if ($System) {
        $programData = Assert-SafeAbsolutePath $env:ProgramData "ProgramData"
        $programFiles = Assert-SafeAbsolutePath $env:ProgramFiles "ProgramFiles"
        $ocdRoot = [System.IO.Path]::Combine($programData, "OpenCompute")
        $defaultBinDir = [System.IO.Path]::Combine($programFiles, "OpenCompute")
    } else {
        $localAppData = Assert-SafeAbsolutePath $env:LOCALAPPDATA "LOCALAPPDATA"
        $ocdRoot = [System.IO.Path]::Combine($localAppData, "OpenCompute")
        $defaultBinDir = [System.IO.Path]::Combine($ocdRoot, "bin")
    }
    $defaultDest = [System.IO.Path]::Combine($defaultBinDir, "ocd.exe")

    if (-not [string]::IsNullOrEmpty($InstallDest)) {
        $dest = Assert-SafeAbsolutePath $InstallDest "destination"
    } elseif (-not [string]::IsNullOrEmpty($InstallPrefix)) {
        $prefix = Assert-SafeAbsolutePath $InstallPrefix "install prefix"
        $dest = [System.IO.Path]::Combine($prefix, "bin", "ocd.exe")
    } else {
        $dest = $defaultDest
    }
    $binDir = [System.IO.Path]::GetDirectoryName($dest)
    $receiptPath = [System.IO.Path]::Combine($ocdRoot, "install-receipt.json")
    $tmpRoot = [System.IO.Path]::Combine($ocdRoot, "tmp")

    $existingReceipt = Assert-DestinationAllowed $dest $receiptPath
    Assert-NoReparsePoint $ocdRoot "OCD root"
    Assert-NoReparsePoint $tmpRoot "OCD temp"
    Assert-NoReparsePoint $binDir "binary directory"

    $work = [System.IO.Path]::Combine([System.IO.Path]::GetTempPath(), "open-compute-install-$PID-$([System.Guid]::NewGuid().ToString('N'))")
    New-Item -ItemType Directory -Path $work -Force | Out-Null
    try {
        $resolvedTag = Resolve-ReleaseTag $Tag $Version $Channel $ApiBase $work
        if (-not (Test-StableTag $resolvedTag)) {
            Fail "release tag must be stable SemVer vX.Y.Z (got $resolvedTag)"
        }
        $resolvedVersion = $resolvedTag.Substring(1)

        if ($null -ne $existingReceipt -and (-not [string]::IsNullOrEmpty([string]$existingReceipt.version))) {
            $cmp = Compare-StableSemVer $resolvedVersion ([string]$existingReceipt.version)
            if ($cmp -lt 0) {
                Fail "refusing to downgrade from $($existingReceipt.version) to $resolvedVersion"
            }
        }

        $asset = "ocd-$resolvedTag-$target.exe"
        $releaseBase = "$cleanDownloadBase/$resolvedTag"
        $assetSource = "$releaseBase/$asset"

        if ($DryRun) {
            Write-Info "dry-run: target=$target tag=$resolvedTag version=$resolvedVersion"
            Write-Info "dry-run: source=$(Sanitize-Source $assetSource)"
            Write-Info "dry-run: destination=$dest"
            Write-Info "dry-run: receipt=$receiptPath"
            Write-Info "dry-run: method=install.ps1"
            return
        }

        Ensure-Directory $binDir "binary"
        Test-DirectoryWritable $binDir "binary"
        Ensure-Directory $ocdRoot "receipt"
        Test-DirectoryWritable $ocdRoot "receipt"
        Ensure-Directory $tmpRoot "temp"
        Test-DirectoryWritable $tmpRoot "temp"

        $workInside = [System.IO.Path]::Combine($tmpRoot, "install.$PID.$([System.Guid]::NewGuid().ToString('N'))")
        New-Item -ItemType Directory -Path $workInside -Force | Out-Null
        try {
            Write-Info "fetching $resolvedTag ($target)"
            $manifestPath = [System.IO.Path]::Combine($workInside, "release.json")
            $sumsPath = [System.IO.Path]::Combine($workInside, "SHA256SUMS")
            $downloadPath = [System.IO.Path]::Combine($workInside, $asset)

            Get-UrlBytes "$releaseBase/release.json" $manifestPath $script:MaxMetadataBytes 60
            Get-UrlBytes "$releaseBase/SHA256SUMS" $sumsPath $script:MaxMetadataBytes 60

            $expectedManifest = Get-ChecksumEntry $sumsPath "release.json"
            $actualManifest = Get-Sha256Hex $manifestPath
            if (-not [string]::Equals($expectedManifest, $actualManifest, [System.StringComparison]::Ordinal)) {
                Fail "release.json checksum mismatch"
            }

            $manifestRaw = [System.IO.File]::ReadAllText($manifestPath, [System.Text.UTF8Encoding]::new($false))
            $manifest = $manifestRaw | ConvertFrom-Json
            if ([string]$manifest.version -ne $resolvedVersion) {
                Fail "release.json version mismatch"
            }
            if ([string]$manifest.tag -ne $resolvedTag) {
                Fail "release.json tag mismatch"
            }
            $artifact = $null
            if ($null -ne $manifest.artifacts) {
                foreach ($entry in $manifest.artifacts) {
                    if ([string]$entry.target -eq $target) {
                        $artifact = $entry
                        break
                    }
                }
            }
            if ($null -eq $artifact) {
                Fail "release.json does not list target $target"
            }
            if (($artifact.PSObject.Properties.Name -contains "filename") -and (-not [string]::IsNullOrEmpty([string]$artifact.filename))) {
                if ([string]$artifact.filename -ne $asset) {
                    Fail "release.json filename mismatch for $target"
                }
            }

            Get-UrlBytes $assetSource $downloadPath $script:MaxBinaryBytes 600

            $expectedBin = Get-ChecksumEntry $sumsPath $asset
            $actualBin = Get-Sha256Hex $downloadPath
            if (-not [string]::Equals($expectedBin, $actualBin, [System.StringComparison]::Ordinal)) {
                Fail "binary checksum mismatch"
            }
            if (($artifact.PSObject.Properties.Name -contains "sha256") -and (-not [string]::IsNullOrEmpty([string]$artifact.sha256))) {
                if (-not [string]::Equals(([string]$artifact.sha256).ToLowerInvariant(), $actualBin, [System.StringComparison]::Ordinal)) {
                    Fail "release.json binary sha256 mismatch"
                }
            }
            $actualBytes = [System.IO.FileInfo]::new($downloadPath).Length
            if (($artifact.PSObject.Properties.Name -contains "bytes") -and ($null -ne $artifact.bytes)) {
                if ([long]$artifact.bytes -ne $actualBytes) {
                    Fail "release.json binary byte length mismatch"
                }
            }

            Assert-PeX64 $downloadPath

            $prevErrorActionPreference = $ErrorActionPreference
            try {
                $ErrorActionPreference = "Continue"
                $versionOutput = @(& $downloadPath --version 2>&1)
                $code = $LASTEXITCODE
            } finally {
                $ErrorActionPreference = $prevErrorActionPreference
            }
            if ($code -ne 0) {
                $codeHex = '0x{0:X8}' -f ([System.BitConverter]::ToUInt32([System.BitConverter]::GetBytes([int]$code), 0))
                $snippet = (($versionOutput | Where-Object { $null -ne $_ } | ForEach-Object { $_.ToString() }) -join " ") -replace '\s+', ' '
                $snippet = $snippet.Trim()
                if ($snippet.Length -gt 240) {
                    $snippet = $snippet.Substring(0, 240) + "..."
                }
                if ([string]::IsNullOrEmpty($snippet)) {
                    Fail "staged ocd --version failed (exit $codeHex)"
                }
                Fail "staged ocd --version failed (exit ${codeHex}): $snippet"
            }
            $firstLine = ($versionOutput | Where-Object { $_ -is [string] } | Select-Object -First 1)
            if ([string]::IsNullOrEmpty([string]$firstLine) -or (-not ([string]$firstLine).Contains($resolvedVersion))) {
                Fail "staged binary version output does not contain ${resolvedVersion}: $firstLine"
            }

            $staged = "$dest.new.$PID"
            $backup = "$dest.bak.$PID"
            $receiptTmp = "$receiptPath.tmp.$PID"
            $hadExisting = [System.IO.File]::Exists($dest)
            $replaced = $false
            try {
                [System.IO.File]::Copy($downloadPath, $staged, $true)
                Assert-PeX64 $staged
                if ($hadExisting) {
                    if ([System.IO.File]::Exists($backup)) {
                        [System.IO.File]::Delete($backup)
                    }
                    [System.IO.File]::Replace($staged, $dest, $backup, $true)
                } else {
                    [System.IO.File]::Move($staged, $dest)
                }
                $replaced = $true

                $receiptObject = [ordered]@{
                    schema_version = 1
                    version = $resolvedVersion
                    target = $target
                    binary_path = $dest
                    method = "install.ps1"
                    source = (Sanitize-Source $assetSource)
                    installed_at_ms = (Get-UnixTimeMilliseconds)
                }
                $receiptJson = ($receiptObject | ConvertTo-Json -Depth 4) + "`n"
                $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
                [System.IO.File]::WriteAllText($receiptTmp, $receiptJson, $utf8NoBom)
                $receiptBackup = "$receiptPath.bak.$PID"
                if ([System.IO.File]::Exists($receiptPath)) {
                    if ([System.IO.File]::Exists($receiptBackup)) {
                        [System.IO.File]::Delete($receiptBackup)
                    }
                    [System.IO.File]::Replace($receiptTmp, $receiptPath, $receiptBackup, $true)
                    [System.IO.File]::Delete($receiptBackup)
                } else {
                    [System.IO.File]::Move($receiptTmp, $receiptPath)
                }

                if ($hadExisting -and [System.IO.File]::Exists($backup)) {
                    [System.IO.File]::Delete($backup)
                }
            } catch {
                if ($replaced) {
                    if ($hadExisting -and [System.IO.File]::Exists($backup)) {
                        try {
                            [System.IO.File]::Move($backup, $dest)
                        } catch {
                            [System.IO.File]::Copy($backup, $dest, $true)
                            [System.IO.File]::Delete($backup)
                        }
                    } elseif (-not $hadExisting -and [System.IO.File]::Exists($dest)) {
                        [System.IO.File]::Delete($dest)
                    }
                }
                if ([System.IO.File]::Exists($staged)) {
                    [System.IO.File]::Delete($staged)
                }
                if ([System.IO.File]::Exists($receiptTmp)) {
                    [System.IO.File]::Delete($receiptTmp)
                }
                throw
            }
        } finally {
            if ([System.IO.Directory]::Exists($workInside)) {
                Remove-Item -LiteralPath $workInside -Recurse -Force -ErrorAction SilentlyContinue
            }
        }

        Write-Info "installed $resolvedVersion -> $dest"
        Write-Info "receipt $receiptPath"
        Update-UserPath $binDir $defaultDest $dest -IsSystem:$System
        Write-Info "next: ocd setup --yes   # creates config/data/service; not done by install"
    } finally {
        if ([System.IO.Directory]::Exists($work)) {
            Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

try {
    Invoke-Main
} catch {
    Write-Info $_.Exception.Message
    exit 1
}
