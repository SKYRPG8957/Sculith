#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Extracted,
    [Parameter(Mandatory)] [string] $Archive,
    [Parameter(Mandatory)] [string] $Revision,
    [Parameter(Mandatory)] [string] $Work
)

. (Join-Path $PSScriptRoot 'check-update.ps1')
if ((Get-InstalledRevision $Extracted) -cne $Revision) {
    throw 'The startup updater could not read the packaged executable revision.'
}

$old = '0' * 40
$tag = 'v0.2.2-alpha.10'
$assets = Join-Path $Work 'official asset fixture'
[void] [IO.Directory]::CreateDirectory($assets)
$name = [IO.Path]::GetFileName($Archive)
$digest = Get-UpdateFileHash $Archive
Copy-Item -LiteralPath $Archive -Destination (Join-Path $assets $name)
Set-Content -LiteralPath (Join-Path $assets "$name.sha256") -Value "$digest  $name" -Encoding ascii
$assetRecords = foreach ($file in Get-ChildItem -LiteralPath $assets -File) {
    [pscustomobject] @{
        name = $file.Name
        state = 'uploaded'
        size = $file.Length
        digest = 'sha256:' + (Get-UpdateFileHash $file.FullName)
        browser_download_url = "https://github.com/SKYRPG8957/Sculith/releases/download/$tag/$($file.Name)"
    }
}
$older = [pscustomobject] @{
    tag_name = 'v0.2.2-alpha.9'
    target_commitish = $old
    draft = $false
    prerelease = $true
    published_at = '2026-01-01T00:00:00Z'
    assets = @()
}
$newer = [pscustomobject] @{
    tag_name = $tag
    target_commitish = $Revision
    draft = $false
    prerelease = $true
    published_at = '2026-01-02T00:00:00Z'
    assets = @($assetRecords)
}
$script:releases = @($newer, $older)
$selected = Find-OfficialUpdate $script:releases $old
if ($null -eq $selected -or $selected.Tag -cne $tag -or $selected.Assets[0].name -cne $name -or
    $selected.Revision -cne $Revision) {
    throw 'Expected to select alpha.10 over installed alpha.9 and the exact archive.'
}
if ($null -ne (Find-OfficialUpdate $script:releases $Revision) -or
    $null -ne (Find-OfficialUpdate $script:releases ('f' * 40))) {
    throw 'The startup updater offered a downgrade or an update for an unknown build.'
}
$newer.draft = $true
if ($null -ne (Find-OfficialUpdate $script:releases $old)) {
    throw 'The startup updater offered a draft release.'
}
$newer.draft = $false
$url = $newer.assets[0].browser_download_url
$newer.assets[0].browser_download_url = 'https://example.invalid/sculith.zip'
if ($null -ne (Find-OfficialUpdate $script:releases $old)) {
    throw 'The startup updater offered assets outside the official release.'
}
$newer.assets[0].browser_download_url = $url

function New-CatalogRelease([string] $Tag, [string] $TargetRevision, [bool] $Prerelease) {
    $archiveName = "sculith-windows-x64-$($TargetRevision.Substring(0, 12)).zip"
    $baseUrl = "https://github.com/SKYRPG8957/Sculith/releases/download/$Tag"
    $records = @(
        [pscustomobject] @{
            name = $archiveName
            state = 'uploaded'
            size = 2048
            digest = 'sha256:' + ('1' * 64)
            browser_download_url = "$baseUrl/$archiveName"
        }
        [pscustomobject] @{
            name = "$archiveName.sha256"
            state = 'uploaded'
            size = 66 + $archiveName.Length
            digest = 'sha256:' + ('2' * 64)
            browser_download_url = "$baseUrl/$archiveName.sha256"
        }
    )
    [pscustomobject] @{
        tag_name = $Tag
        target_commitish = $TargetRevision
        draft = $false
        prerelease = $Prerelease
        published_at = '2026-01-02T00:00:00Z'
        assets = $records
    }
}

function Assert-CatalogSelection([object[]] $Releases, [string] $InstalledRevision, $Expected, [string] $Case) {
    $actual = Find-OfficialUpdate $Releases $InstalledRevision
    $actualTag = if ($null -ne $actual) { $actual.Tag } else { '<none>' }
    $expectedTag = if ($null -ne $Expected) { $Expected.tag_name } else { '<none>' }
    if ($actualTag -cne $expectedTag) {
        throw "${Case}: expected $expectedTag, got $actualTag."
    }
    if ($null -ne $Expected -and (
        $actual.Assets.Count -ne 2 -or $actual.Assets[0].name -cne $Expected.assets[0].name -or
        $actual.Assets[1].name -cne $Expected.assets[1].name)) {
        throw "${Case}: selected the wrong archive or checksum."
    }
}

$sameBaseStable = New-CatalogRelease 'v0.2.2' ('1' * 40) $false
$newerStable = New-CatalogRelease 'v0.2.3' ('2' * 40) $false
$futureAlpha = New-CatalogRelease 'v0.3.0-alpha.1' ('3' * 40) $true
$olderStable = New-CatalogRelease 'v0.2.1' ('4' * 40) $false
$draftStable = New-CatalogRelease 'v0.2.4' ('5' * 40) $false
$draftStable.draft = $true
$wrongStableFlag = New-CatalogRelease 'v0.2.5' ('6' * 40) $true
$wrongAlphaFlag = New-CatalogRelease 'v0.3.1-alpha.1' ('7' * 40) $false
$invalidStableAssets = New-CatalogRelease 'v0.2.6' ('8' * 40) $false
$invalidStableAssets.assets[1].state = 'new'

Assert-CatalogSelection @($older, $futureAlpha, $newer, $sameBaseStable) $old $sameBaseStable 'alpha to same-base stable'
Assert-CatalogSelection @($newer, $sameBaseStable, $futureAlpha, $older, $newerStable) $old $newerStable 'alpha to newest stable'
Assert-CatalogSelection @($olderStable, $draftStable, $wrongStableFlag, $wrongAlphaFlag, $invalidStableAssets, $newer, $older) `
    $old $newer 'alpha fallback after ineligible stable releases'
Assert-CatalogSelection @($futureAlpha, $sameBaseStable, $olderStable, $newerStable) `
    $sameBaseStable.target_commitish $newerStable 'stable to newest stable'
Assert-CatalogSelection @($wrongStableFlag, $draftStable, $futureAlpha, $newer, $newerStable, $sameBaseStable, $olderStable) `
    $newerStable.target_commitish $null 'stable refuses alpha, older stable, draft and mismatched flags'

$sameBinaryStable = New-CatalogRelease 'v0.2.2' $old $false
$sameBinaryAlpha = New-CatalogRelease 'v0.3.1-alpha.1' $old $true
Assert-CatalogSelection @($older, $sameBinaryStable, $newer, $futureAlpha) $old $null 'same-binary stable promotion'
Assert-CatalogSelection @($older, $sameBinaryAlpha) $old $null 'same-binary alpha retag'
Assert-CatalogSelection @($newerStable, $sameBinaryStable, $older, $futureAlpha) `
    $old $newerStable 'installed stable and alpha aliases retain stable channel'
Assert-CatalogSelection @($sameBinaryStable, $sameBinaryAlpha, $newerStable) `
    $old $null 'installed aliases retain the highest version'

$script:downloadCount = 0
$script:response = ''
$script:lastPrompt = ''
function Get-InstalledRevision([string] $ServerDirectory) { $old }
function Get-OfficialReleases { $script:releases }
function Read-Host([string] $Prompt) {
    $script:lastPrompt = $Prompt
    $script:response
}
function Save-OfficialAsset($Asset, [string] $Path) {
    $script:downloadCount++
    Copy-Item -LiteralPath (Join-Path $assets $Asset.name) -Destination $Path
}

$server = Join-Path $Work 'startup update target'
[void] [IO.Directory]::CreateDirectory($server)
$exe = Join-Path $server 'sculith.exe'
$properties = Join-Path $server 'server.properties'
Set-Content -LiteralPath $exe -Value 'old sculith executable' -Encoding ascii
Set-Content -LiteralPath $properties -Value 'level-name=keep-me' -Encoding ascii
$oldDigest = Get-UpdateFileHash $exe
$settingsDigest = Get-UpdateFileHash $properties

$plainPrompt = "Sculith $tag is available. Install it now? [y/N]"
if ($null -ne (Invoke-LaunchUpdate $server) -or $script:lastPrompt -cne $plainPrompt -or
    $script:downloadCount -ne 0 -or (Get-UpdateFileHash $exe) -cne $oldDigest) {
    throw 'An empty response should keep the installed server without downloading an update.'
}

$plugins = Join-Path $server 'plugins'
[void] [IO.Directory]::CreateDirectory((Join-Path $plugins 'data'))
foreach ($file in @('example.wasm', 'old.dll.deactivated', 'data/helper.dll')) {
    Set-Content -LiteralPath (Join-Path $plugins $file) -Value 'plugin fixture' -Encoding ascii
}
$script:response = 'n'
$script:lastPrompt = ''
if ($null -ne (Invoke-LaunchUpdate $server) -or $script:lastPrompt -cne $plainPrompt) {
    throw 'Only top-level native plugin files should trigger a rebuild notice.'
}
$native = Join-Path $plugins 'example.DLL'
Set-Content -LiteralPath $native -Value 'keep native plugin' -Encoding ascii
$nativeDigest = Get-UpdateFileHash $native
if ($null -ne (Invoke-LaunchUpdate $server) -or $script:lastPrompt -notmatch '^Native Rust plugins .*rebuild' -or
    -not $script:lastPrompt.EndsWith($plainPrompt) -or $script:downloadCount -ne 0 -or
    (Get-UpdateFileHash $native) -cne $nativeDigest -or (Get-UpdateFileHash $exe) -cne $oldDigest) {
    throw 'Declining after the native plugin notice must leave the server and DLL untouched.'
}

$script:response = 'y'
$metadataDigest = $newer.assets[0].digest
$newer.assets[0].digest = 'sha256:' + ('0' * 64)
$rejected = $false
try {
    Invoke-LaunchUpdate $server
}
catch {
    $rejected = $_.Exception.Message -like 'Downloaded asset did not match GitHub metadata:*'
}
if (-not $rejected -or (Get-UpdateFileHash $exe) -cne $oldDigest) {
    throw 'A failed download damaged the current executable.'
}
$newer.assets[0].digest = $metadataDigest

# A verified archive may still contain the wrong build, or require a pack the
# operator has not installed. Neither case may reach the replacement step.
function Test-RejectedCandidate([string] $Kind, [string] $Expected, [string] $Settings, [string] $Message) {
    $target = Join-Path $Work "unusable candidate $Kind"
    [void] [IO.Directory]::CreateDirectory((Join-Path $target 'world'))
    $files = @{
        'sculith.exe' = 'keep installed server'
        'server.properties' = $Settings
        'world/level.dat' = 'keep saved world'
    }
    $before = @{}
    foreach ($path in $files.Keys) {
        $item = Join-Path $target $path
        [IO.File]::WriteAllText($item, $files[$path], [Text.Encoding]::ASCII)
        $before[$path] = Get-UpdateFileHash $item
    }
    $failed = $false
    try {
        & (Join-Path $PSScriptRoot 'update.ps1') -ServerDirectory $target -ExpectedRevision $Expected `
            -ArchivePath (Join-Path $assets $name) -ChecksumPath (Join-Path $assets "$name.sha256") -StageOnly
    }
    catch {
        if (-not $_.Exception.Message.StartsWith($Message)) { throw }
        $failed = $true
    }
    if (-not $failed -or @(Get-ChildItem -Force -Recurse -LiteralPath $target).Count -ne 4) {
        throw "Failed to reject or clean up the $Kind candidate."
    }
    foreach ($path in $files.Keys) {
        if ((Get-UpdateFileHash (Join-Path $target $path)) -cne $before[$path]) {
            throw "The $Kind candidate modified $path."
        }
    }
}
Test-RejectedCandidate 'revision' $old 'level-name=world' 'Unexpected Sculith build revision'
Test-RejectedCandidate 'pack' $Revision 'vanilla-modules=all' 'Sculith update settings check failed'

$script:downloadCount = 0

Invoke-LaunchUpdate $server
$expected = Get-UpdateFileHash (Join-Path $Extracted 'sculith.exe')
$previous = @(Get-ChildItem -LiteralPath $server -File -Filter 'sculith-previous-*.exe')
if ($script:downloadCount -ne 2 -or (Get-UpdateFileHash $exe) -cne $expected -or
    (Get-UpdateFileHash $properties) -cne $settingsDigest -or (Get-UpdateFileHash $native) -cne $nativeDigest -or
    $previous.Count -ne 1 -or (Get-UpdateFileHash $previous[0].FullName) -cne $oldDigest) {
    throw 'The confirmed update did not replace only the executable and retain its backup.'
}

function Test-StartupHandoff([bool] $FailRestart) {
    $label = if ($FailRestart) { 'rollback' } else { 'replacement' }
    $directory = Join-Path $Work "startup handoff $label"
    [void] [IO.Directory]::CreateDirectory($directory)
    $installed = Join-Path $directory 'sculith.exe'
    $configuration = Join-Path $directory 'server.properties'
    Set-Content -LiteralPath $installed -Value 'old sculith executable' -Encoding ascii
    Set-Content -LiteralPath $configuration -Value 'level-name=keep-me' -Encoding ascii
    $installedHash = Get-UpdateFileHash $installed
    $configurationHash = Get-UpdateFileHash $configuration
    $replacementHash = Get-UpdateFileHash (Join-Path $Extracted 'sculith.exe')
    $stageArgs = @{
        ArchivePath = $Archive
        ChecksumPath = Join-Path $assets "$name.sha256"
        ServerDirectory = $directory
        StageOnly = $true
    }
    $staged = & (Join-Path $PSScriptRoot 'update.ps1') @stageArgs
    if ($staged -isnot [string] -or (Split-Path -Parent $staged) -ne $directory -or
        (Get-UpdateFileHash $staged) -cne $replacementHash -or (Get-UpdateFileHash $installed) -cne $installedHash) {
        throw 'Startup staging modified the installed executable or produced the wrong replacement.'
    }

    $release = Join-Path $Work "handoff-$label.release"
    $escapedRelease = $release.Replace("'", "''")
    $holdScript = "`$limit = [DateTime]::UtcNow.AddSeconds(60); while (-not [IO.File]::Exists('$escapedRelease') -and [DateTime]::UtcNow -lt `$limit) { Start-Sleep -Milliseconds 50 }"
    $encodedHold = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($holdScript))
    $powershell = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $hold = [Diagnostics.ProcessStartInfo]::new(
        $powershell,
        "-NoLogo -NoProfile -NonInteractive -EncodedCommand $encodedHold"
    )
    $hold.UseShellExecute = $false
    $hold.CreateNoWindow = $true
    $hold.RedirectStandardOutput = $true
    $hold.RedirectStandardError = $true
    $hold.WorkingDirectory = $directory
    $original = [Diagnostics.Process]::Start($hold)
    if ($null -eq $original) {
        throw 'Could not start the private handoff wait fixture.'
    }
    $originalStdout = $original.StandardOutput.ReadToEndAsync()
    $originalStderr = $original.StandardError.ReadToEndAsync()

    $job = $null
    try {
        $ready = Join-Path $Work "handoff-$label.ready"
        $launches = Join-Path $Work "handoff-$label.launches"
        $apply = Join-Path $PSScriptRoot 'apply-launch-update.ps1'
        $startTicks = $original.StartTime.ToUniversalTime().Ticks
        $job = Start-Job -ArgumentList @(
            $apply, $directory, $staged, $original.Id,
            $startTicks, $installedHash, $replacementHash, $ready, $launches, $FailRestart, $Revision
        ) -ScriptBlock {
            param($Apply, $Target, $Staged, $ProcessId, $StartTicks, $OldHash, $NewHash,
                $Ready, $Launches, $FailRestart, $Revision)
            . $Apply

            function Start-InstalledServer([string] $Executable, [string] $ServerDirectory) {
                if ($Executable -ne (Join-Path $Target 'sculith.exe') -or $ServerDirectory -ne $Target) {
                    throw 'The apply helper tried to start a different executable or directory.'
                }
                $hash = (Get-FileHash -LiteralPath $Executable -Algorithm SHA256).Hash.ToLowerInvariant()
                Add-Content -LiteralPath $Launches -Value $hash -Encoding ascii
                if ($FailRestart -and $hash -ceq $NewHash) {
                    throw 'Simulated failure to create the updated server process.'
                }
                if (-not $FailRestart) {
                    $actual = (& $Executable --build-revision | Out-String).Trim()
                    if ($LASTEXITCODE -ne 0 -or $actual -cne $Revision) {
                        throw 'Restart target did not report the packaged revision.'
                    }
                }
            }

            [void] [IO.File]::Create($Ready).Dispose()
            $applyArgs = @{
                ServerDirectory = $Target
                StagedExecutable = $Staged
                OriginalProcessId = $ProcessId
                OriginalStartTicks = $StartTicks
                InstalledSha256 = $OldHash
                StagedSha256 = $NewHash
            }
            Invoke-ApplyLaunchUpdate @applyArgs
        }
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while (-not (Test-Path -LiteralPath $ready)) {
            if ($job.State -in @('Failed', 'Stopped', 'Completed') -or [DateTime]::UtcNow -ge $deadline) {
                Receive-Job -Job $job -Keep
                throw "The apply helper did not reach the handoff fixture. Job state: $($job.State)."
            }
            Start-Sleep -Milliseconds 50
        }
        Start-Sleep -Milliseconds 350
        if ($original.HasExited -or $job.State -ne 'Running' -or (Test-Path -LiteralPath $launches) -or
            (Get-UpdateFileHash $installed) -cne $installedHash) {
            Receive-Job -Job $job -Keep
            $detail = ''
            if ($original.HasExited) {
                $outText = if ($originalStdout.Wait(1000)) { $originalStdout.Result } else { '' }
                $errText = if ($originalStderr.Wait(1000)) { $originalStderr.Result } else { '' }
                $detail = " ExitCode: $($original.ExitCode). Stdout: $outText Stderr: $errText"
            }
            throw "Startup handoff ran out of order. Original exited: $($original.HasExited). Job state: $($job.State).$detail"
        }
        [void] [IO.File]::Create($release).Dispose()
        if (-not $original.WaitForExit(10000)) {
            throw 'The original process did not exit.'
        }
        if ($null -eq (Wait-Job -Job $job -Timeout 25)) {
            throw 'The apply helper did not finish after the original process exited.'
        }
        Receive-Job -Job $job
        if ($job.State -ne 'Completed') {
            throw "The apply helper exited in state $($job.State)."
        }
    }
    finally {
        if ($null -ne $job) {
            Remove-Job -Job $job -Force
        }
        try {
            if (-not $original.HasExited) {
                $original.Kill()
                [void] $original.WaitForExit(5000)
            }
        }
        finally {
            $original.Dispose()
        }
    }

    $seen = @(Get-Content -LiteralPath $launches)
    $backup = @(Get-ChildItem -LiteralPath $directory -File -Filter 'sculith-previous-*.exe')
    if ((Get-UpdateFileHash $configuration) -cne $configurationHash -or (Test-Path -LiteralPath $staged)) {
        throw 'Startup apply changed the settings or left the prepared executable behind.'
    }
    if ($FailRestart) {
        if ($seen.Count -ne 2 -or $seen[0] -cne $replacementHash -or $seen[1] -cne $installedHash -or
            (Get-UpdateFileHash $installed) -cne $installedHash) {
            throw 'The failed restart did not restore and relaunch the original executable.'
        }
    } elseif ($seen.Count -ne 1 -or $seen[0] -cne $replacementHash -or
        (Get-UpdateFileHash $installed) -cne $replacementHash -or $backup.Count -ne 1 -or
        (Get-UpdateFileHash $backup[0].FullName) -cne $installedHash) {
        throw 'Startup did not replace and relaunch the executable while retaining its backup.'
    }
}

Test-StartupHandoff $false
Test-StartupHandoff $true
Write-Output 'Windows startup update check passed catalog selection, decline, checksum rejection, handoff, and rollback.'
