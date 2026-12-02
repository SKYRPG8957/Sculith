#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $ArchivePath,
    [Parameter(Mandatory)] [ValidatePattern('^[0-9a-f]{40}$')] [string] $Revision
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if (-not $IsWindows) {
    throw 'Test the Windows package on a Windows runner.'
}

function Start-SmokeProcess([string] $FilePath, [string] $Arguments, [string] $Directory) {
    $startInfo = [Diagnostics.ProcessStartInfo]::new($FilePath, $Arguments)
    $startInfo.WorkingDirectory = $Directory
    $startInfo.UseShellExecute = $false
    $startInfo.RedirectStandardInput = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.Environment['RUST_LOG'] = 'info'
    $startInfo.Environment['NO_COLOR'] = '1'
    $process = [Diagnostics.Process]::Start($startInfo)
    if ($null -eq $process) {
        throw "Failed to start $FilePath"
    }
    return $process
}

function Close-SmokeProcess([Diagnostics.Process] $Process) {
    try {
        if (-not $Process.HasExited) {
            $Process.Kill($true)
            [void] $Process.WaitForExit(5000)
        }
    }
    finally {
        $Process.Dispose()
    }
}

function Invoke-SmokeCommand([string] $FilePath, [string] $Arguments, [string] $Directory, [string] $ExpectedFailure = '') {
    $process = Start-SmokeProcess $FilePath $Arguments $Directory
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(60000)) {
            throw "Package check timed out while running $FilePath"
        }
        $output = $stdout.GetAwaiter().GetResult() + $stderr.GetAwaiter().GetResult()
        if ($ExpectedFailure) {
            if ($process.ExitCode -eq 0 -or $output -notmatch $ExpectedFailure) {
                throw "Package check did not report the expected failure. Exit code $($process.ExitCode).`n$output"
            }
        }
        elseif ($process.ExitCode -ne 0) {
            throw "Package check exited $($process.ExitCode).`n$output"
        }
    }
    finally {
        Close-SmokeProcess $process
    }
}

function Test-UpdateSmoke([string] $Archive, [string] $Extracted, [string] $Work) {
    $server = Join-Path $Work 'update target'
    $fixture = @{
        'sculith.exe' = 'previous Sculith executable'
        'start.cmd' = 'existing launcher'
        'sculith.toml' = 'default_level_name = "world"'
        'server.properties' = 'level-name=world'
        'world/level.dat' = 'saved world marker'
        'plugins/example.wasm' = 'installed plugin marker'
        'plugins/data/example/settings.toml' = 'enabled = true'
    }
    $originalHashes = @{}
    foreach ($name in $fixture.Keys) {
        $file = Join-Path $server $name
        New-Item -ItemType Directory -Path (Split-Path -Parent $file) -Force | Out-Null
        Set-Content -LiteralPath $file -Value $fixture[$name] -Encoding ascii
        $originalHashes[$name] = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
    }
    $originalEntries = @(Get-ChildItem -LiteralPath $server -Recurse -Force).Count

    $windowsPowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $updater = Join-Path $Extracted 'update.ps1'
    $checksum = Join-Path $Work 'update.sha256'
    $archiveName = [IO.Path]::GetFileName($Archive)
    $digest = (Get-FileHash -LiteralPath $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
    $badDigest = if ($digest.StartsWith('0')) { '1' + $digest.Substring(1) } else { '0' + $digest.Substring(1) }
    $arguments = '-NoProfile -ExecutionPolicy Bypass -NonInteractive -File "{0}" -ArchivePath "{1}" -ChecksumPath "{2}" -ServerDirectory "{3}"' -f `
        $updater, $Archive, $checksum, $server

    Set-Content -LiteralPath $checksum -Value "$badDigest  $archiveName" -Encoding ascii
    Invoke-SmokeCommand $windowsPowerShell $arguments $Work 'SHA-256 mismatch'
    foreach ($name in $fixture.Keys) {
        if ((Get-FileHash -LiteralPath (Join-Path $server $name) -Algorithm SHA256).Hash -ne $originalHashes[$name]) {
            throw "Update with the wrong checksum modified $name"
        }
    }
    if (@(Get-ChildItem -LiteralPath $server -Recurse -Force).Count -ne $originalEntries) {
        throw 'Update with the wrong checksum changed the server file list.'
    }

    Set-Content -LiteralPath $checksum -Value "$digest  $archiveName" -Encoding ascii
    Invoke-SmokeCommand $windowsPowerShell $arguments $Work
    foreach ($name in $fixture.Keys) {
        if ($name -ne 'sculith.exe' -and
            (Get-FileHash -LiteralPath (Join-Path $server $name) -Algorithm SHA256).Hash -ne $originalHashes[$name]) {
            throw "Update modified the protected file $name"
        }
    }
    $expectedExecutable = (Get-FileHash -LiteralPath (Join-Path $Extracted 'sculith.exe') -Algorithm SHA256).Hash
    if ((Get-FileHash -LiteralPath (Join-Path $server 'sculith.exe') -Algorithm SHA256).Hash -ne $expectedExecutable) {
        throw 'Update did not install the packaged executable.'
    }
    $previous = @(Get-ChildItem -LiteralPath $server -File -Filter 'sculith-previous-*.exe')
    if ($previous.Count -ne 1 -or
        (Get-FileHash -LiteralPath $previous[0].FullName -Algorithm SHA256).Hash -ne $originalHashes['sculith.exe'] -or
        @(Get-ChildItem -LiteralPath $server -Recurse -Force).Count -ne ($originalEntries + 1)) {
        throw 'Update did not preserve the previous executable as the sole additional file.'
    }
}

function Test-ServerSmoke([string] $Directory, [string] $ExpectedRevision) {
    $process = Start-SmokeProcess (Join-Path $Directory 'sculith.exe') 'run --offline' $Directory
    try {
        $stderr = $process.StandardError.ReadToEndAsync()
        $startup = [Text.StringBuilder]::new()
        $deadline = [DateTime]::UtcNow.AddSeconds(90)
        while ($true) {
            $lineTask = $process.StandardOutput.ReadLineAsync()
            $remaining = $deadline - [DateTime]::UtcNow
            if ($remaining.Ticks -le 0 -or -not $lineTask.Wait($remaining)) {
                throw "Sculith startup timed out.`n$startup"
            }
            $line = $lineTask.GetAwaiter().GetResult()
            if ($null -eq $line) {
                if ($process.WaitForExit(5000)) {
                    $errors = $stderr.GetAwaiter().GetResult()
                    throw "Sculith exited $($process.ExitCode) before startup finished.`n$startup`n$errors"
                }
                throw "Sculith stopped writing output before startup finished.`n$startup"
            }
            [void] $startup.AppendLine($line)
            if ($line -match 'Started server;') {
                break
            }
        }

        $tail = $process.StandardOutput.ReadToEndAsync()
        $process.StandardInput.WriteLine('sculith')
        $process.StandardInput.WriteLine('stop')
        $process.StandardInput.Flush()
        if (-not $process.WaitForExit(60000)) {
            throw "Sculith shutdown timed out after the stop command.`n$startup"
        }

        $output = $startup.ToString() + $tail.GetAwaiter().GetResult() + $stderr.GetAwaiter().GetResult()
        $output = $output -replace '\x1b\[[0-?]*[ -/]*[@-~]', ''
        if ($process.ExitCode -ne 0 -or $output -notmatch 'Completed save!') {
            throw "Sculith did not save and exit cleanly. Exit code $($process.ExitCode).`n$output"
        }
        if ($output -notmatch 'Java compatibility enabled' -or
            $output -notmatch 'Bedrock NetherNet signaling is listening on 127\.0\.0\.1:[1-9]\d*') {
            throw "Sculith did not start the Java and Bedrock listeners.`n$output"
        }
        $version = [regex]::Match($output, 'Sculith \S+ \(([0-9a-f]{7,40})\)')
        if (-not $version.Success -or
            -not $ExpectedRevision.StartsWith($version.Groups[1].Value, [StringComparison]::OrdinalIgnoreCase)) {
            throw "Sculith did not report build revision $ExpectedRevision.`n$output"
        }
    }
    finally {
        Close-SmokeProcess $process
    }
}

$archive = (Resolve-Path -LiteralPath $ArchivePath).Path
$work = Join-Path ([IO.Path]::GetTempPath()) "sculith package smoke $([guid]::NewGuid())"
New-Item -ItemType Directory -Path $work | Out-Null
try {
    $settings = Join-Path $work 'settings'
    Expand-Archive -LiteralPath $archive -DestinationPath $settings
    $required = @(
        'sculith.exe', 'start.cmd', 'start-local.cmd', 'Settings.cmd', 'diagnose.cmd', 'update.ps1',
        'LICENSE', 'UPSTREAM.md', 'NOTICE.md', 'SOURCE.txt',
        'licenses/assets/bedrock/LICENSE-GEYSER', 'licenses/assets/bedrock/LICENSE-GOPHERTUNNEL'
    )
    foreach ($file in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $settings $file) -PathType Leaf)) {
            throw "Package is missing $file"
        }
    }
    foreach ($file in (Get-ChildItem -LiteralPath (Join-Path $settings 'licenses') -Recurse -Force -File)) {
        if ($file.Name -cnotmatch '\ALICENSE(?:-.+)?\z') {
            throw "Package contains a non-license file at $($file.FullName)"
        }
    }
    foreach ($path in @('sculith.toml', 'pumpkin.toml', 'server.properties', 'world', 'plugins', 'data', 'nethernet-key.der')) {
        if (Test-Path -LiteralPath (Join-Path $settings $path)) {
            throw "Package contains server state at $path"
        }
    }

    $launcher = Join-Path $settings 'start.cmd'
    $cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
    # Run outside the extracted folder to exercise start.cmd's location handling.
    Invoke-SmokeCommand $cmd ('/D /S /C ""' + $launcher + '" --check --offline"') $work
    if (-not (Test-Path -LiteralPath (Join-Path $settings 'sculith.toml') -PathType Leaf) -or
        (Test-Path -LiteralPath (Join-Path $work 'sculith.toml')) -or
        (Test-Path -LiteralPath (Join-Path $settings 'server.properties'))) {
        throw 'The launcher did not create the settings file beside the executable as expected.'
    }
    Invoke-SmokeCommand (Join-Path $settings 'sculith.exe') '--init-server-properties --offline' $settings
    $properties = Join-Path $settings 'server.properties'
    if (-not (Test-Path -LiteralPath $properties -PathType Leaf) -or
        (Get-Content -LiteralPath $properties -Raw) -notmatch '(?m)^level-name=world\r?$' -or
        (Test-Path -LiteralPath (Join-Path $settings 'world'))) {
        throw 'Initializing properties did not create the expected settings without starting a world.'
    }
    Test-UpdateSmoke $archive $settings $work

    $boot = Join-Path $work 'boot'
    Expand-Archive -LiteralPath $archive -DestinationPath $boot
    @'
[world]
generator = "flat"

[commands]
use_console = true
use_tty = false

[networking.java]
enabled = true
address = "127.0.0.1:0"

[networking.bedrock]
enabled = true

[networking.bedrock.nethernet]
enabled = true
address = "127.0.0.1:0"

[telemetry]
enabled = false

[update_checker]
enabled = false
'@ | Set-Content -LiteralPath (Join-Path $boot 'sculith.toml') -Encoding ascii
    Test-ServerSmoke $boot $Revision

    Write-Output "Windows package smoke passed for $Revision. Settings, update, listeners, and shutdown verified."
}
finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
