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
    if ([IO.Path]::GetFileName($FilePath) -ieq 'powershell.exe') {
        # Windows PowerShell initializes its module path when it is absent.
        [void] $startInfo.Environment.Remove('PSModulePath')
    }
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
        'start.bat' = 'existing launcher'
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
    $cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
    $launcher = Join-Path $Directory 'start-local.bat'
    $process = Start-SmokeProcess $cmd ('/D /S /C ""' + $launcher + '""') $Directory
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
        'sculith.exe', 'start.bat', 'start-local.bat', 'Settings.bat', 'diagnose.bat', 'check-update.ps1', 'update.ps1',
        'LICENSE', 'UPSTREAM.md', 'NOTICE.md', 'SOURCE.txt',
        'licenses/assets/bedrock/LICENSE-GEYSER', 'licenses/assets/bedrock/LICENSE-GOPHERTUNNEL'
    )
    foreach ($file in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $settings $file) -PathType Leaf)) {
            throw "Package is missing $file"
        }
    }
    if (Get-ChildItem -LiteralPath $settings -File -Filter '*.cmd') {
        throw 'Package contains an obsolete .cmd launcher.'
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

    $launcher = Join-Path $settings 'start.bat'
    $cmd = Join-Path $env:SystemRoot 'System32\cmd.exe'
    # Run outside the extracted folder to exercise start.bat's location handling.
    Invoke-SmokeCommand $cmd ('/D /S /C ""' + $launcher + '" --check --offline"') $work
    foreach ($dir in @($settings, $work)) {
        foreach ($file in @('server.properties', 'sculith.toml', 'world')) {
            if (Test-Path -LiteralPath (Join-Path $dir $file)) {
                throw "The launcher check created $file at $dir."
            }
        }
    }
    Invoke-SmokeCommand (Join-Path $settings 'sculith.exe') '--init-server-properties --offline' $settings
    $properties = Join-Path $settings 'server.properties'
    if (-not (Test-Path -LiteralPath $properties -PathType Leaf) -or
        (Get-Content -LiteralPath $properties -Raw) -notmatch '(?m)^level-name=world\r?$' -or
        (Test-Path -LiteralPath (Join-Path $settings 'sculith.toml')) -or
        (Test-Path -LiteralPath (Join-Path $settings 'world'))) {
        throw 'Initializing properties did not create the expected settings without starting a world.'
    }
    Test-UpdateSmoke $archive $settings $work
    $windowsPowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $updateCheck = Join-Path $PSScriptRoot 'test-update-check.ps1'
    $updateArguments = '-NoProfile -ExecutionPolicy Bypass -NonInteractive -File "{0}" -Extracted "{1}" -Archive "{2}" -Revision {3} -Work "{4}"' -f `
        $updateCheck, $settings, $archive, $Revision, $work
    Invoke-SmokeCommand $windowsPowerShell $updateArguments $work

    $boot = Join-Path $work 'boot'
    Expand-Archive -LiteralPath $archive -DestinationPath $boot
    $java = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $bedrock = [Net.Sockets.UdpClient]::new([Net.IPEndPoint]::new([Net.IPAddress]::Loopback, 0))
    try {
        $java.Start()
        $javaPort = $java.LocalEndpoint.Port
        $bedrockPort = $bedrock.Client.LocalEndPoint.Port
    }
    finally {
        $java.Stop()
        $bedrock.Dispose()
    }
    @"
level-name=world
level-type=FLAT
java-enabled=true
java-port=$javaPort
bedrock-enabled=true
server-port=$bedrockPort
update-checks=false
"@ | Set-Content -LiteralPath (Join-Path $boot 'server.properties') -Encoding ascii
    Test-ServerSmoke $boot $Revision
    if (Test-Path -LiteralPath (Join-Path $boot 'sculith.toml')) {
        throw 'Server startup created a legacy settings file.'
    }

    Write-Output "Windows package smoke passed for $Revision. Settings, update, listeners, and shutdown verified."
}
finally {
    Remove-Item -LiteralPath $work -Recurse -Force
}
