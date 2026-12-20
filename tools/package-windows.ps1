param(
    [switch]$SkipBuild,
    [switch]$SkipInstaller,
    [switch]$RequireSignature,
    [string]$Target = ''
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'package-common.ps1')
$root = Get-HiveControlRoot
Push-Location $root
try {
    $rustTarget = Resolve-HiveControlTarget -Requested $Target
    $version = Get-HiveControlVersion -Root $root
    $versionParts = ($version -split '[-+]', 2)[0] -split '\.'
    $fileVersionParts = @($versionParts + @('0', '0', '0', '0'))[0..3]
    $fileVersion = ($fileVersionParts -join '.')
    $commit = Get-HiveControlCommitInfo -Root $root
    $km04 = Assert-HiveControlKm04Hash -Root $root

    if (-not $SkipBuild) {
        Initialize-HiveControlBuildEnvironment -Target $rustTarget
        cargo build --release --locked --target $rustTarget -p hivecontrol
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }

    $source = Join-Path $root "target\$rustTarget\release\hivecontrol.exe"
    Assert-HiveControlReleaseBinary -Path $source -Version $version

    $dist = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force -Path $dist | Out-Null
    Copy-Item -LiteralPath $source -Destination (Join-Path $dist 'hivecontrol.exe') -Force
    Copy-Item -LiteralPath $km04 -Destination (Join-Path $dist 'gbild64.dll') -Force
    Copy-Item -LiteralPath (Join-Path $root 'THIRD_PARTY_NOTICES.md') -Destination $dist -Force
    & (Join-Path $PSScriptRoot 'generate-license-report.ps1') -Root $root -OutputDirectory $dist -Target $rustTarget
    Invoke-HiveControlSign -Path (Join-Path $dist 'hivecontrol.exe')

    $artifacts = @(
        'hivecontrol.exe',
        'gbild64.dll',
        'THIRD_PARTY_NOTICES.md',
        'THIRD_PARTY_LICENSES.json',
        'THIRD_PARTY_LICENSES.md',
        'HiveControl.cdx.json'
    )
    if (-not $SkipInstaller) {
        $makensis = if ($env:MAKENSIS_PATH -and (Test-Path -LiteralPath $env:MAKENSIS_PATH)) {
            $env:MAKENSIS_PATH
        } else {
            Get-Command makensis.exe -ErrorAction SilentlyContinue
        }
        if (-not $makensis) {
            $candidates = @(
                "${env:ProgramFiles(x86)}\NSIS\makensis.exe",
                "$env:ProgramFiles\NSIS\makensis.exe"
            )
            $makensis = $candidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
        }
        if (-not $makensis) {
            throw 'makensis.exe not found; install NSIS or pass -SkipInstaller'
        }
        $makensisPath = if ($makensis -is [string]) { $makensis } else { $makensis.Source }
        & $makensisPath "/DAPP_VERSION=$version" "/DAPP_FILE_VERSION=$fileVersion" 'installer\hivecontrol.nsi'
        if ($LASTEXITCODE -ne 0) { throw 'NSIS packaging failed' }

        $setup = 'HiveControl-Windows-x64-Setup.exe'
        $setupPath = Join-Path $dist $setup
        if (-not (Test-Path -LiteralPath $setupPath -PathType Leaf)) {
            throw "NSIS did not produce $setup"
        }
        $installerInfo = [Diagnostics.FileVersionInfo]::GetVersionInfo($setupPath)
        $actualParts = @(([string]$installerInfo.FileVersion).Split('.') + @('0', '0', '0', '0'))
        $expectedParts = @(([string]$fileVersion).Split('.') + @('0', '0', '0', '0'))
        $actualFileVersion = ($actualParts[0..3] -join '.')
        $expectedFileVersion = ($expectedParts[0..3] -join '.')
        if ($actualFileVersion -ne $expectedFileVersion) {
            throw "installer file version mismatch: file=$actualFileVersion expected=$expectedFileVersion"
        }
        if ($installerInfo.ProductVersion -ne $version) {
            throw "installer product version mismatch: file=$($installerInfo.ProductVersion) expected=$version"
        }
        Invoke-HiveControlSign -Path $setupPath
        $artifacts = @($setup) + $artifacts
    }

    if ($RequireSignature) {
        Assert-HiveControlSignature -Path (Join-Path $dist 'hivecontrol.exe')
        if (-not $SkipInstaller) {
            Assert-HiveControlSignature -Path (Join-Path $dist 'HiveControl-Windows-x64-Setup.exe')
        }
    }
    Write-HiveControlSha256Sums -OutputDirectory $dist -FileNames $artifacts
    Write-HiveControlReleaseManifest -OutputDirectory $dist -Version $version -Commit $commit.Commit -Dirty $commit.Dirty -Target $rustTarget -FileNames $artifacts
    Write-Host ("HiveControl {0} packaged for {1} ({2})" -f $version, $rustTarget, $commit.Commit)
    Write-Host ("Artifacts: {0}" -f ($artifacts -join ', '))
} finally {
    Pop-Location
}
