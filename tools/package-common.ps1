$ErrorActionPreference = 'Stop'

function Get-HiveControlRoot {
    return (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
}

function Resolve-HiveControlTarget {
    param([string]$Requested = '')
    if (-not [string]::IsNullOrWhiteSpace($Requested)) { return $Requested.Trim() }
    if (-not [string]::IsNullOrWhiteSpace($env:HIVECONTROL_TARGET)) {
        return $env:HIVECONTROL_TARGET.Trim()
    }
    $hostLine = & rustc -vV | Where-Object { $_ -match '^host:\s+' } | Select-Object -First 1
    if (-not $hostLine) { throw 'unable to determine rustc host target' }
    return ($hostLine -replace '^host:\s+', '').Trim()
}

function Initialize-HiveControlBuildEnvironment {
    param([string]$Target)
    $installed = @(& rustup target list --installed)
    if ($LASTEXITCODE -ne 0) { throw 'rustup target list --installed failed' }
    if ($installed -notcontains $Target) {
        throw "Rust target $Target is not installed; run: rustup target add $Target"
    }

    if (-not [string]::IsNullOrWhiteSpace($env:GPUI_FXC_PATH)) {
        if (-not (Test-Path -LiteralPath $env:GPUI_FXC_PATH -PathType Leaf)) {
            throw "GPUI_FXC_PATH does not exist: $($env:GPUI_FXC_PATH)"
        }
        return
    }
    $fxc = Get-Command fxc.exe -ErrorAction SilentlyContinue
    if (-not $fxc) {
        $kitsRoot = "${env:ProgramFiles(x86)}\Windows Kits\10\bin"
        if (Test-Path -LiteralPath $kitsRoot) {
            $fxc = Get-ChildItem -LiteralPath $kitsRoot -Directory |
                Where-Object { $_.Name -match '^\d+(\.\d+){1,3}$' } |
                Sort-Object { [version]$_.Name } -Descending |
                ForEach-Object { Join-Path $_.FullName 'x64\fxc.exe' } |
                Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
                Select-Object -First 1
        }
    }
    if (-not $fxc) {
        throw 'fxc.exe not found; install the Windows SDK or set GPUI_FXC_PATH'
    }
    $env:GPUI_FXC_PATH = if ($fxc -is [string]) { $fxc } else { $fxc.Source }
}

function Get-HiveControlVersion {
    param([string]$Root)
    $metadata = & cargo metadata --no-deps --locked --format-version 1 --manifest-path (Join-Path $Root 'Cargo.toml') | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
    $package = $metadata.packages | Where-Object { $_.name -eq 'hivecontrol' } | Select-Object -First 1
    if (-not $package -or [string]::IsNullOrWhiteSpace($package.version)) {
        throw 'hivecontrol package version was not found in cargo metadata'
    }
    return $package.version
}

function Get-HiveControlCommitInfo {
    param([string]$Root)
    $commit = (& git -C $Root rev-parse HEAD).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'git rev-parse HEAD failed' }
    $dirty = [bool](& git -C $Root status --porcelain)
    return [PSCustomObject]@{ Commit = $commit; Dirty = $dirty }
}

function Assert-HiveControlKm04Hash {
    param([string]$Root)
    $km04 = Join-Path $Root 'third_party\km04\gbild64.dll'
    $expected = 'BF4AD1EBE8DDF168369F536663331A3658D9F75834444FAD435729FE1DE889EA'
    $actual = (Get-FileHash -LiteralPath $km04 -Algorithm SHA256).Hash
    if ($actual -ne $expected) {
        throw "unexpected gbild64.dll SHA-256: $actual"
    }
    return $km04
}

function Assert-HiveControlReleaseBinary {
    param(
        [string]$Path,
        [string]$Version
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "release executable not found: $Path"
    }

    # Release GPUI must embed precompiled shader bytes. If debug assertions are
    # accidentally enabled for gpui-pre-windows, shaders.hlsl is loaded at runtime
    # from the build machine's Cargo registry and portable copies fail elsewhere.
    $bytes = [IO.File]::ReadAllBytes($Path)
    $imageText = [Text.Encoding]::ASCII.GetString($bytes)
    foreach ($forbidden in @(
        'shaders.hlsl',
        'D3DCompileFromFile',
        'third_party/km04',
        'HiveControl\apps\hivecontrol'
    )) {
        if ($imageText.Contains($forbidden)) {
            throw "release executable contains build-machine/source dependency marker: $forbidden"
        }
    }
    if (-not $imageText.Contains('DXBC')) {
        throw 'release executable is missing embedded compiled DirectX shader data'
    }
    if (-not $imageText.Contains('setclientscreenresolution')) {
        throw 'release executable is missing embedded KM04 runtime data'
    }

    $fileVersion = [Diagnostics.FileVersionInfo]::GetVersionInfo($Path).FileVersion
    if ($fileVersion -ne $Version) {
        throw "release executable version mismatch: file=$fileVersion cargo=$Version"
    }
}

function Assert-HiveControlSignature {
    param([string]$Path)
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if ($signature.Status -ne 'Valid') {
        throw "artifact signature is not valid: $Path ($($signature.Status): $($signature.StatusMessage))"
    }
}

function Invoke-HiveControlSign {
    param([string]$Path)
    $certificate = $env:HIVECONTROL_SIGN_CERT
    if ([string]::IsNullOrWhiteSpace($certificate)) {
        return
    }
    if (-not (Test-Path -LiteralPath $certificate -PathType Leaf)) {
        throw "HIVECONTROL_SIGN_CERT does not exist: $certificate"
    }
    $signTool = if (-not [string]::IsNullOrWhiteSpace($env:HIVECONTROL_SIGNTOOL)) {
        $env:HIVECONTROL_SIGNTOOL
    } else {
        Get-Command signtool.exe -ErrorAction SilentlyContinue
    }
    if (-not $signTool) {
        throw 'HIVECONTROL_SIGN_CERT is set but signtool.exe was not found'
    }
    $signToolPath = if ($signTool -is [string]) { $signTool } else { $signTool.Source }
    $timestamp = if ([string]::IsNullOrWhiteSpace($env:HIVECONTROL_TIMESTAMP_URL)) {
        'http://timestamp.digicert.com'
    } else {
        $env:HIVECONTROL_TIMESTAMP_URL
    }
    $arguments = @('sign', '/fd', 'sha256', '/f', $certificate, '/tr', $timestamp, '/td', 'sha256')
    if (-not [string]::IsNullOrWhiteSpace($env:HIVECONTROL_SIGN_PASSWORD)) {
        $arguments += @('/p', $env:HIVECONTROL_SIGN_PASSWORD)
    }
    $arguments += $Path
    & $signToolPath @arguments
    if ($LASTEXITCODE -ne 0) {
        throw "signtool failed for $Path"
    }
}

function Write-HiveControlSha256Sums {
    param(
        [string]$OutputDirectory,
        [string[]]$FileNames,
        [string]$ChecksumFile = 'SHA256SUMS.txt'
    )
    $lines = foreach ($name in $FileNames) {
        $path = Join-Path $OutputDirectory $name
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "cannot checksum missing artifact: $path"
        }
        $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $name"
    }
    $target = Join-Path $OutputDirectory $ChecksumFile
    [IO.File]::WriteAllText($target, (($lines -join "`n") + "`n"), (New-Object Text.UTF8Encoding($false)))
}

function Write-HiveControlReleaseManifest {
    param(
        [string]$OutputDirectory,
        [string]$Version,
        [string]$Commit,
        [bool]$Dirty,
        [string]$Target,
        [string[]]$FileNames,
        [string]$ManifestFile = 'release-manifest.json'
    )
    $artifacts = foreach ($name in $FileNames) {
        $path = Join-Path $OutputDirectory $name
        $item = Get-Item -LiteralPath $path
        [ordered]@{
            file = $name
            size = $item.Length
            sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    }
    $manifest = [ordered]@{
        product = 'HiveControl'
        version = $Version
        gitCommit = $Commit
        gitDirty = $Dirty
        target = $Target
        generatedAtUtc = (Get-Date).ToUniversalTime().ToString('o')
        artifacts = @($artifacts)
    }
    $json = $manifest | ConvertTo-Json -Depth 6
    $path = Join-Path $OutputDirectory $ManifestFile
    [IO.File]::WriteAllText($path, $json + "`n", (New-Object Text.UTF8Encoding($false)))
}
