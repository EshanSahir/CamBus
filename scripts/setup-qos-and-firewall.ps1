<#
.SYNOPSIS
    Configures Windows 10 qWave/DSCP (AC_VI) bypass and scoped Windows Firewall rules for CamBus.

.DESCRIPTION
    1. Disables NLA DSCP stripping on non-domain Windows 10 machines by setting:
       HKLM\SYSTEM\CurrentControlSet\Services\Tcpip\QoS -> "Do not use NLA" (DWORD) = 1
    2. Creates ActiveStore NetQoSPolicy rules marking UDP media traffic with DSCP 34 (AF41 -> WMM AC_VI).
    3. Creates scoped inbound Windows Firewall rules (Group: "CamBus") for:
       - UDP 47770 (Discovery beacon)
       - TCP 47771 (TLS 1.3 + Noise_IK control channel)
       - UDP 47772 (CamBus-RTM media + FEC)
       scoped strictly to cambus-client.exe and cambus-server.exe.

.PARAMETER InstallDir
    Installed directory containing cambus-client.exe and cambus-server.exe
    (e.g. "C:\Program Files\CamBus"). Safe with spaces and trailing slashes.

.PARAMETER ClientExe
    Explicit full path to cambus-client.exe (overrides -InstallDir).

.PARAMETER ServerExe
    Explicit full path to cambus-server.exe (overrides -InstallDir).

.PARAMETER Uninstall
    Removes all CamBus NetQoSPolicy entries, CamBus firewall rules, and NLA registry override.

.PARAMETER Status
    Displays current CamBus QoS registry, NetQoSPolicy, resolved binary paths, and Firewall rules (no admin required).
#>
[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string]$InstallDir,
    [string]$ClientExe,
    [string]$ServerExe,
    [switch]$Uninstall,
    [switch]$Status
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
$QosRegPath = "HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\QoS"
$QosRegName = "Do not use NLA"
$FirewallGroup = "CamBus"

$DiscoveryPort = "47770"
$ControlPort   = "47771"
$MediaPort     = "47772"

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Resolve-FullNormalizedPath {
    param([Parameter(Mandatory = $true)][string]$PathText)
    $trimmed = $PathText.Trim().Trim('"')
    return [System.IO.Path]::GetFullPath($trimmed)
}

function Resolve-CamBusBinary {
    param(
        [string]$ExplicitPath,
        [string]$InstallRoot,
        [string]$ExeName
    )
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        return (Resolve-FullNormalizedPath -PathText $ExplicitPath)
    }
    if (-not [string]::IsNullOrWhiteSpace($InstallRoot)) {
        $normalizedDir = Resolve-FullNormalizedPath -PathText $InstallRoot
        return (Join-Path -Path $normalizedDir -ChildPath $ExeName)
    }

    # Check installed layout first (exe side-by-side with script or parent of scripts\)
    $sameDirExe   = Join-Path -Path $PSScriptRoot -ChildPath $ExeName
    $parentDirExe = Join-Path -Path $RepoRoot -ChildPath $ExeName
    $releasePath  = Join-Path -Path $RepoRoot -ChildPath ("target\release\" + $ExeName)
    $debugPath    = Join-Path -Path $RepoRoot -ChildPath ("target\debug\" + $ExeName)

    if (Test-Path -LiteralPath $sameDirExe)   { return (Resolve-FullNormalizedPath -PathText $sameDirExe) }
    if (Test-Path -LiteralPath $parentDirExe) { return (Resolve-FullNormalizedPath -PathText $parentDirExe) }
    if (Test-Path -LiteralPath $releasePath)  { return (Resolve-FullNormalizedPath -PathText $releasePath) }
    if (Test-Path -LiteralPath $debugPath)    { return (Resolve-FullNormalizedPath -PathText $debugPath) }
    return (Resolve-FullNormalizedPath -PathText $releasePath)
}

function Show-CamBusNetStatus {
    param(
        [string]$ClientPath,
        [string]$ServerPath
    )
    Write-Host "=== CamBus QoS & Firewall Status ===" -ForegroundColor Cyan
    Write-Host "Resolved Client Exe: $ClientPath"
    Write-Host "Resolved Server Exe: $ServerPath"

    $nlaVal = $null
    if (Test-Path -LiteralPath $QosRegPath) {
        $prop = Get-ItemProperty -LiteralPath $QosRegPath -Name $QosRegName -ErrorAction SilentlyContinue
        if ($null -ne $prop) {
            $nlaVal = $prop.$QosRegName
        }
    }
    Write-Host "Registry [$QosRegPath] '$QosRegName' = $nlaVal (expected: 1)"

    Write-Host "`nActiveStore QoS Policies:" -ForegroundColor Yellow
    Get-NetQosPolicy -PolicyStore ActiveStore -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like "CamBus-*" } |
        Format-Table Name, AppPathNameMatchCondition, IPProtocolMatchCondition, DSCPAction, PolicyStore -AutoSize

    Write-Host "Firewall Rules (Group '$FirewallGroup'):" -ForegroundColor Yellow
    Get-NetFirewallRule -Group $FirewallGroup -ErrorAction SilentlyContinue |
        Format-Table Name, DisplayName, Enabled, Direction, Action, Profile -AutoSize
}

$ResolvedClientExe = Resolve-CamBusBinary -ExplicitPath $ClientExe -InstallRoot $InstallDir -ExeName "cambus-client.exe"
$ResolvedServerExe = Resolve-CamBusBinary -ExplicitPath $ServerExe -InstallRoot $InstallDir -ExeName "cambus-server.exe"

if ($Status) {
    Show-CamBusNetStatus -ClientPath $ResolvedClientExe -ServerPath $ResolvedServerExe
    exit 0
}

if (-not (Test-IsAdministrator)) {
    Write-Error "Administrator privileges are required to modify HKLM QoS registry, ActiveStore QoS policies, and Windows Firewall rules. Re-run in an elevated PowerShell prompt (or pass -Status to inspect)."
    exit 1
}

if ($Uninstall) {
    Write-Host "Removing CamBus QoS policies and firewall rules..." -ForegroundColor Yellow

    foreach ($policyName in @("CamBus-Media", "CamBus-Media-Server")) {
        $existing = Get-NetQosPolicy -Name $policyName -PolicyStore ActiveStore -ErrorAction SilentlyContinue
        if ($existing -and $PSCmdlet.ShouldProcess($policyName, "Remove-NetQosPolicy (ActiveStore)")) {
            Remove-NetQosPolicy -Name $policyName -PolicyStore ActiveStore -Confirm:$false
        }
    }

    $fwRules = Get-NetFirewallRule -Group $FirewallGroup -ErrorAction SilentlyContinue
    if ($fwRules -and $PSCmdlet.ShouldProcess($FirewallGroup, "Remove-NetFirewallRule")) {
        $fwRules | Remove-NetFirewallRule -Confirm:$false
    }

    if (Test-Path -LiteralPath $QosRegPath) {
        $prop = Get-ItemProperty -LiteralPath $QosRegPath -Name $QosRegName -ErrorAction SilentlyContinue
        if ($null -ne $prop -and $PSCmdlet.ShouldProcess("$QosRegPath\$QosRegName", "Remove-ItemProperty")) {
            Remove-ItemProperty -LiteralPath $QosRegPath -Name $QosRegName -ErrorAction SilentlyContinue
        }
    }

    Write-Host "CamBus QoS and firewall rules removed cleanly." -ForegroundColor Green
    exit 0
}

Write-Host "Configuring CamBus QoS (DSCP 34 / AC_VI) and scoped Firewall rules..." -ForegroundColor Cyan
Write-Host "  Client binary: $ResolvedClientExe"
Write-Host "  Server binary: $ResolvedServerExe"

# 1. Disable Windows NLA DSCP stripping on non-domain machines
if (-not (Test-Path -LiteralPath $QosRegPath)) {
    if ($PSCmdlet.ShouldProcess($QosRegPath, "Create Registry Key")) {
        New-Item -Path $QosRegPath -Force | Out-Null
    }
}
if ($PSCmdlet.ShouldProcess("$QosRegPath\$QosRegName", "Set DWORD = 1")) {
    New-ItemProperty -LiteralPath $QosRegPath -Name $QosRegName -PropertyType DWord -Value 1 -Force | Out-Null
}

# 2. Configure ActiveStore DSCP 34 (AF41 -> WMM AC_VI Video Queue) policies
$qosPolicies = @(
    @{ Name = "CamBus-Media";        App = "cambus-client.exe" },
    @{ Name = "CamBus-Media-Server"; App = "cambus-server.exe" }
)

foreach ($qp in $qosPolicies) {
    $existing = Get-NetQosPolicy -Name $qp.Name -PolicyStore ActiveStore -ErrorAction SilentlyContinue
    if ($existing) {
        if ($PSCmdlet.ShouldProcess($qp.Name, "Remove stale NetQosPolicy")) {
            Remove-NetQosPolicy -Name $qp.Name -PolicyStore ActiveStore -Confirm:$false
        }
    }
    if ($PSCmdlet.ShouldProcess($qp.Name, "New-NetQosPolicy DSCP 34 (ActiveStore)")) {
        New-NetQosPolicy `
            -Name $qp.Name `
            -AppPathNameMatchCondition $qp.App `
            -IPProtocolMatchCondition UDP `
            -DSCPAction 34 `
            -PolicyStore ActiveStore | Out-Null
    }
}

# 3. Scoped inbound Windows Firewall rules (strictly -Profile Private so untrusted Public Wi-Fi is never exposed)
$ruleSpecs = @(
    @{
        Name        = "CamBus-Client-Discovery-UDP47770"
        DisplayName = "CamBus Client Discovery (UDP 47770)"
        Protocol    = "UDP"
        LocalPort   = $DiscoveryPort
        Program     = $ResolvedClientExe
    },
    @{
        Name        = "CamBus-Server-Discovery-UDP47770"
        DisplayName = "CamBus Server Discovery (UDP 47770)"
        Protocol    = "UDP"
        LocalPort   = $DiscoveryPort
        Program     = $ResolvedServerExe
    },
    @{
        Name        = "CamBus-Client-Control-TCP47771"
        DisplayName = "CamBus Client Control Channel (TCP 47771)"
        Protocol    = "TCP"
        LocalPort   = $ControlPort
        Program     = $ResolvedClientExe
    },
    @{
        Name        = "CamBus-Server-Control-TCP47771"
        DisplayName = "CamBus Server Control Channel (TCP 47771)"
        Protocol    = "TCP"
        LocalPort   = $ControlPort
        Program     = $ResolvedServerExe
    },
    @{
        Name        = "CamBus-Client-Media-UDP47772"
        DisplayName = "CamBus Client Media Stream (UDP 47772)"
        Protocol    = "UDP"
        LocalPort   = $MediaPort
        Program     = $ResolvedClientExe
    },
    @{
        Name        = "CamBus-Server-Media-UDP47772"
        DisplayName = "CamBus Server Media Stream (UDP 47772)"
        Protocol    = "UDP"
        LocalPort   = $MediaPort
        Program     = $ResolvedServerExe
    }
)

foreach ($rule in $ruleSpecs) {
    $existingRule = Get-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue
    if ($existingRule) {
        if ($PSCmdlet.ShouldProcess($rule.Name, "Remove existing firewall rule")) {
            Remove-NetFirewallRule -Name $rule.Name -Confirm:$false
        }
    }
    if ($PSCmdlet.ShouldProcess($rule.Name, "New-NetFirewallRule ($($rule.Program))")) {
        New-NetFirewallRule `
            -Name $rule.Name `
            -DisplayName $rule.DisplayName `
            -Group $FirewallGroup `
            -Description "Scoped CamBus transport rule for $($rule.Protocol) port $($rule.LocalPort)." `
            -Enabled True `
            -Direction Inbound `
            -Action Allow `
            -Profile Private `
            -Protocol $rule.Protocol `
            -LocalPort $rule.LocalPort `
            -Program $rule.Program | Out-Null
    }
}

Write-Host "CamBus QoS and firewall provisioning complete." -ForegroundColor Green
Show-CamBusNetStatus -ClientPath $ResolvedClientExe -ServerPath $ResolvedServerExe
