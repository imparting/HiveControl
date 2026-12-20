param(
    [switch]$SkipBuild,
    [switch]$RequireSignature,
    [string]$OutputPath = '',
    [string]$Target = ''
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'package-common.ps1')
$root = Get-HiveControlRoot
Push-Location $root
try {
    $rustTarget = Resolve-HiveControlTarget -Requested $Target
    $version = Get-HiveControlVersion -Root $root
    $commit = Get-HiveControlCommitInfo -Root $root
    $null = Assert-HiveControlKm04Hash -Root $root

    if (-not $SkipBuild) {
        Initialize-HiveControlBuildEnvironment -Target $rustTarget
        cargo build --release --locked --target $rustTarget -p hivecontrol
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }

    $source = Join-Path $root "target\$rustTarget\release\hivecontrol.exe"
    Assert-HiveControlReleaseBinary -Path $source -Version $version

    $destination = if ([string]::IsNullOrWhiteSpace($OutputPath)) {
        Join-Path $root 'dist\HiveControl-Windows-x64-OneFile.exe'
    } elseif ([IO.Path]::IsPathRooted($OutputPath)) {
        $OutputPath
    } else {
        Join-Path $root $OutputPath
    }
    $outputDirectory = Split-Path -Parent $destination
    if ($outputDirectory) {
        New-Item -ItemType Directory -Force -Path $outputDirectory | Out-Null
    }
    Copy-Item -LiteralPath $source -Destination $destination -Force
    Invoke-HiveControlSign -Path $destination
    if ($RequireSignature) {
        Assert-HiveControlSignature -Path $destination
    }
    $notice = Join-Path $root 'THIRD_PARTY_NOTICES.md'
    if ($outputDirectory) {
        Copy-Item -LiteralPath $notice -Destination $outputDirectory -Force
    }
    & (Join-Path $PSScriptRoot 'generate-license-report.ps1') -Root $root -OutputDirectory $outputDirectory -Target $rustTarget

    $name = Split-Path -Leaf $destination
    $reportFiles = @($name, 'THIRD_PARTY_NOTICES.md', 'THIRD_PARTY_LICENSES.json', 'THIRD_PARTY_LICENSES.md', 'HiveControl.cdx.json')
    Write-HiveControlSha256Sums -OutputDirectory $outputDirectory -FileNames @($name) -ChecksumFile ("$name.sha256")
    Write-HiveControlReleaseManifest -OutputDirectory $outputDirectory -Version $version -Commit $commit.Commit -Dirty $commit.Dirty -Target $rustTarget -FileNames $reportFiles -ManifestFile 'onefile-manifest.json'

    $artifact = Get-Item -LiteralPath $destination
    $sizeMiB = $artifact.Length / 1MB
    Write-Host ("Onefile runtime: {0} ({1:N1} MiB, version {2}, {3})" -f $artifact.FullName, $sizeMiB, $version, $rustTarget)
} finally {
    Pop-Location
}
