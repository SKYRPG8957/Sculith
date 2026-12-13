#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $ArchivePath,
    [Parameter(Mandatory)] [string] $ChecksumPath,
    [string] $ServerDirectory = $PSScriptRoot,
    [ValidatePattern('\A[0-9a-f]{40}\z')] [string] $ExpectedRevision,
    [switch] $StageOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Test-UpdateExecutable([string] $Path, [string] $Directory, [string] $Revision) {
    # --build-revision exits immediately. Run --check separately against the
    # installed settings and packs, before replacing the working server.
    foreach ($argument in @('--build-revision', '--check')) {
        $info = [Diagnostics.ProcessStartInfo]::new($Path, $argument)
        $info.WorkingDirectory = $Directory
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        $process = [Diagnostics.Process]::Start($info)
        if ($null -eq $process) {
            throw "Could not run the staged Sculith executable ($argument)."
        }
        try {
            $output = $process.StandardOutput.ReadToEndAsync()
            $errors = $process.StandardError.ReadToEndAsync()
            if (-not $process.WaitForExit(30000)) {
                $process.Kill()
                [void] $process.WaitForExit(5000)
                throw "Sculith update validation timed out ($argument)."
            }
            if (-not $output.Wait(2000) -or -not $errors.Wait(2000)) {
                throw "Could not read Sculith update validation output ($argument)."
            }
            if ($argument -eq '--build-revision') {
                if ($process.ExitCode -ne 0 -or $output.Result.TrimEnd("`r", "`n") -cne $Revision) {
                    throw "Unexpected Sculith build revision. Expected $Revision."
                }
            }
            elseif ($process.ExitCode -ne 0) {
                throw "Sculith update settings check failed. $($errors.Result.Trim())"
            }
        }
        finally {
            $process.Dispose()
        }
    }
}

$archive = Get-Item -LiteralPath $ArchivePath
if ($archive -isnot [IO.FileInfo] -or $archive.Extension -ne '.zip') {
    throw "Expected a ZIP file at $ArchivePath"
}
$checksum = Get-Item -LiteralPath $ChecksumPath
if ($checksum -isnot [IO.FileInfo]) {
    throw "Expected a checksum file at $ChecksumPath"
}

$reader = [IO.StreamReader]::new($checksum.FullName, [Text.Encoding]::ASCII, $false)
try {
    $checksumLength = 64 + 2 + $archive.Name.Length
    if ($reader.BaseStream.Length -lt $checksumLength -or $reader.BaseStream.Length -gt ($checksumLength + 2)) {
        throw "Expected one SHA-256 checksum for $($archive.Name)"
    }
    $expected = [regex]::Match($reader.ReadToEnd(), '\A([0-9a-fA-F]{64})  ([^\r\n]+)(?:\r?\n)?\z')
}
finally {
    $reader.Dispose()
}
if (-not $expected.Success -or $expected.Groups[2].Value -cne $archive.Name) {
    throw "Checksum file must name $($archive.Name) exactly"
}

$server = Get-Item -LiteralPath $ServerDirectory
if ($server -isnot [IO.DirectoryInfo]) {
    throw "Expected a server directory at $ServerDirectory"
}
$executable = Join-Path $server.FullName 'sculith.exe'
if (-not [IO.File]::Exists($executable)) {
    throw "No existing sculith.exe in $($server.FullName)"
}

Add-Type -AssemblyName System.IO.Compression
$id = [guid]::NewGuid().ToString('N')
$temporary = Join-Path $server.FullName ".sculith-update-$id.exe"
$backup = Join-Path $server.FullName "sculith-previous-$id.exe"
$temporaryCreated = $false
$leaveStaged = $false
try {
    # Hash and extract through the same open file handle.
    $archiveStream = [IO.File]::OpenRead($archive.FullName)
    try {
        $sha256 = [Security.Cryptography.SHA256]::Create()
        try {
            $actual = [BitConverter]::ToString($sha256.ComputeHash($archiveStream)).Replace('-', '')
        }
        finally {
            $sha256.Dispose()
        }
        if ($actual -ine $expected.Groups[1].Value) {
            throw "SHA-256 mismatch for $($archive.Name)"
        }
        $archiveStream.Position = 0
        $zip = [IO.Compression.ZipArchive]::new($archiveStream, [IO.Compression.ZipArchiveMode]::Read, $true)
        try {
            $entries = @($zip.Entries | Where-Object { $_.FullName -ieq 'sculith.exe' })
            if ($entries.Count -ne 1 -or $entries[0].FullName -cne 'sculith.exe' -or
                $entries[0].Length -le 0 -or $entries[0].Length -gt 512MB) {
                throw 'ZIP must contain exactly one root sculith.exe between 1 byte and 512 MiB'
            }
            $entry = $entries[0]
            $inputStream = $entry.Open()
            try {
                $outputStream = [IO.File]::Open($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
                $temporaryCreated = $true
                try {
                    $buffer = [byte[]]::new(65536)
                    while (($count = $inputStream.Read($buffer, 0, $buffer.Length)) -gt 0) {
                        if ($outputStream.Position + $count -gt $entry.Length) {
                            throw 'ZIP executable does not match its declared length'
                        }
                        $outputStream.Write($buffer, 0, $count)
                    }
                    if ($outputStream.Position -ne $entry.Length) {
                        throw 'ZIP executable does not match its declared length'
                    }
                    $outputStream.Flush($true)
                }
                finally {
                    $outputStream.Dispose()
                }
            }
            finally {
                $inputStream.Dispose()
            }
        }
        finally {
            $zip.Dispose()
        }
    }
    finally {
        $archiveStream.Dispose()
    }

    # Only the startup checker supplies a revision from the verified release.
    # Extracting a manually supplied archive must never launch its contents.
    if ($ExpectedRevision) {
        Test-UpdateExecutable $temporary $server.FullName $ExpectedRevision
    }
    if ($StageOnly) {
        $leaveStaged = $true
        return $temporary
    }
    [IO.File]::Replace($temporary, $executable, $backup)
}
finally {
    if ($temporaryCreated -and -not $leaveStaged) {
        [IO.File]::Delete($temporary)
    }
}

Write-Output "Previous executable: $backup"
