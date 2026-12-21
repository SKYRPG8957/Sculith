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

function Invoke-SmokeCommand(
    [string] $FilePath, [string] $Arguments, [string] $Directory,
    [string] $ExpectedFailure = '', [int] $TimeoutMs = 60000
) {
    $process = Start-SmokeProcess $FilePath $Arguments $Directory
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit($TimeoutMs)) {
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
    $updater = Join-Path $PSScriptRoot 'update.ps1'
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

function Get-BedrockSmokePort {
    # Windows can reserve different port ranges for TCP signaling and UDP ICE.
    for ($attempt = 0; $attempt -lt 16; $attempt++) {
        $tcp = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
        $udp = [Net.Sockets.UdpClient]::new([Net.Sockets.AddressFamily]::InterNetwork)
        try {
            $tcp.ExclusiveAddressUse = $true
            $tcp.Start()
            $udp.ExclusiveAddressUse = $true
            $udp.Client.Bind($tcp.LocalEndpoint)
            return $tcp.LocalEndpoint.Port
        }
        catch [Net.Sockets.SocketException] {
            if ($_.Exception.GetBaseException().SocketErrorCode -notin @('AddressAlreadyInUse', 'AccessDenied')) {
                throw
            }
        }
        finally {
            $udp.Dispose()
            $tcp.Stop()
        }
    }
    throw 'No common Bedrock TCP and UDP port available for the package check.'
}

function Test-ServerSmoke([string] $Executable, [string] $Arguments, [string] $Directory, [string] $ExpectedRevision) {
    $process = Start-SmokeProcess $Executable $Arguments $Directory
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
        if ($output -match 'Install it now\?') {
            throw "A redirected server launch prompted for an update.`n$output"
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

$archive = (Resolve-Path -LiteralPath $ArchivePath).Path
$work = Join-Path ([IO.Path]::GetTempPath()) "sculith package smoke $([guid]::NewGuid())"
New-Item -ItemType Directory -Path $work | Out-Null
$failed = $false
try {
    $settings = Join-Path $work 'settings'
    Expand-Archive -LiteralPath $archive -DestinationPath $settings
    $rootFiles = @('sculith.exe', 'LICENSE', 'UPSTREAM.md', 'NOTICE.md', 'SOURCE.txt')
    $required = $rootFiles + @(
        'licenses/assets/bedrock/LICENSE-CLOUDBURST', 'licenses/assets/bedrock/LICENSE-GEYSER', 'licenses/assets/bedrock/LICENSE-GOPHERTUNNEL'
    )
    foreach ($file in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $settings $file) -PathType Leaf)) {
            throw "Package is missing $file"
        }
    }
    foreach ($entry in (Get-ChildItem -LiteralPath $settings -Force)) {
        if (($entry.PSIsContainer -and $entry.Name -cne 'licenses') -or
            (-not $entry.PSIsContainer -and $entry.Name -cnotin $rootFiles)) {
            throw "Package contains an unexpected entry at $($entry.FullName)"
        }
    }
    foreach ($file in (Get-ChildItem -LiteralPath (Join-Path $settings 'licenses') -Recurse -Force -File)) {
        if ($file.Name -cnotmatch '\ALICENSE(?:-.+)?\z') {
            throw "Package contains a non-license file at $($file.FullName)"
        }
    }
    $source = Get-Content -LiteralPath (Join-Path $settings 'SOURCE.txt')
    if ($source -cnotcontains "Source revision $Revision" -or
        $source -cnotcontains "Source archive https://github.com/SKYRPG8957/Sculith/archive/$Revision.zip") {
        throw 'Package source metadata does not match the requested build.'
    }

    $executable = Join-Path $settings 'sculith.exe'
    $reported = (& $executable --build-revision | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $reported -cne $Revision) {
        throw "Packaged executable did not report revision $Revision"
    }
    # CLI check mode uses the caller's directory without creating server files.
    Invoke-SmokeCommand $executable '--check --offline' $work
    foreach ($dir in @($settings, $work)) {
        foreach ($file in @('server.properties', 'sculith.toml', 'world')) {
            if (Test-Path -LiteralPath (Join-Path $dir $file)) {
                throw "The executable check created $file at $dir."
            }
        }
    }
    Invoke-SmokeCommand $executable '--init-server-properties --offline' $settings
    $properties = Join-Path $settings 'server.properties'
    if (-not (Test-Path -LiteralPath $properties -PathType Leaf)) {
        throw 'Initializing properties did not create server.properties.'
    }
    $initialized = Get-Content -LiteralPath $properties
    if ($initialized -cnotcontains 'level-name=world' -or $initialized -cnotcontains 'update-checks=true' -or
        (Test-Path -LiteralPath (Join-Path $settings 'sculith.toml')) -or
        (Test-Path -LiteralPath (Join-Path $settings 'world'))) {
        throw 'Initializing properties did not create the expected Windows settings without starting a world.'
    }
    foreach ($packSetting in @('source', 'encrypt', 'required', 'java_pack')) {
        $prefix = "engine.resource_pack.shared.$packSetting="
        $notes = @($initialized | Where-Object { $_.StartsWith("# $prefix") })
        if ($notes.Count -ne 1 -or @($initialized | Where-Object { $_.StartsWith($prefix) }).Count -ne 0) {
            throw "Expected an inactive resource pack setting for $packSetting."
        }
    }
    Test-UpdateSmoke $archive $settings $work
    $windowsPowerShell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $updateCheck = Join-Path $PSScriptRoot 'test-update-check.ps1'
    $updateArguments = '-NoProfile -ExecutionPolicy Bypass -NonInteractive -File "{0}" -Extracted "{1}" -Archive "{2}" -Revision {3} -Work "{4}"' -f `
        $updateCheck, $settings, $archive, $Revision, $work
    Invoke-SmokeCommand $windowsPowerShell $updateArguments $work -TimeoutMs 90000

    $boot = Join-Path $work 'boot'
    Expand-Archive -LiteralPath $archive -DestinationPath $boot
    $java = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    try {
        $java.Start()
        $javaPort = $java.LocalEndpoint.Port
        $bedrockPort = Get-BedrockSmokePort
    }
    finally {
        $java.Stop()
    }
    @"
level-name=world
level-type=FLAT
java-enabled=true
java-ip=127.0.0.1
java-port=$javaPort
java-online-mode=false
bedrock-enabled=true
server-ip=127.0.0.1
server-port=$bedrockPort
online-mode=false
update-checks=false
"@ | Set-Content -LiteralPath (Join-Path $boot 'server.properties') -Encoding ascii
    $serverExe = Join-Path $boot 'sculith.exe'
    Test-ServerSmoke $serverExe '--offline' $boot $Revision

    $outside = Join-Path $work 'different working directory'
    New-Item -ItemType Directory -Path $outside | Out-Null
    $bootProperties = Join-Path $boot 'server.properties'
    $outsideProperties = Join-Path $outside 'server.properties'
    (Get-Content -LiteralPath $bootProperties -Raw).Replace('update-checks=false', 'update-checks=true') |
        Set-Content -LiteralPath $outsideProperties -Encoding ascii
    Set-Content -LiteralPath $bootProperties -Value 'config-version=invalid' -Encoding ascii
    $bootHash = (Get-FileHash -LiteralPath $bootProperties -Algorithm SHA256).Hash

    # Redirected bare launches keep the caller's directory and cannot prompt for an update.
    Test-ServerSmoke $serverExe '' $outside $Revision
    if (-not (Test-Path -LiteralPath (Join-Path $outside 'world') -PathType Container) -or
        (Get-FileHash -LiteralPath $bootProperties -Algorithm SHA256).Hash -ne $bootHash) {
        throw 'The redirected launch did not use the caller directory.'
    }
    foreach ($directory in @($boot, $outside)) {
        if (Test-Path -LiteralPath (Join-Path $directory 'sculith.toml')) {
            throw 'Server startup created a legacy settings file.'
        }
    }

    Write-Output "Windows package smoke passed for $Revision. Direct launch, settings, update, listeners, and shutdown verified."
}
catch {
    $failed = $true
    throw
}
finally {
    Remove-TemporaryDirectory $work $failed
}
