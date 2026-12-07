#Requires -Version 5.1
[CmdletBinding()]
param(
    [string] $ServerDirectory,
    [int] $OriginalProcessId
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Wait-ForInstalledProcess([int] $ProcessId, [long] $StartTicks) {
    try {
        $process = [Diagnostics.Process]::GetProcessById($ProcessId)
    }
    catch [ArgumentException] {
        return
    }

    try {
        try {
            if ($process.StartTime.ToUniversalTime().Ticks -ne $StartTicks) {
                return
            }
            if (-not $process.WaitForExit(30000)) {
                throw 'Timed out waiting for the original Sculith process to exit.'
            }
        }
        catch [InvalidOperationException] {
            if (-not $process.HasExited) {
                throw
            }
        }
    }
    finally {
        $process.Dispose()
    }
}

function Start-InstalledServer([string] $Executable, [string] $ServerDirectory) {
    # The restarted server owns its console when the launching shell resumes.
    $env:SCULITH_NO_UPDATE = '1'
    $process = Start-Process -FilePath $Executable -WorkingDirectory $ServerDirectory `
        -ArgumentList 'run' -PassThru
    if ($null -eq $process) {
        throw 'Could not start the installed Sculith executable.'
    }
    $process.Dispose()
}

function Invoke-ApplyLaunchUpdate(
    [string] $ServerDirectory,
    [string] $StagedExecutable,
    [int] $OriginalProcessId,
    [long] $OriginalStartTicks,
    [string] $InstalledSha256,
    [string] $StagedSha256
) {
    $directory = Get-Item -LiteralPath $ServerDirectory
    if ($directory -isnot [IO.DirectoryInfo]) {
        throw 'Expected the installed Sculith server directory.'
    }
    $staged = [IO.Path]::GetFullPath($StagedExecutable)
    if ([IO.Path]::GetDirectoryName($staged) -ine $directory.FullName -or
        [IO.Path]::GetFileName($staged) -cnotmatch '\A\.sculith-update-[0-9a-f]{32}\.exe\z') {
        throw 'Expected the staged Sculith executable in the server directory.'
    }

    $executable = Join-Path $directory.FullName 'sculith.exe'
    $backup = Join-Path $directory.FullName "sculith-previous-$([guid]::NewGuid().ToString('N')).exe"
    $replaced = $false
    try {
        if ($OriginalProcessId -le 0 -or $OriginalStartTicks -le 0) {
            throw 'Missing the original Sculith process identity.'
        }
        Wait-ForInstalledProcess $OriginalProcessId $OriginalStartTicks

        try {
            if ($InstalledSha256 -cnotmatch '\A[0-9a-f]{64}\z' -or
                $StagedSha256 -cnotmatch '\A[0-9a-f]{64}\z' -or
                (Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash -ine $InstalledSha256 -or
                (Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash -ine $StagedSha256) {
                throw 'The installed or staged Sculith executable changed before replacement.'
            }
            [IO.File]::Replace($staged, $executable, $backup)
            $replaced = $true
            Write-Output "Previous executable: $backup"
        }
        catch {
            if (-not [IO.File]::Exists($executable) -and [IO.File]::Exists($backup)) {
                [IO.File]::Move($backup, $executable)
            }
            Write-Warning "The update was not installed. Starting the installed server. $($_.Exception.Message)"
        }

        try {
            Start-InstalledServer $executable $directory.FullName
        }
        catch {
            if (-not $replaced) {
                throw
            }
            Write-Warning 'The updated executable could not start. Restoring the previous executable.'
            [IO.File]::Replace($backup, $executable, [NullString]::Value)
            Start-InstalledServer $executable $directory.FullName
        }
    }
    finally {
        Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    try {
        $handoff = Join-Path $PSScriptRoot 'handoff.txt'
        if ((Get-Item -LiteralPath $handoff).Length -gt 512) {
            throw 'Invalid Sculith update handoff.'
        }
        $lines = [IO.File]::ReadAllLines($handoff, [Text.Encoding]::ASCII)
        [long] $startTicks = 0
        if ($lines.Count -ne 4 -or $lines[0] -cnotmatch '\A\.sculith-update-[0-9a-f]{32}\.exe\z' -or
            -not [long]::TryParse($lines[1], [ref] $startTicks) -or $startTicks -le 0 -or
            $lines[2] -cnotmatch '\A[0-9a-f]{64}\z' -or $lines[3] -cnotmatch '\A[0-9a-f]{64}\z') {
            throw 'Invalid Sculith update handoff.'
        }
        $staged = [IO.Path]::GetFullPath((Join-Path $ServerDirectory $lines[0]))
        $executable = [IO.Path]::GetFullPath((Join-Path $ServerDirectory 'sculith.exe'))
        $original = [Diagnostics.Process]::GetProcessById($OriginalProcessId)
        try {
            if ($original.StartTime.ToUniversalTime().Ticks -ne $startTicks -or
                [IO.Path]::GetFullPath($original.MainModule.FileName) -ine $executable -or
                -not [IO.File]::Exists($staged)) {
                throw 'The Sculith process or staged executable changed before the startup handoff.'
            }
        }
        finally {
            $original.Dispose()
        }

        [IO.File]::WriteAllText((Join-Path $PSScriptRoot 'ready.txt'), 'ready', [Text.Encoding]::ASCII)
        Invoke-ApplyLaunchUpdate -ServerDirectory $ServerDirectory -OriginalProcessId $OriginalProcessId `
            -StagedExecutable $staged -OriginalStartTicks $startTicks `
            -InstalledSha256 $lines[2] -StagedSha256 $lines[3]
    }
    finally {
        $temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\', '/')
        if ([IO.Path]::GetDirectoryName($PSScriptRoot) -ieq $temp -and
            [IO.Path]::GetFileName($PSScriptRoot) -cmatch '\Asculith-update-[0-9A-Za-z]{6,}\z') {
            foreach ($file in @('handoff.txt', 'ready.txt', 'check-update.ps1', 'update.ps1', 'apply-launch-update.ps1')) {
                Remove-Item -LiteralPath (Join-Path $PSScriptRoot $file) -Force -ErrorAction SilentlyContinue
            }
            try { [IO.Directory]::Delete($PSScriptRoot) } catch { }
        }
    }
}
