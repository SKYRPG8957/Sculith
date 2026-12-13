#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory, ParameterSetName = 'Build')] [string] $BinaryPath,
    [Parameter(Mandatory, ParameterSetName = 'Verify')] [string] $SourceArchive,
    [Parameter(Mandatory)] [string] $OutputDirectory,
    [Parameter(Mandatory)] [ValidatePattern('^[0-9a-f]{40}$')] [string] $Revision
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repository = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$output = [IO.Path]::GetFullPath($OutputDirectory)
$name = "sculith-windows-x64-$($Revision.Substring(0, 12)).zip"
$finalArchive = Join-Path $output $name
$finalChecksum = "$finalArchive.sha256"
if ((Test-Path -LiteralPath $finalArchive) -or (Test-Path -LiteralPath $finalChecksum)) {
    throw "Package already exists at $finalArchive"
}

function Remove-TemporaryDirectory([string] $Path, [bool] $SuppressError) {
    $attempts = 12
    for ($attempt = 1; $attempt -le $attempts; $attempt++) {
        try {
            if (Test-Path -LiteralPath $Path -ErrorAction Stop) {
                Remove-Item -LiteralPath $Path -Recurse -Force -ErrorAction Stop
            }
            return
        }
        catch {
            $errorException = $_.Exception
            if ($errorException -is [Management.Automation.ActionPreferenceStopException] -and
                $null -ne $errorException.ErrorRecord) {
                $errorException = $errorException.ErrorRecord.Exception
            }
            $transient = $errorException -is [IO.IOException] -or
                $errorException -is [UnauthorizedAccessException]
            if ($transient -and $attempt -lt $attempts) {
                Start-Sleep -Milliseconds 500
                continue
            }
            if ($SuppressError) {
                Write-Warning "Could not clean up temporary directory '$Path'. $($errorException.Message)"
                return
            }
            throw
        }
    }
}

# Compare the ZIP with this checkout before extraction. Directory entries
# are optional. All files, including the SDK notices, must occur exactly once.
function Assert-PackageContents([string] $Path, [string] $Staging) {
    $expected = [Collections.Generic.Dictionary[string, IO.FileSystemInfo]]::new([StringComparer]::Ordinal)
    foreach ($item in (Get-ChildItem -LiteralPath $Staging -Recurse -Force)) {
        $key = [IO.Path]::GetRelativePath($Staging, $item.FullName).Replace('\', '/')
        if ($item.PSIsContainer) { $key += '/' }
        if ($key -cne 'sculith.exe') { $expected.Add($key, $item) }
    }
    $zip = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        $foundExe = $false
        foreach ($entry in $zip.Entries) {
            $key = $entry.FullName
            if ($key -ceq 'sculith.exe') {
                if ($foundExe -or $entry.Length -le 0 -or $entry.Length -gt 512MB) {
                    throw 'Expected a single Windows executable within the updater size limit.'
                }
                $foundExe = $true
                continue
            }
            $item = $null
            if (-not $expected.TryGetValue($key, [ref] $item)) {
                throw "Unexpected or duplicate package entry $key"
            }
            [void] $expected.Remove($key)
            if ($item.PSIsContainer) {
                if ($entry.Length -ne 0) { throw "Nonempty directory entry $key" }
                continue
            }
            if ($entry.Length -ne $item.Length) {
                throw "Package size differs from the checkout for $key"
            }
            $stream = $entry.Open()
            try {
                $actual = (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash
            }
            finally {
                $stream.Dispose()
            }
            if ($actual -cne (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash) {
                throw "Package content differs from the checkout for $key"
            }
        }
        if (-not $foundExe) { throw 'Package is missing sculith.exe.' }
        foreach ($key in $expected.Keys) {
            if (-not $expected[$key].PSIsContainer) { throw "Package is missing $key" }
        }
    }
    finally {
        $zip.Dispose()
    }
}

$work = Join-Path ([IO.Path]::GetTempPath()) "sculith-package-$([guid]::NewGuid())"
$files = Join-Path $work 'files'
$archive = Join-Path $work $name
New-Item -ItemType Directory -Path $files -Force | Out-Null
$failed = $false
try {
    foreach ($notice in @('LICENSE', 'UPSTREAM.md', 'assets/NOTICE.md')) {
        Copy-Item -LiteralPath (Join-Path $repository $notice) -Destination $files
    }
    $licenseRoots = @((Join-Path $repository 'crates'), (Join-Path $repository 'assets/bedrock'))
    foreach ($notice in (Get-ChildItem -LiteralPath $licenseRoots -Recurse -File -Filter 'LICENSE*')) {
        if ($notice.Name -cnotmatch '\ALICENSE(?:-.+)?\z') {
            continue
        }
        $relative = [IO.Path]::GetRelativePath($repository, $notice.FullName)
        $destination = Join-Path (Join-Path $files 'licenses') $relative
        New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
        Copy-Item -LiteralPath $notice.FullName -Destination $destination
    }

    @"
Sculith Windows x64
Source revision $Revision
Source archive https://github.com/SKYRPG8957/Sculith/archive/$Revision.zip
Install and update guide https://github.com/SKYRPG8957/Sculith/blob/$Revision/docs/distribution.md
"@ | Set-Content -LiteralPath (Join-Path $files 'SOURCE.txt') -Encoding utf8

    if ($PSCmdlet.ParameterSetName -eq 'Build') {
        $binary = Get-Item -LiteralPath $BinaryPath
        if ($binary.PSIsContainer -or $binary.Extension -ne '.exe') {
            throw "Expected a Windows executable at $BinaryPath"
        }
        Copy-Item -LiteralPath $binary.FullName -Destination (Join-Path $files 'sculith.exe')
        Compress-Archive -Path (Join-Path $files '*') -DestinationPath $archive
    }
    else {
        # Never re-compress the tested build. ZIP timestamps change its SHA-256.
        Copy-Item -LiteralPath $SourceArchive -Destination $archive
    }
    Assert-PackageContents $archive $files
    & (Join-Path $PSScriptRoot 'test-package.ps1') -ArchivePath $archive -Revision $Revision

    $checksum = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath "$archive.sha256" -Value "$checksum  $name" -Encoding ascii
    New-Item -ItemType Directory -Path $output -Force | Out-Null
    Move-Item -LiteralPath $archive -Destination $finalArchive
    Move-Item -LiteralPath "$archive.sha256" -Destination $finalChecksum
    Write-Output "Verified package $finalArchive"
}
catch {
    $failed = $true
    throw
}
finally {
    Remove-TemporaryDirectory $work $failed
}
