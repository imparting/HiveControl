param(
    [switch]$SkipBuild,
    [string]$OutputPath = ''
)

$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..')
Push-Location $root
try {
    $km04 = Join-Path $root 'third_party\km04\gbild64.dll'
    $expectedKm04Hash = 'BF4AD1EBE8DDF168369F536663331A3658D9F75834444FAD435729FE1DE889EA'
    $actualKm04Hash = (Get-FileHash -LiteralPath $km04 -Algorithm SHA256).Hash
    if ($actualKm04Hash -ne $expectedKm04Hash) {
        throw "unexpected gbild64.dll SHA-256: $actualKm04Hash"
    }

    if (-not $SkipBuild) {
        cargo build --release --locked --target x86_64-pc-windows-msvc -p hivecontrol
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }

    $source = Join-Path $root 'target\x86_64-pc-windows-msvc\release\hivecontrol.exe'
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
        throw 'release executable not found; run without -SkipBuild first'
    }

    # Release GPUI must embed precompiled shader bytes. If debug assertions are
    # accidentally enabled for gpui-pre-windows, shaders.hlsl is loaded at runtime
    # from the build machine's Cargo registry and portable copies fail elsewhere.
    $releaseImageText = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($source))
    foreach ($forbidden in @(
        'shaders.hlsl',
        'D3DCompileFromFile',
        'third_party/km04',
        'HiveControl\apps\hivecontrol'
    )) {
        if ($releaseImageText.Contains($forbidden)) {
            throw "release executable contains build-machine/source dependency marker: $forbidden"
        }
    }
    if (-not $releaseImageText.Contains('DXBC')) {
        throw 'release executable is missing embedded compiled DirectX shader data'
    }
    if (-not $releaseImageText.Contains('setclientscreenresolution')) {
        throw 'release executable is missing embedded KM04 runtime data'
    }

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

    $artifact = Get-Item -LiteralPath $destination
    $sizeMiB = $artifact.Length / 1MB
    Write-Host ("Onefile runtime: {0} ({1:N1} MiB)" -f $artifact.FullName, $sizeMiB)
} finally {
    Pop-Location
}