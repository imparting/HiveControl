param(
    [switch]$SkipBuild,
    [switch]$SkipInstaller
)

$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..')
Push-Location $root
try {
    if (-not $SkipBuild) {
        cargo build --release --locked --target x86_64-pc-windows-msvc -p hivecontrol
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    }

    $km04 = Join-Path $root 'third_party\km04\gbild64.dll'
    $expectedKkm04Hash = 'BF4AD1EBE8DDF168369F536663331A3658D9F75834444FAD435729FE1DE889EA'
    $actualKkm04Hash = (Get-FileHash -LiteralPath $km04 -Algorithm SHA256).Hash
    if ($actualKkm04Hash -ne $expectedKkm04Hash) {
        throw "unexpected gbild64.dll SHA-256: $actualKkm04Hash"
    }

    $dist = Join-Path $root 'dist'
    New-Item -ItemType Directory -Force -Path $dist | Out-Null
    Copy-Item 'target\x86_64-pc-windows-msvc\release\hivecontrol.exe' $dist -Force
    Copy-Item 'third_party\km04\gbild64.dll' $dist -Force
    Copy-Item 'THIRD_PARTY_NOTICES.md' $dist -Force

    if (-not $SkipInstaller) {
        $makensis = if ($env:MAKENSIS_PATH -and (Test-Path -LiteralPath $env:MAKENSIS_PATH)) { $env:MAKENSIS_PATH } else { Get-Command makensis.exe -ErrorAction SilentlyContinue }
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
        & $makensis 'installer\hivecontrol.nsi'
        if ($LASTEXITCODE -ne 0) { throw 'NSIS packaging failed' }
    }
} finally {
    Pop-Location
}
