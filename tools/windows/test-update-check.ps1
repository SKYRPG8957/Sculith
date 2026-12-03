#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Extracted,
    [Parameter(Mandatory)] [string] $Archive,
    [Parameter(Mandatory)] [string] $Revision,
    [Parameter(Mandatory)] [string] $Work
)

. (Join-Path $Extracted 'check-update.ps1')
if ((Get-InstalledRevision $Extracted) -cne $Revision) {
    throw 'The launcher could not read the packaged executable revision.'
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
if ($null -eq $selected -or $selected.Tag -cne $tag -or $selected.Assets[0].name -cne $name) {
    throw 'Expected to select alpha.10 over installed alpha.9 and the exact archive.'
}
if ($null -ne (Find-OfficialUpdate $script:releases $Revision) -or
    $null -ne (Find-OfficialUpdate $script:releases ('f' * 40))) {
    throw 'The launcher offered a downgrade or an update for an unknown build.'
}
$newer.draft = $true
if ($null -ne (Find-OfficialUpdate $script:releases $old)) {
    throw 'The launcher offered a draft release.'
}
$newer.draft = $false
$url = $newer.assets[0].browser_download_url
$newer.assets[0].browser_download_url = 'https://example.invalid/sculith.zip'
if ($null -ne (Find-OfficialUpdate $script:releases $old)) {
    throw 'The launcher offered assets outside the official release.'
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
function Get-InstalledRevision([string] $ServerDirectory) { $old }
function Get-OfficialReleases { $script:releases }
function Read-Host([string] $Prompt) { $script:response }
function Save-OfficialAsset($Asset, [string] $Path) {
    $script:downloadCount++
    Copy-Item -LiteralPath (Join-Path $assets $Asset.name) -Destination $Path
}

$server = Join-Path $Work 'launch update target'
[void] [IO.Directory]::CreateDirectory($server)
$exe = Join-Path $server 'sculith.exe'
$properties = Join-Path $server 'server.properties'
Set-Content -LiteralPath $exe -Value 'old sculith executable' -Encoding ascii
Set-Content -LiteralPath $properties -Value 'level-name=keep-me' -Encoding ascii
$oldDigest = Get-UpdateFileHash $exe
$settingsDigest = Get-UpdateFileHash $properties

Invoke-LaunchUpdate $server
if ($script:downloadCount -ne 0 -or (Get-UpdateFileHash $exe) -cne $oldDigest) {
    throw 'The launcher downloaded or installed an update without confirmation.'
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
$script:downloadCount = 0

Invoke-LaunchUpdate $server
$expected = Get-UpdateFileHash (Join-Path $Extracted 'sculith.exe')
$previous = @(Get-ChildItem -LiteralPath $server -File -Filter 'sculith-previous-*.exe')
if ($script:downloadCount -ne 2 -or (Get-UpdateFileHash $exe) -cne $expected -or
    (Get-UpdateFileHash $properties) -cne $settingsDigest -or
    $previous.Count -ne 1 -or (Get-UpdateFileHash $previous[0].FullName) -cne $oldDigest) {
    throw 'The confirmed update did not replace only the executable and retain its backup.'
}

Write-Output 'Windows launch update check passed stable and alpha selection, decline, checksum rejection and opt-in installation.'
