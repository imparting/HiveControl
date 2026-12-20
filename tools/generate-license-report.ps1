[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Root,
    [Parameter(Mandatory = $true)][string]$OutputDirectory,
    [Parameter(Mandatory = $true)][string]$Target
)

$ErrorActionPreference = 'Stop'
$rootPath = (Resolve-Path -LiteralPath $Root).Path
New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null
$metadataRaw = & cargo metadata --locked --format-version 1 --filter-platform $Target --manifest-path (Join-Path $rootPath 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed while generating dependency reports' }
$metadata = $metadataRaw | ConvertFrom-Json

$external = @($metadata.packages | Where-Object {
    $_.source -like 'registry+*' -or $_.source -like 'git+*'
} | Sort-Object name, version)
$missing = @($external | Where-Object { [string]::IsNullOrWhiteSpace($_.license) })
if ($missing.Count -gt 0) {
    throw "dependency license metadata missing for: $(($missing | ForEach-Object { "$($_.name)@$($_.version)" }) -join ', ')"
}

$timestamp = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
$inventoryPackages = foreach ($package in $external) {
    [ordered]@{
        name = $package.name
        version = $package.version
        license = $package.license
        source = $package.source
        repository = $package.repository
        authors = @($package.authors)
        copyleftOrWeakCopyleft = [bool]($package.license -match 'MPL|GPL|LGPL|AGPL')
    }
}
$copyleftReview = @($inventoryPackages | Where-Object { $_.copyleftOrWeakCopyleft })
$inventory = [ordered]@{
    format = 'HiveControl dependency license inventory'
    formatVersion = 1
    generatedAtUtc = $timestamp
    rustTarget = $Target
    packageCount = $inventoryPackages.Count
    missingLicenseCount = 0
    reviewRequiredCount = $copyleftReview.Count
    packages = @($inventoryPackages)
}
$inventoryJsonPath = Join-Path $OutputDirectory 'THIRD_PARTY_LICENSES.json'
[IO.File]::WriteAllText($inventoryJsonPath, ($inventory | ConvertTo-Json -Depth 8) + "`n", (New-Object Text.UTF8Encoding($false)))

$markdown = New-Object Text.StringBuilder
[void]$markdown.AppendLine('# Third-party dependency license inventory')
[void]$markdown.AppendLine()
[void]$markdown.AppendLine("Generated: $timestamp  ")
[void]$markdown.AppendLine("Rust target: $Target  ")
[void]$markdown.AppendLine("Packages: $($inventoryPackages.Count)")
[void]$markdown.AppendLine()
[void]$markdown.AppendLine('This inventory is generated from Cargo metadata for the shipped target graph.')
[void]$markdown.AppendLine('It supplements, and does not replace, THIRD_PARTY_NOTICES.md.')
[void]$markdown.AppendLine()
if ($copyleftReview.Count -gt 0) {
    [void]$markdown.AppendLine('## Licenses requiring legal review')
    [void]$markdown.AppendLine()
    [void]$markdown.AppendLine('The following expressions contain MPL, GPL, LGPL or AGPL terms:')
    [void]$markdown.AppendLine()
    [void]$markdown.AppendLine('| Package | Version | License |')
    [void]$markdown.AppendLine('|---|---|---|')
    foreach ($package in $copyleftReview) {
        [void]$markdown.AppendLine("| $($package.name) | $($package.version) | $($package.license) |")
    }
    [void]$markdown.AppendLine()
}
[void]$markdown.AppendLine('## Packages')
[void]$markdown.AppendLine()
[void]$markdown.AppendLine('| Package | Version | License |')
[void]$markdown.AppendLine('|---|---|---|')
foreach ($package in $inventoryPackages) {
    [void]$markdown.AppendLine("| $($package.name) | $($package.version) | $($package.license) |")
}
$inventoryMarkdownPath = Join-Path $OutputDirectory 'THIRD_PARTY_LICENSES.md'
[IO.File]::WriteAllText($inventoryMarkdownPath, $markdown.ToString(), (New-Object Text.UTF8Encoding($false)))

$appPackage = $metadata.packages | Where-Object { $_.name -eq 'hivecontrol' } | Select-Object -First 1
$appVersion = if ($appPackage) { $appPackage.version } else { '0.0.0' }
$refById = @{}
$components = foreach ($package in $external) {
    $reference = "pkg:cargo/$($package.name)@$($package.version)"
    $refById[$package.id] = $reference
    $licenseField = if ($package.license -match '(?i) (OR|AND|WITH) ' -or $package.license -match '^[A-Za-z0-9.+-]+$') {
        [ordered]@{ expression = $package.license }
    } else {
        [ordered]@{ license = [ordered]@{ name = $package.license } }
    }
    [ordered]@{
        type = 'library'
        'bom-ref' = $reference
        name = $package.name
        version = $package.version
        purl = $reference
        licenses = @($licenseField)
        externalReferences = if ($package.repository) { @([ordered]@{ type = 'vcs'; url = $package.repository }) } else { @() }
    }
}
$dependencies = foreach ($node in $metadata.resolve.nodes) {
    if (-not $refById.ContainsKey($node.id)) { continue }
    $depends = @($node.dependencies | Where-Object { $refById.ContainsKey($_) } | ForEach-Object { $refById[$_] } | Sort-Object -Unique)
    [ordered]@{ ref = $refById[$node.id]; dependsOn = $depends }
}
$sbom = [ordered]@{
    bomFormat = 'CycloneDX'
    specVersion = '1.5'
    serialNumber = 'urn:uuid:' + [guid]::NewGuid().ToString()
    version = 1
    metadata = [ordered]@{
        timestamp = $timestamp
        tools = @([ordered]@{ vendor = 'HiveControl'; name = 'tools/generate-license-report.ps1'; version = '1.0.0' })
        component = [ordered]@{
            type = 'application'
            'bom-ref' = "pkg:cargo/hivecontrol@$appVersion"
            name = 'hivecontrol'
            version = $appVersion
            purl = "pkg:cargo/hivecontrol@$appVersion"
        }
    }
    components = @($components)
    dependencies = @($dependencies)
}
$sbomPath = Join-Path $OutputDirectory 'HiveControl.cdx.json'
[IO.File]::WriteAllText($sbomPath, ($sbom | ConvertTo-Json -Depth 12) + "`n", (New-Object Text.UTF8Encoding($false)))

Write-Host ("Dependency reports: {0} packages, {1} license review item(s), Generated {2}" -f $inventoryPackages.Count, $copyleftReview.Count, $timestamp)
