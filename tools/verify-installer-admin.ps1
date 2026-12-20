<#
.SYNOPSIS
Admin acceptance test for the HiveControl Windows installer.

.DESCRIPTION
Must be run from an elevated PowerShell session on a clean, interactive
Windows 10 22H2 or Windows 11 x64 test VM. The script performs a fresh
install, validates service/firewall/config/ACL/version state, enables the
Agent to verify session-worker launch, re-runs the installer to test upgrade
and configuration preservation, then silently uninstalls and verifies cleanup.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$InstallerPath,

    [string]$UpgradeInstallerPath = '',
    [string]$ExpectedVersion = '',
    [switch]$RequireSignature,
    [switch]$SkipWorkerLaunch,
    [switch]$KeepInstalled
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'package-common.ps1')

function Assert-Condition {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Get-PaddedVersion {
    param([string]$Version)
    $parts = @($Version.Split('.') + @('0', '0', '0', '0'))
    return ($parts[0..3] -join '.')
}

function Invoke-SilentExecutable {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Label,
        [string]$Arguments = ''
    )
    $process = if ([string]::IsNullOrWhiteSpace($Arguments)) {
        Start-Process -FilePath $Path -WindowStyle Hidden -Wait -PassThru
    } else {
        Start-Process -FilePath $Path -ArgumentList $Arguments -WindowStyle Hidden -Wait -PassThru
    }
    Assert-Condition ($process.ExitCode -eq 0) "$Label failed with exit code $($process.ExitCode)"
}

function Wait-ForCondition {
    param(
        [Parameter(Mandatory = $true)][scriptblock]$Condition,
        [Parameter(Mandatory = $true)][string]$Description,
        [int]$TimeoutSeconds = 20
    )
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    do {
        if (& $Condition) { return }
        Start-Sleep -Milliseconds 500
    } while ((Get-Date) -lt $deadline)
    throw "timed out waiting for $Description"
}

function Get-RegistryInstallDir {
    $key = Get-ItemProperty -Path 'HKLM:\Software\HiveControl' -ErrorAction SilentlyContinue
    if ($key -and -not [string]::IsNullOrWhiteSpace($key.InstallDir)) {
        return $key.InstallDir
    }
    return (Join-Path $env:ProgramFiles 'HiveControl')
}

function Assert-FirewallRule {
    param(
        [string]$DisplayName,
        [string]$Protocol,
        [string]$LocalPort,
        [string]$ProgramPath
    )
    $rule = Get-NetFirewallRule -DisplayName $DisplayName -ErrorAction Stop | Select-Object -First 1
    Assert-Condition ($null -ne $rule) "firewall rule missing: $DisplayName"
    Assert-Condition ($rule.Enabled.ToString() -eq 'True') "firewall rule disabled: $DisplayName"
    Assert-Condition ($rule.Direction.ToString() -eq 'Inbound') "firewall rule is not inbound: $DisplayName"
    Assert-Condition ($rule.Action.ToString() -eq 'Allow') "firewall rule does not allow: $DisplayName"
    $profile = $rule.Profile.ToString()
    Assert-Condition ($profile -match 'Domain' -and $profile -match 'Private') "firewall profile mismatch for $($DisplayName): $profile"
    Assert-Condition ($profile -notmatch 'Public') "firewall rule unexpectedly allows Public profile: $DisplayName"

    $portFilter = Get-NetFirewallPortFilter -AssociatedNetFirewallRule $rule
    Assert-Condition ($portFilter.Protocol -eq $Protocol) "firewall protocol mismatch for $DisplayName"
    $ports = @($portFilter.LocalPort)
    Assert-Condition ($ports -contains $LocalPort) "firewall port mismatch for $($DisplayName): $($ports -join ',')"

    $appFilter = Get-NetFirewallApplicationFilter -AssociatedNetFirewallRule $rule
    Assert-Condition ([string]::Equals($appFilter.Program, $ProgramPath, [StringComparison]::OrdinalIgnoreCase)) "firewall program mismatch for $($DisplayName): $($appFilter.Program)"
}

function Get-SidAccess {
    param([string]$Path)
    $acl = Get-Acl -LiteralPath $Path
    $entries = foreach ($entry in $acl.Access) {
        $sid = $entry.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value
        [PSCustomObject]@{
            Sid = $sid
            Rights = $entry.FileSystemRights.ToString()
            Type = $entry.AccessControlType.ToString()
        }
    }
    return [PSCustomObject]@{ Acl = $acl; Entries = @($entries) }
}

function Assert-ProtectedAgentConfigAcl {
    param([string]$Path)
    $result = Get-SidAccess -Path $Path
    Assert-Condition ($result.Acl.AreAccessRulesProtected) "agent.json DACL is not protected: $Path"
    $sids = @($result.Entries | ForEach-Object Sid)
    Assert-Condition ($sids -contains 'S-1-5-18') 'agent.json is missing SYSTEM access'
    Assert-Condition ($sids -contains 'S-1-5-32-544') 'agent.json is missing Administrators access'
    foreach ($forbidden in @('S-1-5-32-545', 'S-1-5-11', 'S-1-1-0')) {
        Assert-Condition ($sids -notcontains $forbidden) "agent.json grants access to forbidden SID $forbidden"
    }
}

function Assert-ServiceAndFiles {
    param([string]$InstallDir, [string]$Version)
    $exe = Join-Path $InstallDir 'hivecontrol.exe'
    foreach ($name in @('hivecontrol.exe', 'gbild64.dll', 'THIRD_PARTY_NOTICES.md', 'uninstall.exe')) {
        Assert-Condition (Test-Path -LiteralPath (Join-Path $InstallDir $name) -PathType Leaf) "installed file missing: $name"
    }
    $actual = [Diagnostics.FileVersionInfo]::GetVersionInfo($exe).FileVersion
    Assert-Condition ((Get-PaddedVersion $actual) -eq (Get-PaddedVersion $Version)) "installed EXE version mismatch: file=$actual expected=$Version"

    Wait-ForCondition -Description 'HiveControlAgent service to run' -Condition {
        $svc = Get-Service -Name HiveControlAgent -ErrorAction SilentlyContinue
        $null -ne $svc -and $svc.Status -eq 'Running'
    }
    $cim = Get-CimInstance Win32_Service -Filter "Name='HiveControlAgent'"
    Assert-Condition ($null -ne $cim) 'HiveControlAgent service registration missing'
    Assert-Condition ($cim.StartMode -eq 'Auto') "HiveControlAgent StartMode is $($cim.StartMode), expected Auto"
    Assert-Condition ($cim.PathName -match [regex]::Escape($exe)) 'service binary path does not reference installed EXE'
    Assert-Condition ($cim.PathName -match '(?i)\bservice\b|" service"') 'service binary path is missing the service argument'

    $failureText = (& sc.exe qfailure HiveControlAgent 2>&1 | Out-String)
    Assert-Condition ($LASTEXITCODE -eq 0) 'sc.exe qfailure failed'
    Assert-Condition ($failureText -match '5000' -and $failureText -match '10000') 'service recovery actions were not configured'

    $uninstall = Get-ItemProperty -Path 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl'
    Assert-Condition ($uninstall.DisplayVersion -eq $Version) "ARP DisplayVersion mismatch: $($uninstall.DisplayVersion)"
    Assert-Condition ($uninstall.InstallLocation -ieq $InstallDir) 'ARP InstallLocation mismatch'
}

function Assert-DataAndFirewall {
    param([string]$InstallDir)
    $programData = [Environment]::GetFolderPath('CommonApplicationData')
    if ([string]::IsNullOrWhiteSpace($programData)) { $programData = 'C:\ProgramData' }
    $dataDir = Join-Path $programData 'HiveControl'
    $agentJson = Join-Path $dataDir 'agent.json'
    $statusJson = Join-Path $dataDir 'agent-status.json'
    $logsDir = Join-Path $dataDir 'logs'
    Assert-Condition (Test-Path -LiteralPath $agentJson -PathType Leaf) 'agent.json was not created'
    Assert-Condition (Test-Path -LiteralPath $statusJson -PathType Leaf) 'agent-status.json was not created'
    Assert-Condition (Test-Path -LiteralPath $logsDir -PathType Container) 'log directory was not created'
    Assert-ProtectedAgentConfigAcl -Path $agentJson

    $statusText = Get-Content -Raw -LiteralPath $statusJson
    Assert-Condition ($statusText -notmatch 'dpapi1:') 'agent-status.json contains a DPAPI secret'
    $status = $statusText | ConvertFrom-Json
    $propertyNames = @($status.PSObject.Properties | ForEach-Object Name)
    Assert-Condition ($propertyNames -notcontains 'password') 'agent-status.json contains a password field'
    Assert-Condition ($propertyNames -contains 'password_set') 'agent-status.json is missing password_set'

    $statusAcl = Get-SidAccess -Path $statusJson
    Assert-Condition (@($statusAcl.Entries | ForEach-Object Sid) -contains 'S-1-5-32-545') 'standard users cannot read agent-status.json'

    $exe = Join-Path $InstallDir 'hivecontrol.exe'
    Assert-FirewallRule -DisplayName 'HiveControl Agent TCP' -Protocol 'TCP' -LocalPort '47810' -ProgramPath $exe
    Assert-FirewallRule -DisplayName 'HiveControl Agent UDP' -Protocol 'UDP' -LocalPort '47811-47812' -ProgramPath $exe
    return [PSCustomObject]@{ DataDir = $dataDir; AgentJson = $agentJson; StatusJson = $statusJson; LogsDir = $logsDir }
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
Assert-Condition $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator) 'run this script from an elevated Administrator PowerShell session'
Assert-Condition ([Environment]::Is64BitOperatingSystem) 'requires 64-bit Windows'

$resolvedInstaller = (Resolve-Path -LiteralPath $InstallerPath).Path
if ($RequireSignature) { Assert-HiveControlSignature -Path $resolvedInstaller }
$installerInfo = [Diagnostics.FileVersionInfo]::GetVersionInfo($resolvedInstaller)
$expected = if ([string]::IsNullOrWhiteSpace($ExpectedVersion)) { $installerInfo.ProductVersion } else { $ExpectedVersion }
Assert-Condition (-not [string]::IsNullOrWhiteSpace($expected)) 'unable to determine expected installer version'
Assert-Condition ($installerInfo.ProductVersion -eq $expected) "installer ProductVersion $($installerInfo.ProductVersion) does not match expected $expected"

$upgradePath = if ([string]::IsNullOrWhiteSpace($UpgradeInstallerPath)) { $resolvedInstaller } else { (Resolve-Path -LiteralPath $UpgradeInstallerPath).Path }
if ($RequireSignature) { Assert-HiveControlSignature -Path $upgradePath }
$upgradeInfo = [Diagnostics.FileVersionInfo]::GetVersionInfo($upgradePath)
$upgradeVersion = $upgradeInfo.ProductVersion

Assert-Condition ($null -eq (Get-Service -Name HiveControlAgent -ErrorAction SilentlyContinue)) 'clean VM required: HiveControlAgent service already exists'
Assert-Condition ($null -eq (Get-Process -Name hivecontrol -ErrorAction SilentlyContinue)) 'HiveControl is already running'
Assert-Condition ($null -eq (Get-ItemProperty -Path 'HKLM:\Software\HiveControl' -ErrorAction SilentlyContinue)) 'clean VM required: HKLM Software\HiveControl already exists'

Write-Host "PASS fresh-install preflight (version $expected)"
Invoke-SilentExecutable -Path $resolvedInstaller -Label 'fresh install' -Arguments '/S'
$installDir = Get-RegistryInstallDir
Assert-ServiceAndFiles -InstallDir $installDir -Version $expected
$state = Assert-DataAndFirewall -InstallDir $installDir
Write-Host 'PASS fresh install: files, version, service, firewall, config and ACLs'

$installedExe = Join-Path $installDir 'hivecontrol.exe'
if (-not $SkipWorkerLaunch) {
    $requestDir = Join-Path $env:TEMP ('HiveControl-acceptance-' + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $requestDir | Out-Null
    $requestPath = Join-Path $requestDir 'enable.json'
    $secret = 'HVC-' + [guid]::NewGuid().ToString('N')
    $update = [ordered]@{ enabled = $true; listen = '127.0.0.1:47810'; name = 'HVC-ACCEPTANCE'; password = $secret }
    [IO.File]::WriteAllText($requestPath, ($update | ConvertTo-Json), (New-Object Text.UTF8Encoding($false)))
    try {
        Invoke-SilentExecutable -Path $installedExe -Label 'enable Agent configuration' -Arguments ('apply-agent-config --request "' + $requestPath + '"')
    } finally {
        Remove-Item -LiteralPath $requestDir -Recurse -Force -ErrorAction SilentlyContinue
    }
    Wait-ForCondition -Description 'session worker launch' -TimeoutSeconds 25 -Condition {
        $workers = @(Get-CimInstance Win32_Process -Filter "Name='hivecontrol.exe'" | Where-Object { $_.CommandLine -match 'session-worker' })
        $workers.Count -gt 0
    }
    $status = Get-Content -Raw -LiteralPath $state.StatusJson | ConvertFrom-Json
    Assert-Condition ($status.enabled -eq $true) 'status snapshot did not record enabled Agent'
    Assert-Condition ($status.password_set -eq $true) 'status snapshot did not record password_set'
    Assert-ProtectedAgentConfigAcl -Path $state.AgentJson
    Write-Host 'PASS Agent enable + session-worker launch + protected config update'
} else {
    Write-Host 'SKIP Agent enable and session-worker launch check (-SkipWorkerLaunch)'
}

$agentHashBefore = (Get-FileHash -LiteralPath $state.AgentJson -Algorithm SHA256).Hash
Write-Host 'PASS upgrade/runtime precondition: service running'
if ($RequireSignature) { Assert-HiveControlSignature -Path $upgradePath }
Invoke-SilentExecutable -Path $upgradePath -Label 'upgrade install' -Arguments '/S'
$installDir = Get-RegistryInstallDir
Assert-ServiceAndFiles -InstallDir $installDir -Version $upgradeVersion
$stateAfter = Assert-DataAndFirewall -InstallDir $installDir
$agentHashAfter = (Get-FileHash -LiteralPath $stateAfter.AgentJson -Algorithm SHA256).Hash
Assert-Condition ($agentHashAfter -eq $agentHashBefore) 'upgrade did not preserve agent.json byte-for-byte'
if (-not $SkipWorkerLaunch) {
    Wait-ForCondition -Description 'session worker relaunch after upgrade' -TimeoutSeconds 25 -Condition {
        $workers = @(Get-CimInstance Win32_Process -Filter "Name='hivecontrol.exe'" | Where-Object { $_.CommandLine -match 'session-worker' })
        $workers.Count -gt 0
    }
}
Write-Host 'PASS upgrade: service stopped/restarted, config preserved, ACL preserved, worker relaunched'

if ($KeepInstalled) {
    Write-Host 'PASS acceptance complete; installation kept by request'
    return
}

$uninstaller = Join-Path $installDir 'uninstall.exe'
$uninstall = Start-Process -FilePath $uninstaller -ArgumentList '/S' -WindowStyle Hidden -Wait -PassThru
Assert-Condition ($uninstall.ExitCode -eq 0) "uninstaller failed with exit code $($uninstall.ExitCode)"
Wait-ForCondition -Description 'service, files and data cleanup' -TimeoutSeconds 30 -Condition {
    ($null -eq (Get-Service -Name HiveControlAgent -ErrorAction SilentlyContinue)) -and
    ($null -eq (Get-NetFirewallRule -DisplayName 'HiveControl Agent TCP' -ErrorAction SilentlyContinue)) -and
    ($null -eq (Get-NetFirewallRule -DisplayName 'HiveControl Agent UDP' -ErrorAction SilentlyContinue)) -and
    ($null -eq (Get-ItemProperty -Path 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\HiveControl' -ErrorAction SilentlyContinue)) -and
    (-not (Test-Path -LiteralPath (Join-Path $installDir 'hivecontrol.exe'))) -and
    (-not (Test-Path -LiteralPath $stateAfter.DataDir))
}
Assert-Condition ($null -eq (Get-Process -Name hivecontrol -ErrorAction SilentlyContinue)) 'HiveControl process remained after uninstall'
Write-Host 'PASS uninstall: service, firewall rules, binaries, registry and ProgramData cleaned'
Write-Host "ACCEPTANCE PASSED (version $upgradeVersion)"
