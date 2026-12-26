#Requires -Version 5.1
[CmdletBinding()]
param(
    [string] $ServerDirectory = $PSScriptRoot,
    [string] $InstalledRevision,
    [int] $OriginalProcessId
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Get-InstalledRevision([string] $ServerDirectory) {
    $work = Join-Path ([IO.Path]::GetTempPath()) "sculith-build-$([guid]::NewGuid().ToString('N'))"
    [void] [IO.Directory]::CreateDirectory($work)
    $process = $null
    try {
        $info = [Diagnostics.ProcessStartInfo]::new((Join-Path $ServerDirectory 'sculith.exe'))
        $info.WorkingDirectory = $work
        $info.Arguments = '--build-revision --check --offline'
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $info.RedirectStandardOutput = $true
        $info.RedirectStandardError = $true
        $process = [Diagnostics.Process]::Start($info)
        $output = $process.StandardOutput.ReadToEndAsync()
        $errors = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(3000)) {
            $process.Kill()
            [void] $process.WaitForExit(1000)
            return
        }
        if ($process.ExitCode -eq 0 -and $output.Wait(500) -and $errors.Wait(500)) {
            $revision = $output.Result.TrimEnd("`r", "`n")
            if ($revision -cmatch '\A[0-9a-f]{40}\z') {
                return $revision
            }
        }
    }
    finally {
        if ($null -ne $process) {
            $process.Dispose()
        }
        Remove-Item -LiteralPath $work -Recurse -Force
    }
}

function Get-OfficialReleases {
    Add-Type -AssemblyName System.Net.Http
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.AllowAutoRedirect = $false
    $client = [Net.Http.HttpClient]::new($handler)
    try {
        $client.Timeout = [TimeSpan]::FromSeconds(4)
        $client.MaxResponseContentBufferSize = 4MB
        $client.DefaultRequestHeaders.UserAgent.ParseAdd('Sculith-Windows-Updater')
        $client.DefaultRequestHeaders.Add('Accept', 'application/vnd.github+json')
        $client.DefaultRequestHeaders.Add('X-GitHub-Api-Version', '2022-11-28')
        $request = $client.GetStringAsync('https://api.github.com/repos/SKYRPG8957/Sculith/releases?per_page=100')
        if (-not $request.Wait(4500)) {
            throw 'The release check timed out.'
        }
        foreach ($release in ($request.Result | ConvertFrom-Json)) {
            $release
        }
    }
    finally {
        $client.Dispose()
    }
}

function Find-OfficialUpdate([object[]] $Releases, [string] $InstalledRevision) {
    $published = foreach ($release in $Releases) {
        if ($release.draft -or -not $release.published_at -or $release.prerelease -isnot [bool] -or
            $release.target_commitish -cnotmatch '\A[0-9a-f]{40}\z' -or
            $release.tag_name -cnotmatch '\Av([0-9]{1,9})\.([0-9]{1,9})\.([0-9]{1,9})(?:-alpha\.([1-9][0-9]{0,8}))?\z') {
            continue
        }
        $alpha = $Matches.ContainsKey(4)
        if ($alpha -ne $release.prerelease) {
            continue
        }
        # A stable tag ranks above every numbered alpha from the same version.
        $build = if ($alpha) { [int] $Matches[4] } else { [int]::MaxValue }
        [pscustomobject] @{
            Release = $release
            Stable = -not $alpha
            Version = [Version]::new([int] $Matches[1], [int] $Matches[2], [int] $Matches[3], $build)
        }
    }
    $ordered = @($published | Sort-Object Stable, Version -Descending)
    $installed = @($ordered | Where-Object { $_.Release.target_commitish -ceq $InstalledRevision })
    if ($installed.Count -eq 0) {
        return
    }
    # A promoted revision follows the stable channel and keeps the highest version of its aliases.
    $installedStable = $installed[0].Stable
    $installedVersion = ($installed | Sort-Object Version -Descending | Select-Object -First 1).Version

    foreach ($candidate in $ordered) {
        $release = $candidate.Release
        if ($release.target_commitish -ceq $InstalledRevision -or $candidate.Version -le $installedVersion -or
            ($installedStable -and -not $candidate.Stable)) {
            continue
        }
        $name = "sculith-windows-x64-$($release.target_commitish.Substring(0, 12)).zip"
        $archive = @($release.assets | Where-Object { $_.name -ceq $name })
        $checksum = @($release.assets | Where-Object { $_.name -ceq "$name.sha256" })
        if ($archive.Count -ne 1 -or $checksum.Count -ne 1) {
            continue
        }
        $assets = @($archive[0], $checksum[0])
        $baseUrl = "https://github.com/SKYRPG8957/Sculith/releases/download/$($release.tag_name)"
        $badAssets = @($assets | Where-Object {
            $_.state -cne 'uploaded' -or $_.browser_download_url -cne "$baseUrl/$($_.name)" -or
            $_.digest -cnotmatch '\Asha256:[0-9a-f]{64}\z'
        })
        $checksumLength = 64 + 2 + $name.Length
        if ($badAssets.Count -eq 0 -and $archive[0].size -gt 0 -and $archive[0].size -le 256MB -and
            $checksum[0].size -ge $checksumLength -and $checksum[0].size -le ($checksumLength + 2)) {
            return [pscustomobject] @{
                Tag = $release.tag_name
                Revision = $release.target_commitish
                Assets = $assets
            }
        }
    }
}

function Save-OfficialAsset($Asset, [string] $Path) {
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -MaximumRedirection 5 `
        -Uri $Asset.browser_download_url -OutFile $Path -UserAgent 'Sculith-Windows-Updater'
}

function Get-UpdateFileHash([string] $Path) {
    $sha256 = [Security.Cryptography.SHA256]::Create()
    $stream = $null
    try {
        $stream = [IO.File]::OpenRead($Path)
        return [BitConverter]::ToString($sha256.ComputeHash($stream)).Replace('-', '').ToLowerInvariant()
    }
    finally {
        if ($null -ne $stream) {
            $stream.Dispose()
        }
        $sha256.Dispose()
    }
}

function Get-OriginalStartTicks([string] $ServerDirectory, [int] $OriginalProcessId) {
    $process = [Diagnostics.Process]::GetProcessById($OriginalProcessId)
    try {
        $executable = [IO.Path]::GetFullPath((Join-Path $ServerDirectory 'sculith.exe'))
        if ([IO.Path]::GetFullPath($process.MainModule.FileName) -ine $executable) {
            throw 'The updating process does not own the installed Sculith executable.'
        }
        return $process.StartTime.ToUniversalTime().Ticks
    }
    finally {
        $process.Dispose()
    }
}

function Invoke-LaunchUpdate(
    [string] $ServerDirectory,
    [string] $InstalledRevision,
    [int] $OriginalProcessId
) {
    $revision = $InstalledRevision
    if (-not $revision) {
        $revision = Get-InstalledRevision $ServerDirectory
    }
    if ($revision -cnotmatch '\A[0-9a-f]{40}\z') {
        return
    }
    $update = Find-OfficialUpdate @(Get-OfficialReleases) $revision
    if ($null -eq $update) {
        return
    }
    $prompt = "Sculith $($update.Tag) is available. Install it now? [y/N]"
    $plugins = Join-Path $ServerDirectory 'plugins'
    if ([IO.Directory]::Exists($plugins)) {
        $nativePlugin = Get-ChildItem -LiteralPath $plugins -File -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -ieq '.dll' } | Select-Object -First 1
        if ($null -ne $nativePlugin) {
            $prompt = "Native Rust plugins may need a rebuild. Incompatible DLLs will not load.`r`n$prompt"
        }
    }
    $answer = [string] (Read-Host $prompt)
    if ($answer.Trim() -notmatch '\Ay(?:es)?\z') {
        return
    }

    $work = Join-Path ([IO.Path]::GetTempPath()) "sculith-download-$([guid]::NewGuid().ToString('N'))"
    [void] [IO.Directory]::CreateDirectory($work)
    $staged = $null
    try {
        $paths = foreach ($asset in $update.Assets) {
            $path = Join-Path $work $asset.name
            Save-OfficialAsset $asset $path
            $digest = Get-UpdateFileHash $path
            if ((Get-Item -LiteralPath $path).Length -ne $asset.size -or "sha256:$digest" -cne $asset.digest) {
                throw "Downloaded asset did not match GitHub metadata: $($asset.name)"
            }
            $path
        }

        if ($OriginalProcessId -eq 0) {
            & (Join-Path $PSScriptRoot 'update.ps1') -ArchivePath $paths[0] -ChecksumPath $paths[1] `
                -ServerDirectory $ServerDirectory -ExpectedRevision $update.Revision
            return
        }

        $startTicks = Get-OriginalStartTicks $ServerDirectory $OriginalProcessId
        $installedSha256 = Get-UpdateFileHash (Join-Path $ServerDirectory 'sculith.exe')
        $staged = & (Join-Path $PSScriptRoot 'update.ps1') -ArchivePath $paths[0] -ChecksumPath $paths[1] `
            -ServerDirectory $ServerDirectory -ExpectedRevision $update.Revision -StageOnly
        $stagedName = [IO.Path]::GetFileName($staged)
        $stagedSha256 = Get-UpdateFileHash $staged
        [IO.File]::WriteAllLines(
            (Join-Path $PSScriptRoot 'handoff.txt'),
            [string[]] @($stagedName, $startTicks.ToString([Globalization.CultureInfo]::InvariantCulture),
                $installedSha256, $stagedSha256),
            [Text.Encoding]::ASCII
        )
        $staged = $null
        return $true
    }
    finally {
        if ($null -ne $staged) {
            Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
        }
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    if (-not [Environment]::UserInteractive -or [Console]::IsInputRedirected -or [Console]::IsOutputRedirected) {
        exit 18
    }

    try {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor `
            [Net.SecurityProtocolType]::Tls12
        if ($OriginalProcessId -gt 0) {
            if (Invoke-LaunchUpdate $ServerDirectory $InstalledRevision $OriginalProcessId) {
                exit 17
            }
        }
        else {
            Invoke-LaunchUpdate $ServerDirectory
        }
    }
    catch {
        Write-Warning 'The Sculith update could not be completed. Starting the installed server.'
    }
}
