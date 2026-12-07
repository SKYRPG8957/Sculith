#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $BinaryPath,
    [Parameter(Mandatory)] [string] $OutputDirectory,
    [Parameter(Mandatory)] [ValidatePattern('^[0-9a-f]{40}$')] [string] $Revision
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repository = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$binary = Get-Item -LiteralPath $BinaryPath
if ($binary.PSIsContainer -or $binary.Extension -ne '.exe') {
    throw "Expected a Windows executable at $BinaryPath"
}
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

$work = Join-Path ([IO.Path]::GetTempPath()) "sculith-package-$([guid]::NewGuid())"
$files = Join-Path $work 'files'
$archive = Join-Path $work $name
New-Item -ItemType Directory -Path $files -Force | Out-Null
$failed = $false
try {
    Copy-Item -LiteralPath $binary.FullName -Destination (Join-Path $files 'sculith.exe')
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

    Compress-Archive -Path (Join-Path $files '*') -DestinationPath $archive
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
